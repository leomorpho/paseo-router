//! What must survive a restart, written atomically.
use crate::client::Target;
use crate::model::{Category, Tier};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    Waiting,
    /// Handed to Paseo; not yet seen running. Safe to repeat, because Paseo delivers a message ID once.
    Sent,
    /// Needs the user. Released by `paseo-router retry <id>` or by the user's next message.
    Attention,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recovery {
    pub agent: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub mode: Option<String>,
    pub effort: Option<String>,
    pub tier: Option<Tier>,
    pub category: Category,
    /// Identifies the failed turn. Any change means someone else moved the conversation on.
    pub epoch: String,
    pub seq: u64,
    pub since: i64,
    pub due: i64,
    pub tries: u32,
    pub phase: Phase,
    pub note: String,
    pub target: Option<Target>,
    /// The user accepted an unclear tool outcome with `retry`.
    #[serde(default)]
    pub reconciled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resumed {
    pub at: i64,
    pub agent: String,
    pub title: String,
    pub from: String,
    pub to: String,
    pub category: Category,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    /// Failures from before the first run are never acted on.
    pub installed_at: i64,
    pub recoveries: BTreeMap<String, Recovery>,
    /// Last settled failure per conversation, as `epoch:seq`.
    pub handled: BTreeMap<String, String>,
    /// Settings each conversation used per provider, restored when it returns there.
    pub origins: BTreeMap<String, BTreeMap<String, Target>>,
    /// Paseo provider ID -> treat as exhausted until.
    pub blocks: BTreeMap<String, i64>,
    pub history: Vec<Resumed>,
    pub round_robin: usize,
}

impl State {
    pub fn load(path: &Path) -> Result<State, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.sync_all()?;
        std::fs::rename(tmp, path)
    }
}
