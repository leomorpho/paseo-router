mod client;
mod config;
mod engine;
mod install;
mod model;
mod state;
#[cfg(test)]
mod tests;

use client::{Client, Error, Event, Paseo};
use config::Config;
use engine::{Engine, Quota, resolve, tier_of};
use model::{TIERS, iso};
use serde_json::{Value, json};
use state::{Phase, State};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HELP: &str = "\
paseo-router: continue Paseo conversations when a subscription runs out

  status              subscriptions, waiting conversations, recent recoveries, daemon health
  providers           usage windows and reset times
  models              models Paseo offers and the tier each belongs to
  sessions            conversations with provider, model and tier
  queue               interrupted conversations and why they wait
  logs [n]            last n log lines (default 40)
  doctor              check the installation
  pause | resume      stop or restart automatic actions
  retry <id>          release a conversation that needs you
  cancel <id>         stop recovering a conversation
  install | uninstall | restart
  run [--dry-run]     run in the foreground; --dry-run only logs decisions";

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn state_path() -> PathBuf {
    config::dir().join("state.json")
}

/// The CLI leaves requests here; the daemon reads them before it acts and at least once a minute.
fn command_path(name: &str) -> PathBuf {
    config::dir().join("commands").join(name)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["run"] => run(false),
        ["run", "--dry-run"] => run(true),
        ["status"] => status(),
        ["providers"] => providers(),
        ["models"] => models(),
        ["sessions"] => sessions(),
        ["queue"] => queue(),
        ["logs"] => logs(40),
        ["logs", n] => n.parse().map_err(|_| "logs takes a number".into()).and_then(logs),
        ["doctor"] => doctor(),
        ["pause"] => put_command("pause").map(|()| println!("Paused. `paseo-router resume` turns it back on.")),
        ["resume"] => match fs::remove_file(command_path("pause")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => {
                println!("Running. Waiting conversations are picked up within a minute.");
                Ok(())
            }
        },
        ["retry", id] => find(id).and_then(|id| put_command(&format!("retry-{id}"))).map(|()| println!("Picked up within a minute.")),
        ["cancel", id] => find(id).and_then(|id| put_command(&format!("cancel-{id}"))).map(|()| println!("Cancelled.")),
        ["install"] => install::install(),
        ["uninstall"] => install::uninstall(),
        ["restart"] => install::restart(),
        _ => {
            println!("{HELP}");
            Ok(())
        }
    };
    if let Err(e) = result {
        eprintln!("paseo-router: {e}");
        std::process::exit(1);
    }
}

fn put_command(name: &str) -> Result<(), String> {
    let path = command_path(name);
    fs::create_dir_all(path.parent().expect("has a parent")).map_err(|e| e.to_string())?;
    fs::write(path, "").map_err(|e| e.to_string())
}

fn find(prefix: &str) -> Result<String, String> {
    let state = State::load(&state_path())?;
    let found: Vec<_> = state.recoveries.keys().filter(|id| id.starts_with(prefix)).collect();
    match found.as_slice() {
        [id] => Ok((*id).clone()),
        [] => Err(format!("no interrupted conversation matches `{prefix}`")),
        _ => Err(format!("`{prefix}` matches several conversations")),
    }
}

// ---- daemon ----

fn logger(debug: bool) -> Box<dyn FnMut(&str, &str, Value)> {
    let path = config::log_path();
    let _ = fs::create_dir_all(path.parent().expect("has a parent"));
    Box::new(move |level, event, data| {
        if level == "debug" && !debug {
            return;
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() > 5_000_000) {
            let _ = fs::rename(&path, path.with_extension("log.1"));
        }
        let mut line = json!({ "time": iso(now()), "level": level, "event": event });
        if let (Some(line), Value::Object(data)) = (line.as_object_mut(), data) {
            line.extend(data);
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{line}");
        }
    })
}

fn run(dry_run: bool) -> Result<(), String> {
    let config = Config::load()?;
    fs::create_dir_all(config::dir()).map_err(|e| e.to_string())?;
    // Two routers would both answer the same failure.
    let mut lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config::dir().join("lock"))
        .map_err(|e| e.to_string())?;
    lock.try_lock().map_err(|_| "another paseo-router is already running")?;
    lock.set_len(0).and_then(|()| write!(lock, "{}", std::process::id())).map_err(|e| e.to_string())?;

    let path = state_path();
    let mut state = State::load(&path)?;
    if state.installed_at == 0 {
        state.installed_at = now();
    }
    let address = config.paseo_address.clone();
    let mut log = logger(config.log_level == "debug");
    log("info", "router.started", json!({ "version": env!("CARGO_PKG_VERSION"), "dry_run": dry_run }));
    let mut engine = Engine::new(config, state, log);
    engine.dry_run = dry_run;
    engine.dirty = true;
    engine.save = Box::new(move |state| {
        // Without a saved record a crash could repeat work, so do not carry on.
        state.save(&path).unwrap_or_else(|e| panic!("cannot save {}: {e}", path.display()));
    });

    let mut wait = 1;
    let mut reported = String::new();
    loop {
        let connected = now();
        let error = match serve(&mut engine, &address) {
            Ok(never) => match never {},
            Err(e) => e.to_string(),
        };
        flush(&mut engine);
        if now() - connected > 60 {
            wait = 1;
        }
        if error != reported {
            (engine.log)("warn", "paseo.disconnected", json!({ "error": error }));
            reported = error;
        }
        std::thread::sleep(Duration::from_secs(wait));
        wait = (wait * 2).min(60);
    }
}

