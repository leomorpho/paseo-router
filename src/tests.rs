//! Scenario tests: a fake Paseo and a fake clock drive the engine.
use crate::client::{Error, Paseo, Result, Target};
use crate::config::{self, Config, Strategy};
use crate::engine::{Engine, Quota};
use crate::model::*;
use crate::state::{Phase, State};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

const CODEX_LIMIT: &str = "[System Error] You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/settings/usage to purchase more credits or try again at 1:54 PM.\n\ncode: usageLimitExceeded";
const CLAUDE_LIMIT: &str = "[System Error] You've hit your 5-hour limit · resets 9pm (America/Vancouver)\n\ncode: rate_limit";
const SHORT_LIMIT: &str = "[System Error] API Error: Request rate limited\n\ncode: rate_limit";

const HOUR: i64 = 3600;
const START: &str = "2026-12-29T20:00:00Z";
const OPUS: &str = "claude-opus-5-6";
const SONNET: &str = "claude-sonnet-5-6";
const HAIKU: &str = "claude-haiku-5-5";
const ASTRA: &str = "gpt-6.3-astra";
const SOL: &str = "gpt-6.1-sol";
const LUNA: &str = "gpt-6-luna";

/// Read through `Debug` in failure messages.
#[allow(dead_code)]
#[derive(Debug)]
struct Sent {
    agent: String,
    message_id: String,
    switch: Option<Target>,
}

#[derive(Default)]
struct Mock {
    agents: BTreeMap<String, Tail>,
    reports: BTreeMap<String, Report>,
    profiles: Vec<Value>,
    /// Delivered messages only.
    sent: Vec<Sent>,
    seen: BTreeSet<(String, String)>,
    /// Agents whose update has not reached the engine yet.
    updates: Vec<String>,
    usage_calls: usize,
    profile_writes: usize,
    lost: bool,
    lose_reply: bool,
    lose_request: bool,
}

fn gone() -> Error {
    Error::Lost("gone".into())
}

impl Mock {
    fn up(&self) -> Result<()> {
        if self.lost { Err(gone()) } else { Ok(()) }
    }
}

impl Paseo for Mock {
    fn tail(&mut self, agent: &str) -> Result<Tail> {
        self.up()?;
        self.agents.get(agent).cloned().ok_or_else(|| Error::Rejected("no such agent".into()))
    }

    fn usage(&mut self, _force: bool, _ids: &[String]) -> Result<Vec<Report>> {
        self.up()?;
        self.usage_calls += 1;
        Ok(self.reports.values().cloned().collect())
    }

    fn models(&mut self, provider: &str) -> Result<Vec<Model>> {
        self.up()?;
        let ids = if provider == "claude" { [OPUS, SONNET, HAIKU] } else { [ASTRA, SOL, LUNA] };
        let efforts: Vec<String> = ["low", "medium", "high"].map(String::from).into();
        Ok(ids.map(|id| Model { id: id.into(), efforts: efforts.clone() }).into())
    }

    fn resume(&mut self, agent: &str, message_id: &str, _text: &str, switch: Option<&Target>) -> Result<()> {
        self.up()?;
        if self.lose_request {
            return Err(gone());
        }
        if self.seen.insert((agent.into(), message_id.into())) {
            let t = self.agents.get_mut(agent).expect("resume of an unknown agent");
            t.agent.status = "running".into();
            t.agent.attention = None;
            t.seq += 1;
            t.last_text = None;
            if let Some(s) = switch {
                t.agent.provider = s.provider.clone();
                t.agent.model = s.model.clone();
                t.agent.mode = s.mode.clone();
                t.agent.effort = s.effort.clone();
            }
            self.sent.push(Sent { agent: agent.into(), message_id: message_id.into(), switch: switch.cloned() });
            self.updates.push(agent.into());
        }
        if self.lose_reply { Err(gone()) } else { Ok(()) }
    }

