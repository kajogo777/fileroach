#[cfg(feature = "cli")]
mod ipc;
use crate::{Action, ConflictInfo};
#[cfg(feature = "cli")]
use anyhow::{Context, Result, ensure};
#[cfg(feature = "cli")]
pub use ipc::*;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConflictKey {
    pub root: String,
    pub path: String,
}

#[cfg(feature = "cli")]
impl ConflictKey {
    pub fn parse(selector: &str) -> Result<Self> {
        let (root, path) = selector
            .split_once(':')
            .context("use a conflict selector like project:src/main.rs")?;
        ensure!(
            !root.is_empty() && !path.is_empty(),
            "provide both the root and the file path"
        );
        Ok(Self {
            root: root.into(),
            path: path.into(),
        })
    }

    pub fn selector(&self) -> String {
        format!("{}:{}", self.root, self.path)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Local,
    Remote,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Choice {
    Keep { side: Side },
    Merge { hex: String },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ConflictItem {
    #[serde(flatten)]
    pub key: ConflictKey,
    #[serde(flatten)]
    pub info: ConflictInfo,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Request {
    History {
        root: String,
        query: fileroach_core::HistoryQuery,
    },
    Policy(crate::policy::Query),
    Watch(crate::watch::Query),
    Ack {
        token: String,
    },
    Status {
        root: Option<String>,
    },
    Diff {
        root: Option<String>,
    },
    Conflicts {
        only: Option<ConflictKey>,
        after: Option<ConflictKey>,
    },
    ShowConflict {
        key: ConflictKey,
        side: Side,
        revision: Option<String>,
    },
    Flush {
        root: Option<String>,
    },
    ResolveChecked {
        key: ConflictKey,
        revision: String,
        choice: Choice,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RootStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<serde_json::Value>,
    pub local: PathBuf,
    pub remote_endpoint: String,
    pub state: RootState,
    pub conflicts: usize,
    pub pending: bool,
    pub detail: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub entries_processed: usize,
    #[serde(default)]
    pub staged_bytes: u64,
    #[serde(default)]
    pub active_stage_remaining_bytes: Option<u64>,
    #[serde(default)]
    pub journal: Option<fileroach_core::RecoveryWork>,
    #[serde(default)]
    pub pending_at_disconnect: bool,
    #[serde(default)]
    pub durability: Durability,
    #[serde(default)]
    pub pending_bytes: Option<u64>,
    #[serde(default)]
    pub last_progress_unix_ms: Option<u64>,
    #[serde(default)]
    pub blocker: Option<fileroach_core::Blocker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<fileroach_core::SkippedEntries>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<RootChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_unix_ms: Option<u64>,
}

#[cfg(feature = "cli")]
impl RootStatus {
    pub(crate) fn update_durability(&mut self) {
        if let Some(time) = self
            .journal
            .as_ref()
            .and_then(|work| work.last_checkpoint_unix_ms)
        {
            self.last_checkpoint_unix_ms = Some(
                self.last_checkpoint_unix_ms
                    .map_or(time, |observed| observed.max(time)),
            );
        }
        self.durability = if self.pending
            || self.pending_at_disconnect
            || self.conflicts > 0
            || self
                .journal
                .as_ref()
                .is_some_and(fileroach_core::RecoveryWork::unconfirmed)
        {
            Durability::Unconfirmed
        } else if self.state == RootState::Connected && self.phase == "synced" {
            Durability::Confirmed
        } else {
            Durability::Unknown
        };
        self.pending_bytes = (self.durability == Durability::Confirmed).then_some(0);
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    Confirmed,
    Unconfirmed,
    #[default]
    Unknown,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RootChange {
    pub path: String,
    pub action: Action,
    pub delete: bool,
    pub unix_ms: u64,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootState {
    Inactive,
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Reply {
    History {
        report: serde_json::Value,
    },
    Policy(crate::policy::Report),
    WatchReady {
        cursor: String,
    },
    WatchBatch {
        batch: fileroach_core::WatchBatch,
    },
    Acknowledged,
    Status {
        active: bool,
        connected: bool,
        conflicts: usize,
        pending: bool,
        roots: BTreeMap<String, RootStatus>,
    },
    Diff {
        conflicts: Vec<(String, String)>,
        truncated: bool,
        unavailable: Vec<String>,
    },
    Conflicts {
        items: Vec<ConflictItem>,
        next: Option<ConflictKey>,
        unavailable: Vec<String>,
    },
    ConflictPreview {
        key: ConflictKey,
        side: Side,
        revision: String,
        hex: String,
    },
    StaleConflict {
        message: String,
    },
    Flushed {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        skipped: BTreeMap<String, fileroach_core::SkippedEntries>,
    },
    FlushInterrupted {
        message: String,
        admitted: bool,
    },
    Resolved,
    Error {
        message: String,
        conflicts: bool,
    },
}