enum Never {}

fn flush(engine: &mut Engine) {
    if std::mem::take(&mut engine.dirty) {
        (engine.save)(&engine.state);
    }
}

fn read_commands(engine: &mut Engine) {
    engine.paused = command_path("pause").exists();
    let Ok(files) = fs::read_dir(config::dir().join("commands")) else { return };
    for file in files.flatten() {
        let name = file.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_prefix("retry-") {
            engine.retry(id, now());
        } else if let Some(id) = name.strip_prefix("cancel-") {
            engine.cancel(id);
        } else {
            continue;
        }
        let _ = fs::remove_file(file.path());
    }
}

fn reconcile(engine: &mut Engine, client: &mut Client) -> Result<(), Error> {
    let agents = client.agents(false)?;
    let known: Vec<_> = engine.state.recoveries.keys().chain(engine.state.handled.keys()).cloned().collect();
    for id in known {
        if !agents.iter().any(|a| a.id == id) {
            engine.on_removed(&id);
        }
    }
    for a in &agents {
        engine.on_agent(a, now());
    }
    Ok(())
}

fn serve(engine: &mut Engine, address: &str) -> Result<Never, Error> {
    let mut client = Client::connect(address, "paseo-router")?;
    (engine.log)("info", "paseo.connected", json!({ "version": client.version }));
    client.subscribe_usage()?;
    client.agents(true)?;
    reconcile(engine, &mut client)?;
    engine.refresh_usage(&mut client, false, now())?;
    engine.wake_if_ready(now());
    let mut last = now();
    let mut synced = 0;
    loop {
        // Timers stop while the Mac sleeps. A jump in the wall clock means it just woke.
        if now() - last > 150 {
            (engine.log)("info", "clock.jumped", json!({ "seconds": now() - last }));
            reconcile(engine, &mut client)?;
            engine.refresh_usage(&mut client, false, now())?;
            engine.wake_if_ready(now());
        }
        last = now();
        read_commands(engine);
        engine.tick(&mut client, now())?;
        // Resets pass without an event, so look again every 15 minutes. This reads no usage.
        if engine.usage_at > synced || now() - synced > 900 {
            engine.sync_profiles(&mut client, now())?;
            synced = now();
        }
        flush(engine);
        let wait = engine.next_due().map_or(60, |t| (t - now()).clamp(1, 60));
        match client.next_event(Duration::from_secs(wait as u64))? {
            Some(Event::Agent(a)) => engine.on_agent(&a, now()),
            Some(Event::Removed(id)) => engine.on_removed(&id),
            Some(Event::Usage(report)) => {
                engine.on_usage(report, now());
                synced = 0;
            }
            None => client.ping()?,
        }
    }
}

// ---- CLI ----

fn local(t: i64) -> String {
    let left = t - now();
    let (h, m) = (left.abs() / 3600, left.abs() / 60 % 60);
    if left >= 0 { format!("{} (in {h}h{m:02}m)", iso(t)) } else { format!("{} ({h}h{m:02}m ago)", iso(t)) }
}

fn observer() -> Result<(Engine, Client), String> {
    let config = Config::load()?;
    let mut client = Client::connect(&config.paseo_address, "paseo-router-cli").map_err(|e| e.to_string())?;
    let mut engine = Engine::new(config, State::load(&state_path())?, Box::new(|_, _, _| {}));
    engine.refresh_usage(&mut client, false, now()).map_err(|e| e.to_string())?;
    Ok((engine, client))
}

fn daemon() -> Option<(String, String)> {
    let pid = fs::read_to_string(config::dir().join("lock")).ok().filter(|p| !p.is_empty())?;
    let lock = fs::File::open(config::dir().join("lock")).ok()?;
    if lock.try_lock().is_ok() {
        return None;
    }
    let out = std::process::Command::new("ps").args(["-o", "rss=,time=,etime=", "-p", &pid]).output().ok()?;
    let out = String::from_utf8_lossy(&out.stdout).into_owned();
    let f: Vec<_> = out.split_whitespace().collect();
    let [rss, cpu, up] = f.as_slice() else { return None };
    let mb = rss.parse::<f64>().unwrap_or(0.0) / 1024.0;
    Some((pid, format!("{mb:.1} MB memory, {cpu} CPU time, up {up}")))
}