    fn profiles(&mut self) -> Result<Vec<Value>> {
        self.up()?;
        Ok(self.profiles.clone())
    }

    fn set_profiles(&mut self, profiles: Vec<Value>) -> Result<()> {
        self.up()?;
        self.profile_writes += 1;
        self.profiles = profiles;
        Ok(())
    }
}

struct Sim {
    e: Engine,
    m: Mock,
    now: i64,
    saved: Rc<RefCell<String>>,
}

fn engine(config: Config, state: State, saved: &Rc<RefCell<String>>) -> Engine {
    let mut e = Engine::new(config, state, Box::new(|_, _, _| {}));
    let saved = saved.clone();
    e.save = Box::new(move |s| *saved.borrow_mut() = serde_json::to_string(s).unwrap());
    e
}

impl Sim {
    fn new() -> Sim {
        let now = parse_iso(START).unwrap();
        let saved = Rc::new(RefCell::new(String::new()));
        let state = State { installed_at: now - 1000, ..State::default() };
        let mut sim = Sim { e: engine(Config::parse(config::DEFAULT).unwrap(), state, &saved), m: Mock::default(), now, saved };
        sim.healthy("claude");
        sim.healthy("codex");
        sim
    }

    fn report(&mut self, source: &str, windows: Vec<Window>) {
        let report = Report { id: source.into(), source: source.into(), windows: Some(windows), ..Report::default() };
        self.m.reports.insert(source.into(), report);
    }

    fn window(&self, label: &str, used: f64, resets_in: i64) -> Window {
        Window { id: label.into(), label: label.into(), used, resets_at: Some(self.now + resets_in) }
    }

    fn healthy(&mut self, source: &str) {
        let w = self.window("5-hour", 20.0, 100 * HOUR);
        self.report(source, vec![w]);
    }

    fn exhausted(&mut self, source: &str, resets_in: i64) {
        let w = self.window("5-hour", 100.0, resets_in);
        self.report(source, vec![w]);
    }

    fn agent(&mut self, id: &str, provider: &str, model: &str) {
        let mode = if provider == "claude" { "bypassPermissions" } else { "full-access" };
        let agent = Agent {
            id: id.into(),
            title: id.into(),
            provider: provider.into(),
            model: model.into(),
            mode: Some(mode.into()),
            effort: Some("high".into()),
            status: "idle".into(),
            cwd: "/work".into(),
            ..Agent::default()
        };
        self.m.agents.insert(id.into(), Tail { agent, epoch: format!("epoch-{id}"), seq: 10, ..Tail::default() });
    }

    fn edit(&mut self, id: &str) -> &mut Agent {
        &mut self.m.agents.get_mut(id).unwrap().agent
    }

    fn notify(&mut self, id: &str) {
        let agent = self.m.agents[id].agent.clone();
        self.e.on_agent(&agent, self.now);
    }

    /// The current turn of a conversation ends with this error.
    fn fail(&mut self, id: &str, text: &str) {
        let t = self.m.agents.get_mut(id).unwrap();
        t.agent.status = "error".into();
        t.seq += 1;
        t.last_text = Some(text.into());
        t.last_at = self.now;
        self.notify(id);
    }

    fn finish(&mut self, id: &str) {
        self.edit(id).status = "idle".into();
        self.m.agents.get_mut(id).unwrap().seq += 1;
        self.notify(id);
    }

    fn step(&mut self) -> Result<()> {
        let result = self.e.tick(&mut self.m, self.now);
        for id in std::mem::take(&mut self.m.updates) {
            self.notify(&id);
        }
        result
    }

    fn run(&mut self, seconds: i64) {
        for _ in 0..seconds {
            self.now += 1;
            let _ = self.step();
        }
    }

    /// Jumps to a time and lets the engine work for a minute.
    fn jump(&mut self, to: i64) {
        self.now = to;
        self.run(60);
    }

