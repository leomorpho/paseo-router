//! Decides what happens to an interrupted conversation. Single-threaded, and takes the time as an
//! argument, so every rule here is testable without a clock or a network.
use crate::client::{Error, Paseo, Result, Target};
use crate::config::{Config, Provider, Strategy};
use crate::model::*;
use crate::state::{Phase, Recovery, Resumed, State};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const HOUR: i64 = 3600;
/// Wait past a published reset, so the first request does not race it.
const RESET_MARGIN: i64 = 30;
/// Usage endpoints are rate limited; never force a refresh more often than this.
const USAGE_SPACING: i64 = 60;
const DISPATCH_SPACING: i64 = 3;
const CONFIRM_AFTER: i64 = 30;
const PROFILE_PREFIX: &str = "paseo-router-";

#[derive(Debug, Clone, PartialEq)]
pub enum Quota {
    Ready { remaining: f64 },
    Exhausted { until: Option<i64> },
    Unknown(String),
}

enum Decision {
    Go(Target),
    Wait(i64, String),
}

pub struct Engine {
    pub config: Config,
    pub state: State,
    pub dry_run: bool,
    pub paused: bool,
    pub dirty: bool,
    pub log: Box<dyn FnMut(&str, &str, Value)>,
    /// Writes the state to disk. Called before anything is sent.
    pub save: Box<dyn FnMut(&State)>,
    reports: BTreeMap<String, Report>,
    pub usage_at: i64,
    models: BTreeMap<String, (i64, Vec<Model>)>,
    /// Errored conversations whose error entry was not written yet: id -> (due, tries).
    inspect: BTreeMap<String, (i64, u32)>,
    /// Conversations this router resumed that are still running.
    active: BTreeSet<String>,
    next_dispatch: i64,
}

fn key(epoch: &str, seq: u64) -> String {
    format!("{epoch}:{seq}")
}

fn backoff(tries: u32) -> i64 {
    (120 << tries.min(5)).min(HOUR)
}

/// Digits of a model ID, so that 6.3 sorts above 6.2 and 5-10 above 5-6.
fn version(id: &str) -> Vec<u64> {
    id.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).filter(|n| *n < 1000).collect()
}

fn in_family(id: &str, family: &str) -> bool {
    id.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == family)
}

pub fn tier_of(p: &Provider, model: &str) -> Option<Tier> {
    TIERS.into_iter().find(|t| {
        p.models.get(t.name()).is_some_and(|m| m == model)
            || p.families.get(t.name()).into_iter().flatten().any(|f| in_family(model, f))
    })
}

/// The configured model for a tier if Paseo offers it, else the newest of the tier's first family.
pub fn resolve(p: &Provider, tier: Tier, models: &[Model]) -> Option<Model> {
    let wanted = p.models.get(tier.name()).map_or("auto", String::as_str);
    if let Some(m) = models.iter().find(|m| m.id == wanted) {
        return Some(m.clone());
    }
    p.families.get(tier.name())?.iter().find_map(|family| {
        let mut found: Vec<_> = models.iter().filter(|m| in_family(&m.id, family) && !m.id.contains('[')).collect();
        found.sort_by_key(|m| version(&m.id));
        found.last().map(|m| (*m).clone())
    })
}

impl Engine {
    pub fn new(config: Config, state: State, log: Box<dyn FnMut(&str, &str, Value)>) -> Engine {
        Engine {
            config,
            state,
            dry_run: false,
            paused: false,
            dirty: false,
            log,
            save: Box::new(|_| {}),
            reports: BTreeMap::new(),
            usage_at: 0,
            models: BTreeMap::new(),
            inspect: BTreeMap::new(),
            active: BTreeSet::new(),
            next_dispatch: 0,
        }
    }

    fn info(&mut self, event: &str, data: Value) {
        (self.log)("info", event, data);
    }

    // ---- quota ----

    pub fn refresh_usage(&mut self, paseo: &mut dyn Paseo, force: bool, now: i64) -> Result<()> {
        if now - self.usage_at < USAGE_SPACING && !self.reports.is_empty() {
            return Ok(());
        }
        let sources: Vec<_> = self.config.ordered().iter().map(|p| p.usage_source.clone()).collect();
        let ids: Vec<_> = self.reports.values().map(|r| r.id.clone()).collect();
        // Ask for every report until each enabled provider has been seen once.
        let ids = if ids.len() == sources.len() { ids } else { Vec::new() };
        for report in paseo.usage(force, &ids)? {
            self.store(report);
        }
        self.usage_at = now;
        Ok(())
    }

