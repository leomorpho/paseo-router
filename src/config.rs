use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const DEFAULT: &str = include_str!("../config.default.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    StickyPriority,
    Priority,
    RemainingQuota,
    RoundRobin,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub paseo_address: String,
    pub routing: Routing,
    pub billing: Billing,
    pub recovery: Recovery,
    pub profiles: Profiles,
    pub providers: BTreeMap<String, Provider>,
    pub log_level: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    pub strategy: Strategy,
    pub provider_priority: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Billing {
    pub allow_overage: bool,
    pub allow_unknown_quota: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recovery {
    pub automatic_failover: bool,
    pub resume_after_reset: bool,
    pub retry_transient: bool,
    pub max_failovers_per_hour: usize,
    pub max_recoveries_per_conversation_per_hour: usize,
    pub max_concurrent: usize,
    pub max_failure_age_hours: i64,
    pub exhausted_at_percent: f64,
    pub exclude_paths: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles {
    pub manage: bool,
}

/// `id` is Paseo's provider ID, `usage_source` the usage report that measures its subscription.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub enabled: bool,
    pub id: String,
    pub usage_source: String,
    #[serde(default)]
    pub models: BTreeMap<String, String>,
    #[serde(default)]
    pub families: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub reasoning: BTreeMap<String, String>,
    /// Source permission mode -> this provider's mode. A missing entry blocks the switch.
    #[serde(default)]
    pub mode_from: BTreeMap<String, String>,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        for name in &config.routing.provider_priority {
            if !config.providers.contains_key(name) {
                return Err(format!("provider_priority names unknown provider `{name}`"));
            }
        }
        Ok(config)
    }

    pub fn load() -> Result<Self, String> {
        let path = dir().join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::parse(DEFAULT),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Enabled providers in priority order.
    pub fn ordered(&self) -> Vec<&Provider> {
        self.routing
            .provider_priority
            .iter()
            .filter_map(|n| self.providers.get(n))
            .filter(|p| p.enabled)
            .collect()
    }

    pub fn by_id(&self, id: &str) -> Option<&Provider> {
        self.providers.values().find(|p| p.enabled && p.id == id)
    }
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").expect("HOME is not set"))
}

pub fn dir() -> PathBuf {
    match std::env::var_os("PASEO_ROUTER_HOME") {
        Some(p) => PathBuf::from(p),
        None => home().join("Library/Application Support/paseo-router"),
    }
}

pub fn log_path() -> PathBuf {
    match std::env::var_os("PASEO_ROUTER_HOME") {
        Some(p) => PathBuf::from(p).join("router.log"),
        None => home().join("Library/Logs/paseo-router/router.log"),
    }
}

pub fn plist_path() -> PathBuf {
    home().join("Library/LaunchAgents/com.leoaudibert.paseo-router.plist")
}

pub fn bin_path() -> PathBuf {
    home().join(".local/bin/paseo-router")
}