    /// A new process: state from disk, then every agent is reported again.
    fn restart(&mut self, json: &str) {
        let config = self.e.config.clone();
        self.e = engine(config, serde_json::from_str(json).unwrap(), &self.saved);
        self.m.updates.clear();
        for id in self.m.agents.keys().cloned().collect::<Vec<_>>() {
            self.notify(&id);
        }
    }

    fn switch(&self, n: usize) -> &Target {
        self.m.sent[n].switch.as_ref().expect("expected a provider switch")
    }

    fn phase(&self, id: &str) -> Option<Phase> {
        self.e.state.recoveries.get(id).map(|r| r.phase.clone())
    }

    /// One claude conversation that waits because both subscriptions are spent.
    fn both_spent(claude_in: i64, codex_in: i64) -> Sim {
        let mut s = Sim::new();
        s.exhausted("claude", claude_in);
        s.exhausted("codex", codex_in);
        s.agent("a", "claude", OPUS);
        s.fail("a", CLAUDE_LIMIT);
        s.run(5);
        s
    }
}

/// Fails one conversation on a spent provider and returns where it was sent.
fn failover(provider: &str, model: &str) -> Target {
    let mut s = Sim::new();
    s.exhausted(provider, HOUR);
    s.agent("a", provider, model);
    s.fail("a", if provider == "claude" { CLAUDE_LIMIT } else { CODEX_LIMIT });
    s.run(5);
    assert_eq!(s.m.sent.len(), 1, "{provider}/{model}");
    s.switch(0).clone()
}

#[test]
fn anthropic_architect_exhausted_moves_to_codex_astra_with_medium_effort() {
    let t = failover("claude", OPUS);
    assert_eq!((t.provider.as_str(), t.model.as_str(), t.effort.as_deref()), ("codex", ASTRA, Some("medium")));
}

#[test]
fn openai_architect_exhausted_moves_to_opus() {
    let t = failover("codex", ASTRA);
    assert_eq!((t.provider.as_str(), t.model.as_str()), ("claude", OPUS));
}

#[test]
fn workers_keep_their_tier_in_both_directions() {
    assert_eq!(failover("claude", SONNET).model, SOL);
    assert_eq!(failover("codex", SOL).model, SONNET);
}

#[test]
fn mechanical_agents_keep_their_tier_in_both_directions() {
    assert_eq!(failover("claude", HAIKU).model, LUNA);
    assert_eq!(failover("codex", LUNA).model, HAIKU);
}

#[test]
fn both_exhausted_sends_nothing_and_waits_for_the_earliest_reset() {
    let s = Sim::both_spent(2 * HOUR, HOUR);
    let start = parse_iso(START).unwrap();
    assert!(s.m.sent.is_empty());
    assert_eq!(s.phase("a"), Some(Phase::Waiting));
    assert_eq!(s.e.state.recoveries["a"].due, start + HOUR + 30);
}

#[test]
fn a_reset_resumes_the_same_conversation_once() {
    let mut s = Sim::both_spent(HOUR, 5 * HOUR);
    s.jump(s.now + HOUR - 60);
    s.run(600);
    assert_eq!(s.m.sent.len(), 1);
    assert_eq!(s.m.sent[0].agent, "a");
    assert!(s.m.sent[0].switch.is_none());
}

#[test]
fn a_restart_while_waiting_still_resumes() {
    let mut s = Sim::both_spent(HOUR, 5 * HOUR);
    let json = serde_json::to_string(&s.e.state).unwrap();
    s.restart(&json);
    s.jump(s.now + HOUR + 60);
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn a_crash_between_save_and_reply_does_not_deliver_twice() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.m.lose_reply = true;
    assert!(matches!(s.step(), Err(Error::Lost(_))));
    s.m.lose_reply = false;
    let json = s.saved.borrow().clone();
    s.restart(&json);
    s.run(300);
    assert_eq!(s.m.sent.len(), 1);
    assert!(s.e.state.recoveries.is_empty());
}