fn status() -> Result<(), String> {
    match daemon() {
        Some((pid, usage)) => println!("Daemon: running (pid {pid}), {usage}"),
        None => println!("Daemon: NOT RUNNING"),
    }
    if command_path("pause").exists() {
        println!("Paused: no automatic actions until `paseo-router resume`");
    }
    println!("\nSubscriptions");
    providers()?;
    println!("\nInterrupted conversations");
    queue()?;
    let state = State::load(&state_path())?;
    println!("\nRecent recoveries");
    if state.history.is_empty() {
        println!("  none");
    }
    for h in state.history.iter().rev().take(5) {
        println!("  {}  {} -> {}  {}", iso(h.at), h.from, h.to, h.title);
    }
    println!("\nConversations");
    sessions()
}

fn providers() -> Result<(), String> {
    let (engine, _) = observer()?;
    for p in engine.config.providers.values() {
        if !p.enabled {
            println!("  {:<12} disabled in config", p.id);
            continue;
        }
        let state = match engine.quota(p, "", now()) {
            Quota::Ready { remaining } => format!("available, {remaining:.0}% left"),
            Quota::Exhausted { until: Some(t) } => format!("EXHAUSTED until {}", local(t)),
            Quota::Exhausted { until: None } => "EXHAUSTED, reset time unknown".into(),
            Quota::Unknown(why) => format!("unknown: {why}"),
        };
        let plan = engine.report(p).map_or("", |r| r.plan.as_str());
        println!("  {:<12} {state}  [{plan}]", p.id);
        if let Some(why) = engine.metered(p) {
            println!("    never switched to: {why}");
        }
        for w in engine.report(p).and_then(|r| r.windows.as_ref()).into_iter().flatten() {
            println!("    {:<22} {:>3.0}% used, resets {}", w.label, w.used, w.resets_at.map_or("unknown".into(), local));
        }
    }
    Ok(())
}

fn models() -> Result<(), String> {
    let (engine, mut client) = observer()?;
    for p in engine.config.ordered() {
        let models = client.models(&p.id).map_err(|e| e.to_string())?;
        println!("{}", p.id);
        for tier in TIERS {
            let chosen = resolve(p, tier, &models).map_or("none".into(), |m| m.id);
            let effort = p.reasoning.get(tier.name()).map_or("same as before the switch", String::as_str);
            println!("  {:<11} -> {chosen}  (effort: {effort})", tier.name());
        }
        for m in &models {
            println!("    {:<28} {}", m.id, tier_of(p, &m.id).map_or("no tier: waits for its own reset", |t| t.name()));
        }
    }
    Ok(())
}

fn sessions() -> Result<(), String> {
    let config = Config::load()?;
    let mut client = Client::connect(&config.paseo_address, "paseo-router-cli").map_err(|e| e.to_string())?;
    for a in client.agents(false).map_err(|e| e.to_string())? {
        let tier = config.by_id(&a.provider).and_then(|p| tier_of(p, &a.model)).map_or("-", |t| t.name());
        println!("  {}  {:<8} {:<11} {}/{}  {}", &a.id[..8.min(a.id.len())], a.status, tier, a.provider, a.model, a.title);
    }
    Ok(())
}

fn queue() -> Result<(), String> {
    let state = State::load(&state_path())?;
    if state.recoveries.is_empty() {
        println!("  none");
    }
    for r in state.recoveries.values() {
        let when = match r.phase {
            Phase::Waiting => format!("next check {}", local(r.due)),
            Phase::Sent => "continuing now".into(),
            Phase::Attention => "NEEDS YOU".into(),
        };
        println!("  {}  {}  {}\n      {}", &r.agent[..8.min(r.agent.len())], when, r.title, r.note);
    }
    Ok(())
}

fn logs(n: usize) -> Result<(), String> {
    let text = fs::read_to_string(config::log_path()).map_err(|e| e.to_string())?;
    let lines: Vec<_> = text.lines().collect();
    for line in &lines[lines.len().saturating_sub(n)..] {
        println!("{line}");
    }
    Ok(())
}

fn doctor() -> Result<(), String> {
    let mut ok = true;
    let mut check = |name: &str, result: Result<String, String>| {
        let (mark, detail) = match result {
            Ok(d) => ("ok  ", d),
            Err(e) => {
                ok = false;
                ("FAIL", e)
            }
        };
        println!("{mark} {name}: {detail}");
    };
    check("config", Config::load().map(|c| if c.enabled { "enabled".into() } else { "observing only".into() }));
    check("launchd service", if config::plist_path().exists() { Ok("installed".into()) } else { Err("run `paseo-router install`".into()) });
    check("daemon", daemon().map(|d| d.1).ok_or("not running".into()));
    match observer() {
        Ok((engine, client)) => {
            check("Paseo", Ok(client.version.clone()));
            for p in engine.config.ordered() {
                check(&format!("{} usage", p.id), match engine.quota(p, "", now()) {
                    Quota::Unknown(why) => Err(why),
                    _ => Ok("readable".into()),
                });
            }
        }
        Err(e) => check("Paseo", Err(e)),
    }
    if ok { Ok(()) } else { Err("some checks failed".into()) }
}