    fn store(&mut self, report: Report) {
        if self.config.ordered().iter().any(|p| p.usage_source == report.source) {
            self.reports.insert(report.source.clone(), report);
        }
    }

    pub fn quota(&self, p: &Provider, model: &str, now: i64) -> Quota {
        let block = self.state.blocks.get(&p.id).copied().filter(|t| *t > now);
        let Some(report) = self.reports.get(&p.usage_source) else {
            return Quota::Unknown("no usage report".into());
        };
        let Some(windows) = &report.windows else {
            return Quota::Unknown("subscription usage unavailable".into());
        };
        let families = p.families.values().flatten();
        let mut spent = false;
        let mut until = block;
        let mut remaining = 100f64;
        for w in windows {
            // A window named after another model family does not limit this one.
            let label = w.label.to_ascii_lowercase();
            let named: Vec<_> = families.clone().filter(|f| in_family(&label, f)).collect();
            if !named.is_empty() && !named.iter().any(|f| in_family(model, f)) {
                continue;
            }
            // The report predates this window's reset.
            if w.resets_at.is_some_and(|t| t + RESET_MARGIN <= now) {
                continue;
            }
            remaining = remaining.min(100.0 - w.used);
            if w.used >= self.config.recovery.exhausted_at_percent {
                spent = true;
                // Every spent window has to reset, so the latest one decides.
                until = until.max(w.resets_at.map(|t| t + RESET_MARGIN));
            }
        }
        if spent || block.is_some() { Quota::Exhausted { until } } else { Quota::Ready { remaining } }
    }