#[test]
fn a_turn_that_finished_while_the_router_was_down_frees_its_slot() {
    let mut s = Sim::new();
    s.e.config.recovery.max_concurrent = 1;
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.agent("b", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.m.lose_reply = true;
    let _ = s.step();
    s.m.lose_reply = false;
    s.finish("a");
    let json = s.saved.borrow().clone();
    s.restart(&json);
    s.run(60);
    s.fail("b", CLAUDE_LIMIT);
    s.run(300);
    assert_eq!(s.m.sent.len(), 2, "b is blocked by a conversation that is no longer running: {:?}", s.e.state.recoveries);
}

#[test]
fn a_second_failure_while_the_router_was_down_is_still_recovered() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.m.lose_reply = true;
    let _ = s.step();
    s.m.lose_reply = false;
    s.exhausted("codex", 5 * HOUR);
    s.fail("a", CODEX_LIMIT);
    let json = s.saved.borrow().clone();
    s.restart(&json);
    s.jump(s.now + HOUR + 60);
    assert_eq!(s.m.sent.len(), 2, "the second failure was forgotten: {:?}", s.e.state.recoveries);
}

#[test]
fn a_mode_tightened_while_a_send_was_unconfirmed_is_respected() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.m.lose_request = true;
    let _ = s.step();
    s.m.lose_request = false;
    s.edit("a").mode = Some("plan".into());
    s.notify("a");
    s.run(120);
    assert!(s.m.sent.is_empty(), "sent over the user's plan mode: {:?}", s.m.sent);
}

#[test]
fn eight_conversations_resume_once_each_oldest_first_within_the_concurrency_limit() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    // Ids sort opposite to age.
    let ids: Vec<String> = (0..8).map(|i| format!("a{}", 7 - i)).collect();
    for id in &ids {
        s.agent(id, "claude", OPUS);
        s.fail(id, CLAUDE_LIMIT);
        s.now += 1;
    }
    let max = s.e.config.recovery.max_concurrent;
    let mut finished = 0;
    for second in 0..600 {
        s.run(1);
        let running = s.m.agents.values().filter(|t| t.agent.busy()).count();
        assert!(running <= max, "{running} running");
        if second % 40 == 39 && finished < s.m.sent.len() {
            let id = s.m.sent[finished].agent.clone();
            s.finish(&id);
            finished += 1;
        }
    }
    let order: Vec<_> = s.m.sent.iter().map(|x| x.agent.clone()).collect();
    assert_eq!(order, ids);
    assert!(s.m.usage_calls <= 4, "{} usage calls", s.m.usage_calls);
}

#[test]
fn a_cancelled_conversation_is_never_resumed() {
    let cancel: [fn(&mut Sim); 4] = [
        |s| {
            s.edit("a").archived = true;
            s.notify("a");
        },
        |s| s.e.cancel("a"),
        |s| {
            s.edit("a").status = "running".into();
            s.notify("a");
            s.finish("a");
        },
        // The user sent a message while the router was offline.
        |s| s.m.agents.get_mut("a").unwrap().seq += 2,
    ];
    for (n, act) in cancel.into_iter().enumerate() {
        let mut s = Sim::both_spent(HOUR, 5 * HOUR);
        act(&mut s);
        s.jump(s.now + 6 * HOUR);
        assert!(s.m.sent.is_empty(), "case {n}");
        assert!(s.e.state.recoveries.is_empty(), "case {n}");
    }
}

#[test]
fn a_provider_change_by_the_user_is_respected() {
    let mut s = Sim::both_spent(HOUR, 5 * HOUR);
    let a = s.edit("a");
    (a.provider, a.model) = ("codex".into(), SOL.into());
    s.notify("a");
    s.jump(s.now + 6 * HOUR);
    assert!(s.m.sent.is_empty());
}

