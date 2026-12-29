//! The per-user launchd service.
use crate::client::{Client, Paseo};
use crate::config;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::process::Command;

const LABEL: &str = "com.leoaudibert.paseo-router";

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn launchctl(args: &[&str]) -> Result<(), String> {
    let out = Command::new("launchctl").args(args).output().map_err(err)?;
    if out.status.success() { Ok(()) } else { Err(format!("launchctl {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim())) }
}

fn domain() -> Result<String, String> {
    let home = std::env::var("HOME").map_err(err)?;
    Ok(format!("gui/{}", fs::metadata(home).map_err(err)?.uid()))
}

fn stop() -> Result<(), String> {
    let service = format!("{}/{LABEL}", domain()?);
    let _ = launchctl(&["bootout", &service]);
    // bootout returns before the process is gone, and bootstrap fails until it is.
    for _ in 0..50 {
        if launchctl(&["print", &service]).is_err() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("the old service did not stop".into())
}

pub fn install() -> Result<(), String> {
    let bin = config::bin_path();
    let plist = config::plist_path();
    let log = config::log_path();
    for dir in [bin.parent(), plist.parent(), log.parent(), Some(config::dir().as_path())].into_iter().flatten() {
        fs::create_dir_all(dir).map_err(err)?;
    }
    let me = std::env::current_exe().map_err(err)?;
    if me != bin {
        let tmp = bin.with_extension("new");
        fs::copy(&me, &tmp).map_err(err)?;
        fs::rename(&tmp, &bin).map_err(err)?;
    }
    let cfg = config::dir().join("config.toml");
    if !cfg.exists() {
        fs::write(&cfg, config::DEFAULT).map_err(err)?;
    }
    config::Config::load()?;
    let errors = log.with_file_name("stderr.log");
    fs::write(
        &plist,
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Background</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict></plist>
"#,
            bin.display(),
            errors.display()
        ),
    )
    .map_err(err)?;
    stop()?;
    launchctl(&["bootstrap", &domain()?, &plist.to_string_lossy()])?;
    println!("Installed and running.\n  config  {}\n  logs    {}", cfg.display(), log.display());
    Ok(())
}

pub fn restart() -> Result<(), String> {
    config::Config::load()?;
    launchctl(&["kickstart", "-k", &format!("{}/{LABEL}", domain()?)])
}

pub fn uninstall() -> Result<(), String> {
    stop()?;
    let removed = config::Config::load().map_err(crate::client::Error::Rejected).and_then(|c| {
        let mut client = Client::connect(&c.paseo_address, "paseo-router-cli")?;
        let all = client.profiles()?;
        let kept: Vec<_> = all.iter().filter(|p| !crate::engine::is_ours(p)).cloned().collect();
        if kept.len() < all.len() { client.set_profiles(kept) } else { Ok(()) }
    });
    if let Err(e) = removed {
        println!("Paseo still has the architect, worker and mechanical profiles ({e}). Remove them in its settings.");
    }
    for path in [config::plist_path(), config::bin_path()] {
        match fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("{}: {e}", path.display())),
            _ => {}
        }
    }
    println!("Uninstalled. Config and state remain in {}", config::dir().display());
    Ok(())
}