    /// Why switching to this account could cost money.
    pub fn metered(&self, p: &Provider) -> Option<&'static str> {
        let report = self.reports.get(&p.usage_source)?;
        if self.config.billing.allow_overage {
            None
        } else if report.extra_usage {
            Some("extra usage is turned on")
        } else if report.credits > 0.0 {
            Some("prepaid credits would be spent")
        } else {
            None
        }
    }

    pub fn report(&self, p: &Provider) -> Option<&Report> {
        self.reports.get(&p.usage_source)
    }

    pub fn models(&mut self, paseo: &mut dyn Paseo, provider: &str, now: i64) -> Result<Vec<Model>> {
        if let Some((at, models)) = self.models.get(provider)
            && now - at < 6 * HOUR
        {
            return Ok(models.clone());
        }
        let models = paseo.models(provider)?;
        self.models.insert(provider.into(), (now, models.clone()));
        Ok(models)
    }

    // ---- events ----

    pub fn on_removed(&mut self, id: &str) {
        self.inspect.remove(id);
        self.active.remove(id);
        self.drop_recovery(id, "conversation archived or deleted");
        for changed in [self.state.handled.remove(id).is_some(), self.state.origins.remove(id).is_some()] {
            self.dirty |= changed;
        }
    }

    fn drop_recovery(&mut self, id: &str, why: &str) {
        if let Some(r) = self.state.recoveries.remove(id) {
            self.state.handled.insert(id.into(), key(&r.epoch, r.seq));
            self.dirty = true;
            self.info("recovery.dropped", json!({ "agent": id, "reason": why }));
        }
    }

    fn excluded(&self, a: &Agent) -> bool {
        a.background
            || a.labels.get("paseo-router").is_some_and(|v| v == "off")
            || self.config.by_id(&a.provider).is_none()
            || self.config.recovery.exclude_paths.iter().any(|p| std::path::Path::new(&a.cwd).starts_with(p))
    }

    pub fn on_agent(&mut self, a: &Agent, now: i64) {
        if a.archived {
            return self.on_removed(&a.id);
        }
        if !a.busy() {
            self.active.remove(&a.id);
        }
        if let Some(r) = self.state.recoveries.get(&a.id) {
            if self.excluded(a) {
                return self.drop_recovery(&a.id, "opted out");
            }
            if r.phase == Phase::Sent {
                if a.busy() {
                    self.confirm(a, now);
                }
            } else if a.busy() {
                self.drop_recovery(&a.id, "conversation continued without the router");
            } else if a.provider != r.provider {
                self.drop_recovery(&a.id, "provider changed by the user");
            }
            return;
        }
        let failed = a.status == "error" || (a.status == "closed" && a.attention.as_deref() == Some("error"));
        if failed && !self.excluded(a) {
            self.inspect.entry(a.id.clone()).or_insert((now, 0));
        } else {
            self.inspect.remove(&a.id);
        }
    }

    pub fn on_usage(&mut self, report: Report, now: i64) {
        self.store(report);
        self.wake_if_ready(now);
    }

    /// Rechecks waiting conversations at once when any provider has quota: a reset can come early,
    /// or while the router was not running.
    pub fn wake_if_ready(&mut self, now: i64) {
        let ready = self.config.ordered().iter().any(|p| matches!(self.quota(p, "", now), Quota::Ready { .. }));
        for r in self.state.recoveries.values_mut().filter(|_| ready) {
            if r.phase == Phase::Waiting && r.category == Category::Quota {
                r.due = r.due.min(now);
            }
        }
    }

    /// Paseo delivered the message. The new turn may already have ended, or failed in its own right.
    fn confirm(&mut self, a: &Agent, now: i64) {
        if let Some(r) = self.state.recoveries.remove(&a.id) {
            self.state.handled.insert(a.id.clone(), key(&r.epoch, r.seq));
            self.dirty = true;
            self.info("recovery.confirmed", json!({ "agent": a.id }));
            if a.busy() {
                self.active.insert(a.id.clone());
            } else {
                self.on_agent(a, now);
            }
        }
    }

    // ---- time ----

    pub fn next_due(&self) -> Option<i64> {
        let inspect = self.inspect.values().map(|(due, _)| *due);
        if self.paused {
            return inspect.min();
        }
        let open = self.state.recoveries.values().filter(|r| r.phase != Phase::Attention);
        inspect.chain(open.map(|r| r.due.max(self.next_dispatch))).min()
    }

    /// Does everything that is due. An `Err` means the connection is gone; state stays valid.
    pub fn tick(&mut self, paseo: &mut dyn Paseo, now: i64) -> Result<()> {
        let due: Vec<_> = self.inspect.iter().filter(|(_, (t, _))| *t <= now).map(|(id, _)| id.clone()).collect();
        for id in due {
            self.inspect_failure(paseo, &id, now)?;
        }
        if self.paused {
            return Ok(());
        }
        // Oldest failure first, so no conversation starves.
        let mut due: Vec<_> = self
            .state
            .recoveries
            .values()
            .filter(|r| r.phase != Phase::Attention && r.due <= now)
            .map(|r| (r.since, r.agent.clone()))
            .collect();
        due.sort();
        for (_, id) in due {
            if now < self.next_dispatch {
                break;
            }
            self.advance(paseo, &id, now)?;
        }
        Ok(())
    }

    fn inspect_failure(&mut self, paseo: &mut dyn Paseo, id: &str, now: i64) -> Result<()> {
        let tries = self.inspect.remove(id).map_or(0, |(_, n)| n);
        let tail = match paseo.tail(id) {
            Ok(tail) => tail,
            Err(Error::Lost(e)) => {
                self.inspect.insert(id.into(), (now, tries));
                return Err(Error::Lost(e));
            }
            Err(e) => {
                (self.log)("warn", "inspect.failed", json!({ "agent": id, "error": e.to_string() }));
                return Ok(());
            }
        };
        let failure = key(&tail.epoch, tail.seq);
        if tail.agent.busy() || self.state.handled.get(id) == Some(&failure) {
            return Ok(());
        }
        let Some((mut category, code)) = tail.last_text.as_deref().and_then(classify) else {
            // Paseo publishes the status before it writes the error entry.
            if tries < 3 {
                self.inspect.insert(id.into(), (now + 2, tries + 1));
            }
            return Ok(());
        };
        let oldest = self.state.installed_at.max(now - self.config.recovery.max_failure_age_hours * HOUR);
        let a = tail.agent;
        let Some(provider) = self.config.by_id(&a.provider).cloned() else { return Ok(()) };
        if tail.last_at < oldest {
            self.settle(id, failure);
            return Ok(());
        }
        if matches!(category, Category::Quota | Category::RateLimit)
            && let Err(Error::Lost(e)) = self.refresh_usage(paseo, true, now)
        {
            self.inspect.insert(id.into(), (now, tries));
            return Err(Error::Lost(e));
        }
        let quota = self.quota(&provider, &a.model, now);
        if category == Category::RateLimit && matches!(quota, Quota::Exhausted { .. }) {
            category = Category::Quota;
        }
        self.info(
            "failure.classified",
            json!({ "agent": id, "provider": a.provider, "model": a.model, "category": category, "code": code }),
        );
        let retry = matches!(category, Category::RateLimit | Category::Outage) && self.config.recovery.retry_transient;
        if category != Category::Quota && !retry {
            self.settle(id, failure);
            return Ok(());
        }
        let recent = self.recent(id, now);
        let mut phase = Phase::Waiting;
        let mut note = String::new();
        if category == Category::Quota {
            // Usage can lag behind the refusal, and the refusal is the better evidence.
            if !matches!(quota, Quota::Exhausted { .. }) {
                self.state.blocks.insert(a.provider.clone(), now + HOUR / 4);
            }
        } else if recent >= 3 {
            (phase, note) = (Phase::Attention, "still failing after 3 retries".into());
        }
        if recent >= self.config.recovery.max_recoveries_per_conversation_per_hour {
            (phase, note) = (Phase::Attention, "too many recoveries in the last hour".into());
        }
        let tier = a.labels.get("paseo-router.tier").and_then(|t| Tier::parse(t)).or_else(|| tier_of(&provider, &a.model));
        self.state.origins.entry(id.into()).or_default().insert(
            a.provider.clone(),
            Target { provider: a.provider.clone(), model: a.model.clone(), mode: a.mode.clone(), effort: a.effort.clone() },
        );
        let due = if category == Category::Quota { now } else { now + backoff(recent as u32) };
        self.state.recoveries.insert(
            id.into(),
            Recovery {
                agent: id.into(),
                title: a.title,
                provider: a.provider,
                model: a.model,
                mode: a.mode,
                effort: a.effort,
                tier,
                category,
                epoch: tail.epoch,
                seq: tail.seq,
                since: tail.last_at,
                due,
                tries: 0,
                phase,
                note,
                target: None,
                reconciled: false,
            },
        );
        self.dirty = true;
        Ok(())
    }

    fn settle(&mut self, id: &str, failure: String) {
        self.state.handled.insert(id.into(), failure);
        self.dirty = true;
    }

    fn recent(&self, id: &str, now: i64) -> usize {
        self.state.history.iter().filter(|h| h.agent == id && h.at > now - HOUR).count()
    }

    fn hold(&mut self, id: &str, phase: Phase, due: i64, note: String) {
        if let Some(r) = self.state.recoveries.get_mut(id) {
            let event = if phase == Phase::Attention { "recovery.needs_user" } else { "recovery.waiting" };
            let changed = r.note != note || r.phase != phase || r.due != due;
            (r.phase, r.due, r.note) = (phase, due, note.clone());
            if changed {
                self.dirty = true;
                self.info(event, json!({ "agent": id, "until": iso(due), "reason": note }));
            }
        }
    }

    // ---- recovery ----

    fn advance(&mut self, paseo: &mut dyn Paseo, id: &str, now: i64) -> Result<()> {
        let mut r = self.state.recoveries[id].clone();
        // Never act on remembered state: the user may have moved on while the router was offline.
        let tail = match paseo.tail(id) {
            Ok(tail) => tail,
            Err(Error::Lost(e)) => return Err(Error::Lost(e)),
            Err(e) => {
                self.drop_recovery(id, &format!("conversation unreadable: {e}"));
                return Ok(());
            }
        };
        let moved = tail.epoch != r.epoch || tail.seq != r.seq;
        let a = &tail.agent;
        let sent = r.phase == Phase::Sent;
        if sent && (moved || a.busy()) {
            self.confirm(a, now);
            return Ok(());
        }
        if a.archived || a.busy() || moved || a.provider != r.provider {
            self.drop_recovery(id, "conversation changed since the failure");
            return Ok(());
        }
        if self.excluded(a) {
            self.drop_recovery(id, "opted out");
            return Ok(());
        }
        if a.pending_permissions > 0 {
            self.hold(id, Phase::Attention, now, "waiting for your answer to a permission request".into());
            return Ok(());
        }
        if let Some(tool) = tail.open_tool.filter(|_| !r.reconciled) {
            self.hold(id, Phase::Attention, now, format!("`{tool}` was cut off and its outcome is unknown"));
            return Ok(());
        }
        if sent {
            // The stored target was derived from settings that no longer hold.
            if a.model != r.model || a.mode != r.mode || a.effort != r.effort {
                self.hold(id, Phase::Attention, now, "settings changed while it was being continued".into());
            } else if r.tries >= 3 {
                self.hold(id, Phase::Attention, now, "Paseo accepted the message but the conversation did not start".into());
            } else {
                self.send(paseo, id, r.target.clone().expect("a sent recovery has a target"), now)?;
            }
            return Ok(());
        }
        // Settings the user changed while it waited win over the ones it failed with.
        if a.model != r.model || a.mode != r.mode || a.effort != r.effort {
            let labelled = a.labels.get("paseo-router.tier").and_then(|t| Tier::parse(t));
            r.tier = labelled.or_else(|| self.config.by_id(&a.provider).and_then(|p| tier_of(p, &a.model)));
            (r.model, r.mode, r.effort) = (a.model.clone(), a.mode.clone(), a.effort.clone());
            self.state.recoveries.insert(id.into(), r.clone());
            self.dirty = true;
        }
        if self.active.len() >= self.config.recovery.max_concurrent {
            self.hold(id, Phase::Waiting, now + 30, "waiting for other resumed conversations".into());
            return Ok(());
        }
        let target = if r.category == Category::Quota {
            self.refresh_usage(paseo, r.tries > 0 || now - self.usage_at > 300, now).or_else(|e| match e {
                Error::Lost(_) => Err(e),
                Error::Rejected(_) => Ok(()),
            })?;
            match self.choose(paseo, &r, now)? {
                Decision::Go(target) => target,
                Decision::Wait(due, why) => {
                    self.hold(id, Phase::Waiting, due, why);
                    if let Some(r) = self.state.recoveries.get_mut(id) {
                        r.tries += 1;
                    }
                    return Ok(());
                }
            }
        } else {
            Target { provider: r.provider.clone(), model: r.model.clone(), mode: r.mode.clone(), effort: r.effort.clone() }
        };
        let hourly = self.state.history.iter().filter(|h| h.at > now - HOUR && h.from != h.to).count();
        if target.provider != r.provider && hourly >= self.config.recovery.max_failovers_per_hour {
            self.hold(id, Phase::Waiting, now + 600, "failover limit for this hour reached".into());
            return Ok(());
        }
        if self.dry_run || !self.config.enabled {
            self.info("dry_run.would_resume", json!({ "agent": id, "from": r.provider, "target": target }));
            self.settle(id, key(&r.epoch, r.seq));
            self.state.recoveries.remove(id);
            return Ok(());
        }
        let r = self.state.recoveries.get_mut(id).expect("checked above");
        r.tries = 0;
        self.send(paseo, id, target, now)
    }

    /// Records the intent, sends, and waits for the conversation to be seen running.
    fn send(&mut self, paseo: &mut dyn Paseo, id: &str, target: Target, now: i64) -> Result<()> {
        let r = self.state.recoveries.get_mut(id).expect("caller holds this recovery");
        let first = r.phase != Phase::Sent;
        r.phase = Phase::Sent;
        r.target = Some(target.clone());
        r.due = now + CONFIRM_AFTER;
        r.tries += 1;
        r.note = format!("continuing on {}", target.provider);
        let (from, title, category) = (r.provider.clone(), r.title.clone(), r.category);
        let message_id = format!("paseo-router:{}:{}:{}", r.epoch, r.seq, target.provider);
        let text = prompt(category, &from, &target.provider);
        self.next_dispatch = now + DISPATCH_SPACING;
        // Recorded before sending, so the hourly limits also count a send whose reply is lost.
        if first {
            let to = target.provider.clone();
            self.state.history.push(Resumed { at: now, agent: id.into(), title, from: from.clone(), to, category });
            let extra = self.state.history.len().saturating_sub(200);
            self.state.history.drain(..extra);
            self.info("recovery.sent", json!({ "agent": id, "from": from, "target": target, "category": category }));
        }
        (self.save)(&self.state);
        let switch = (target.provider != from).then_some(&target);
        match paseo.resume(id, &message_id, &text, switch) {
            Ok(()) => Ok(()),
            Err(Error::Lost(e)) => Err(Error::Lost(e)),
            // Paseo cannot tell whether an earlier attempt reached the provider, so neither can we.
            Err(Error::Rejected(e)) => {
                self.hold(id, Phase::Attention, now, format!("Paseo refused to continue: {e}"));
                Ok(())
            }
        }
    }

    fn choose(&mut self, paseo: &mut dyn Paseo, r: &Recovery, now: i64) -> Result<Decision> {
        let mut providers: Vec<Provider> = self.config.ordered().into_iter().cloned().collect();
        match self.config.routing.strategy {
            Strategy::StickyPriority => providers.sort_by_key(|p| p.id != r.provider),
            Strategy::Priority => {}
            Strategy::RemainingQuota => {
                let left = |p: &Provider| match self.quota(p, "", now) {
                    Quota::Ready { remaining } => remaining,
                    _ => -1.0,
                };
                providers.sort_by(|a, b| left(b).total_cmp(&left(a)));
            }
            Strategy::RoundRobin => {
                let n = providers.len().max(1);
                providers.rotate_left(self.state.round_robin % n);
            }
        }
        let mut until: Option<i64> = None;
        let mut unknown = false;
        let mut reasons = Vec::new();
        for p in &providers {
            let own = p.id == r.provider;
            let allowed = if own { self.config.recovery.resume_after_reset } else { self.config.recovery.automatic_failover };
            if !allowed {
                continue;
            }
            let target = if own {
                Target { provider: p.id.clone(), model: r.model.clone(), mode: r.mode.clone(), effort: r.effort.clone() }
            } else {
                match self.equivalent(paseo, p, r, now)? {
                    Ok(target) => target,
                    Err(why) => {
                        reasons.push(format!("{}: {why}", p.id));
                        continue;
                    }
                }
            };
            if !own && let Some(why) = self.metered(p) {
                reasons.push(format!("{}: {why}", p.id));
                continue;
            }
            match self.quota(p, &target.model, now) {
                Quota::Ready { .. } => {
                    self.state.round_robin = self.state.round_robin.wrapping_add(1);
                    return Ok(Decision::Go(target));
                }
                Quota::Unknown(_) if self.config.billing.allow_unknown_quota => return Ok(Decision::Go(target)),
                Quota::Exhausted { until: Some(t) } => {
                    until = Some(until.map_or(t, |u| u.min(t)));
                    reasons.push(format!("{}: exhausted until {}", p.id, iso(t)));
                }
                Quota::Exhausted { until: None } => {
                    unknown = true;
                    reasons.push(format!("{}: exhausted, reset time unknown", p.id));
                }
                Quota::Unknown(why) => {
                    unknown = true;
                    reasons.push(format!("{}: {why}", p.id));
                }
            }
        }
        let retry = now + backoff(r.tries);
        let due = match until {
            Some(t) if unknown => t.min(retry),
            Some(t) => t,
            None => retry,
        };
        Ok(Decision::Wait(due.max(now + RESET_MARGIN), reasons.join("; ")))
    }

    /// The same tier on another provider, or why there is none.
    fn equivalent(
        &mut self,
        paseo: &mut dyn Paseo,
        p: &Provider,
        r: &Recovery,
        now: i64,
    ) -> Result<std::result::Result<Target, String>> {
        let Some(tier) = r.tier else {
            return Ok(Err(format!("no tier known for {}", r.model)));
        };
        let origin = self.state.origins.get(&r.agent).and_then(|o| o.get(&p.id)).cloned();
        let mode = match (&r.mode, p.mode_from.get(r.mode.as_deref().unwrap_or(""))) {
            (_, Some(mode)) => Some(mode.clone()),
            (Some(mode), None) => return Ok(Err(format!("no equivalent of permission mode `{mode}`"))),
            (None, None) => return Ok(Err("permission mode unknown".into())),
        };
        let models = match self.models(paseo, &p.id, now) {
            Ok(models) => models,
            Err(Error::Lost(e)) => return Err(Error::Lost(e)),
            Err(Error::Rejected(e)) => return Ok(Err(e)),
        };
        // Go back to the model the conversation had there, when it is the same tier.
        let previous = origin.as_ref().filter(|o| tier_of(p, &o.model) == Some(tier));
        let model = previous.and_then(|o| models.iter().find(|m| m.id == o.model).cloned());
        let Some(model) = model.or_else(|| resolve(p, tier, &models)) else {
            return Ok(Err(format!("no {} model", tier.name())));
        };
        let effort = previous
            .and_then(|o| o.effort.clone())
            .or_else(|| p.reasoning.get(tier.name()).cloned())
            .or_else(|| r.effort.clone())
            .filter(|e| model.efforts.contains(e));
        Ok(Ok(Target { provider: p.id.clone(), model: model.id, mode, effort }))
    }

    /// `paseo-router retry`: the user has checked an unclear outcome.
    pub fn retry(&mut self, id: &str, now: i64) {
        if let Some(r) = self.state.recoveries.get_mut(id)
            && r.phase != Phase::Sent
        {
            (r.phase, r.due, r.reconciled, r.tries) = (Phase::Waiting, now, true, 0);
            self.dirty = true;
        }
    }

    pub fn cancel(&mut self, id: &str) {
        self.drop_recovery(id, "cancelled with `paseo-router cancel`");
    }

    // ---- delegation profiles ----

    /// Points Paseo's architect, worker and mechanical profiles at a provider with quota left.
    pub fn sync_profiles(&mut self, paseo: &mut dyn Paseo, now: i64) -> Result<()> {
        if !self.config.profiles.manage || self.dry_run || self.paused || !self.config.enabled {
            return Ok(());
        }
        let providers: Vec<Provider> = self.config.ordered().into_iter().cloned().collect();
        let mut wanted = Vec::new();
        for tier in TIERS {
            for p in &providers {
                let models = self.models(paseo, &p.id, now)?;
                let Some(model) = resolve(p, tier, &models) else { continue };
                if self.metered(p).is_some() || !matches!(self.quota(p, &model.id, now), Quota::Ready { .. }) {
                    continue;
                }
                let mut profile = json!({
                    "id": format!("{PROFILE_PREFIX}{}", tier.name()),
                    "name": tier.name(),
                    "provider": p.id,
                    "model": model.id,
                    "notes": notes(tier),
                });
                if let Some(e) = p.reasoning.get(tier.name()).filter(|e| model.efforts.contains(e)) {
                    profile["thinkingOptionId"] = json!(e);
                }
                wanted.push(profile);
                break;
            }
        }
        // With nothing available, the last known profiles are still the best answer.
        if wanted.len() < TIERS.len() {
            return Ok(());
        }
        let current = paseo.profiles()?;
        let (ours, mut others): (Vec<_>, Vec<_>) = current.into_iter().partition(is_ours);
        let same = ours.len() == wanted.len()
            && ours.iter().zip(&wanted).all(|(a, b)| {
                ["id", "provider", "model", "thinkingOptionId", "notes"].iter().all(|k| a[*k] == b[*k])
            });
        if !same {
            self.info("profiles.updated", json!({ "profiles": wanted }));
            others.extend(wanted);
            paseo.set_profiles(others)?;
        }
        Ok(())
    }
}

pub fn is_ours(profile: &Value) -> bool {
    profile["id"].as_str().is_some_and(|id| id.starts_with(PROFILE_PREFIX))
}

fn notes(tier: Tier) -> &'static str {
    match tier {
        Tier::Architect => "Architecture, planning, difficult debugging, ambiguous requirements, and review of delegated work.",
        Tier::Worker => "Implementing well-defined features, tests, refactoring, and moderately complex investigation.",
        Tier::Mechanical => "Mechanical edits, renames, formatting, clearly specified commands, and gathering information.",
    }
}

fn prompt(category: Category, from: &str, to: &str) -> String {
    let cause = match category {
        Category::Quota if from == to => format!("the {from} subscription limit, which has now reset"),
        Category::Quota => format!("the {from} subscription limit, so this conversation moved to {to}"),
        _ => format!("a temporary {from} failure"),
    };
    format!(
        "[paseo-router] The previous turn was interrupted by {cause}. The user did not stop it. \
         Continue my last request from where it was interrupted.\n\n\
         Before doing anything, check what is already done (files, git status and log, running processes). \
         Do not repeat finished steps. If you cannot tell whether an action with outside effects \
         (push, deploy, message, payment, deletion) went through, verify it, and ask me if you still cannot tell."
    )
}