#[test]
fn a_transient_rate_limit_retries_the_same_provider_three_times_then_needs_the_user() {
    let mut s = Sim::new();
    s.agent("a", "claude", OPUS);
    for n in 1..=3 {
        s.fail("a", SHORT_LIMIT);
        s.run(5);
        assert_eq!(s.m.sent.len(), n - 1, "retry {n} was not delayed");
        s.run(600);
        assert_eq!(s.m.sent.len(), n);
        assert!(s.m.sent[n - 1].switch.is_none());
    }
    s.fail("a", SHORT_LIMIT);
    s.run(HOUR);
    assert_eq!(s.m.sent.len(), 3);
    assert_eq!(s.phase("a"), Some(Phase::Attention));
}

#[test]
fn a_pending_permission_needs_the_user() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.edit("a").pending_permissions = 1;
    s.fail("a", CLAUDE_LIMIT);
    s.run(2 * HOUR);
    assert!(s.m.sent.is_empty());
    assert_eq!(s.phase("a"), Some(Phase::Attention));
}

#[test]
fn completed_and_already_handled_conversations_are_not_resumed() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("done", "claude", OPUS);
    s.notify("done");
    s.run(60);
    assert!(s.m.sent.is_empty());

    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.run(5);
    assert_eq!(s.m.sent.len(), 1);
    // A stale copy of the old failure arrives again.
    let t = s.m.agents.get_mut("a").unwrap();
    (t.seq, t.agent.status, t.last_text) = (11, "error".into(), Some(CLAUDE_LIMIT.into()));
    t.agent.provider = "claude".into();
    for _ in 0..3 {
        s.notify("a");
        s.run(120);
    }
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn a_target_with_unknown_quota_is_not_used_by_default() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.m.reports.get_mut("codex").unwrap().windows = None;
    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.run(120);
    assert!(s.m.sent.is_empty());
    assert_eq!(s.phase("a"), Some(Phase::Waiting));
}

#[test]
fn an_exhausted_weekly_window_outlasts_the_five_hour_reset() {
    let mut s = Sim::new();
    let windows = vec![s.window("5-hour", 100.0, HOUR), s.window("Weekly", 100.0, 48 * HOUR)];
    s.report("claude", windows);
    s.exhausted("codex", 100 * HOUR);
    s.agent("a", "claude", OPUS);
    s.fail("a", CLAUDE_LIMIT);
    s.run(5);
    let start = parse_iso(START).unwrap();
    s.jump(start + 2 * HOUR);
    assert!(s.m.sent.is_empty());
    assert_eq!(s.e.state.recoveries["a"].due, start + 48 * HOUR + 30);
    s.jump(start + 48 * HOUR + 60);
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn an_unfinished_shell_tool_needs_the_user_until_retry() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.m.agents.get_mut("a").unwrap().open_tool = Some("Bash".into());
    s.fail("a", CLAUDE_LIMIT);
    s.run(300);
    assert!(s.m.sent.is_empty());
    assert_eq!(s.phase("a"), Some(Phase::Attention));
    s.e.retry("a", s.now);
    s.run(5);
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn an_unavailable_paseo_keeps_state_and_resumes_when_it_returns() {
    let mut s = Sim::both_spent(HOUR, 5 * HOUR);
    s.m.lost = true;
    s.now += 2 * HOUR;
    assert!(matches!(s.step(), Err(Error::Lost(_))));
    s.run(300);
    assert_eq!(s.phase("a"), Some(Phase::Waiting));
    s.m.lost = false;
    s.run(60);
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn a_clock_jump_past_the_reset_resumes() {
    let mut s = Sim::both_spent(HOUR, 2 * HOUR);
    s.jump(s.now + 20 * HOUR);
    assert_eq!(s.m.sent.len(), 1);
}

#[test]
fn a_metered_target_is_used_only_with_allow_overage() {
    let meter: [fn(&mut Report); 2] = [|r| r.credits = 5.0, |r| r.extra_usage = true];
    for (n, set) in meter.into_iter().enumerate() {
        for allow in [false, true] {
            let mut s = Sim::new();
            s.e.config.billing.allow_overage = allow;
            s.exhausted("claude", HOUR);
            set(s.m.reports.get_mut("codex").unwrap());
            s.agent("a", "claude", OPUS);
            s.fail("a", CLAUDE_LIMIT);
            s.run(30);
            assert_eq!(s.m.sent.len(), usize::from(allow), "case {n}, allow {allow}");
        }
    }
}

#[test]
fn a_model_without_a_tier_waits_for_its_own_reset() {
    let mut s = Sim::new();
    s.exhausted("codex", HOUR);
    s.agent("a", "codex", "gpt-9-nova");
    s.fail("a", CODEX_LIMIT);
    s.run(120);
    assert!(s.m.sent.is_empty());
    s.jump(s.now + HOUR);
    assert_eq!(s.m.sent.len(), 1);
    assert!(s.m.sent[0].switch.is_none());
}

#[test]
fn switching_provider_never_gains_permissions() {
    let cases = [
        ("claude", "plan", None),
        ("claude", "default", None),
        ("claude", "bypassPermissions", Some("full-access")),
        ("codex", "auto", Some("acceptEdits")),
    ];
    for (provider, mode, expected) in cases {
        let mut s = Sim::new();
        s.exhausted(provider, HOUR);
        s.agent("a", provider, if provider == "claude" { OPUS } else { ASTRA });
        s.edit("a").mode = Some(mode.into());
        s.fail("a", if provider == "claude" { CLAUDE_LIMIT } else { CODEX_LIMIT });
        s.run(30);
        match expected {
            Some(mode_to) => assert_eq!(s.switch(0).mode.as_deref(), Some(mode_to), "{provider} {mode}"),
            None => {
                assert!(s.m.sent.is_empty(), "{provider} {mode}");
                assert_eq!(s.phase("a"), Some(Phase::Waiting));
            }
        }
    }
}

#[test]
fn returning_to_the_first_provider_restores_model_mode_and_effort() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.edit("a").mode = Some("acceptEdits".into());
    s.fail("a", CLAUDE_LIMIT);
    s.run(5);
    assert_eq!(s.switch(0).effort.as_deref(), Some("medium"));
    s.now += 2 * HOUR;
    s.healthy("claude");
    s.exhausted("codex", HOUR);
    s.fail("a", CODEX_LIMIT);
    s.run(5);
    let back = Target { provider: "claude".into(), model: OPUS.into(), mode: Some("acceptEdits".into()), effort: Some("high".into()) };
    assert_eq!(s.switch(1), &back);
}

#[test]
fn auth_context_and_unknown_failures_are_left_alone() {
    for code in ["authentication_failed", "contextWindowExceeded", "something_new"] {
        let mut s = Sim::new();
        s.agent("a", "claude", OPUS);
        s.fail("a", &format!("[System Error] no\n\ncode: {code}"));
        s.run(HOUR);
        assert!(s.m.sent.is_empty() && s.e.state.recoveries.is_empty(), "{code}");
    }
}

#[test]
fn failures_from_before_installation_are_ignored() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.e.state.installed_at = s.now + 1;
    s.fail("a", CLAUDE_LIMIT);
    s.run(2 * HOUR);
    assert!(s.m.sent.is_empty() && s.e.state.recoveries.is_empty());
}

#[test]
fn dry_run_and_paused_send_nothing() {
    for dry_run in [true, false] {
        let mut s = Sim::new();
        (s.e.dry_run, s.e.paused) = (dry_run, !dry_run);
        s.exhausted("claude", HOUR);
        s.agent("a", "claude", OPUS);
        s.fail("a", CLAUDE_LIMIT);
        s.run(120);
        s.e.sync_profiles(&mut s.m, s.now).unwrap();
        assert!(s.m.sent.is_empty(), "dry_run {dry_run}");
        assert_eq!(s.m.profile_writes, 0, "dry_run {dry_run}");
    }
}

#[test]
fn the_off_label_opts_a_conversation_out() {
    let mut s = Sim::new();
    s.exhausted("claude", HOUR);
    s.agent("a", "claude", OPUS);
    s.edit("a").labels.insert("paseo-router".into(), "off".into());
    s.fail("a", CLAUDE_LIMIT);
    s.run(2 * HOUR);
    assert!(s.m.sent.is_empty() && s.e.state.recoveries.is_empty());
}

/// A codex conversation that waited until both subscriptions came back; returns the provider used.
fn chosen(strategy: Strategy, claude_used: f64, codex_used: f64, turn: usize) -> String {
    let mut s = Sim::new();
    s.e.config.routing.strategy = strategy;
    s.e.state.round_robin = turn;
    s.exhausted("claude", HOUR);
    s.exhausted("codex", HOUR);
    s.agent("a", "codex", ASTRA);
    s.fail("a", CODEX_LIMIT);
    s.run(5);
    assert!(s.m.sent.is_empty());
    let claude = s.window("Weekly", claude_used, 100 * HOUR);
    let codex = s.window("Weekly", codex_used, 100 * HOUR);
    s.report("claude", vec![claude]);
    s.report("codex", vec![codex]);
    s.jump(s.now + HOUR + 60);
    assert_eq!(s.m.sent.len(), 1);
    s.m.agents["a"].agent.provider.clone()
}

#[test]
fn each_strategy_chooses_as_documented() {
    assert_eq!(chosen(Strategy::StickyPriority, 10.0, 50.0, 0), "codex");
    assert_eq!(chosen(Strategy::Priority, 50.0, 10.0, 0), "claude");
    assert_eq!(chosen(Strategy::RemainingQuota, 10.0, 50.0, 0), "claude");
    assert_eq!(chosen(Strategy::RemainingQuota, 60.0, 5.0, 0), "codex");
    assert_eq!(chosen(Strategy::RoundRobin, 10.0, 10.0, 0), "claude");
    assert_eq!(chosen(Strategy::RoundRobin, 10.0, 10.0, 1), "codex");
}

#[test]
fn sync_profiles_writes_three_keeps_the_users_and_does_not_rewrite() {
    let mut s = Sim::new();
    let mine = json!({ "id": "mine", "name": "mine", "provider": "claude", "model": OPUS });
    s.m.profiles = vec![mine.clone()];
    s.e.refresh_usage(&mut s.m, false, s.now).unwrap();
    s.e.sync_profiles(&mut s.m, s.now).unwrap();
    s.e.sync_profiles(&mut s.m, s.now + 60).unwrap();
    assert_eq!(s.m.profile_writes, 1);
    assert_eq!(s.m.profiles.len(), 4);
    assert!(s.m.profiles.contains(&mine));
    let models: Vec<_> = s.m.profiles.iter().skip(1).map(|p| p["model"].as_str().unwrap()).collect();
    assert_eq!(models, [OPUS, SONNET, HAIKU]);
}

#[test]
fn parse_iso_accepts_both_formats_and_round_trips() {
    let z = parse_iso("2026-12-29T20:54:35.000Z").unwrap();
    assert_eq!(parse_iso("2026-12-29T20:54:35.123456+00:00"), Some(z));
    assert_eq!(iso(z), "2026-12-29T20:54:35Z");
    assert_eq!(parse_iso(&iso(z)), Some(z));
}

#[test]
fn an_opus_window_does_not_block_sonnet() {
    let mut s = Sim::new();
    let windows = vec![s.window("5-hour", 20.0, HOUR), s.window("Weekly · Opus", 100.0, 48 * HOUR)];
    s.report("claude", windows);
    s.e.refresh_usage(&mut s.m, false, s.now).unwrap();
    let claude = s.e.config.providers["anthropic"].clone();
    assert!(matches!(s.e.quota(&claude, SONNET, s.now), Quota::Ready { .. }));
    assert!(matches!(s.e.quota(&claude, OPUS, s.now), Quota::Exhausted { .. }));
}
