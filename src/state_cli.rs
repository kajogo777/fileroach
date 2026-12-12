use crate::{native::Config, settings::find_config};
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(Subcommand)]
pub enum Command {
    /// List replica markers and recovery journals.
    List {
        /// Inspect the recovery work for one replica ID.
        #[arg(long)]
        replica: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Preview which journals the selected config references.
    Cleanup {
        /// Inspect only. Journals outside this config may still be in use.
        #[arg(long)]
        dry_run: bool,
        /// Show what removing this exact replica journal would discard.
        #[arg(long)]
        replica: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct Inventory {
    state_dir: PathBuf,
    config: Option<PathBuf>,
    roots: BTreeMap<String, Root>,
    journals: BTreeMap<String, Journal>,
}

#[derive(Serialize)]
struct Root {
    local: PathBuf,
    state: RootState,
    replica: Option<String>,
    journal: Option<PathBuf>,
    bytes: Option<u64>,
    allocated_bytes: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RootState {
    Missing,
    Uninitialized,
    JournalMissing,
    Ready,
}

#[derive(Serialize)]
struct Journal {
    path: PathBuf,
    bytes: u64,
    allocated_bytes: u64,
    modified_unix_seconds: Option<u64>,
    referenced_by: Vec<String>,
}

impl Journal {
    fn from_metadata(path: PathBuf, metadata: fs::Metadata) -> Self {
        Self {
            path,
            bytes: metadata.len(),
            allocated_bytes: metadata.blocks().saturating_mul(512),
            modified_unix_seconds: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_secs()),
            referenced_by: Vec::new(),
        }
    }
}

#[derive(Serialize)]
struct Assessment<'a> {
    replica: &'a str,
    journal: &'a Journal,
    recovery: Option<fileroach::RecoveryWork>,
    discards_unconfirmed_work: Option<bool>,
    discards_watch_deliveries: Option<bool>,
}

impl<'a> Assessment<'a> {
    fn new(replica: &'a str, journal: &'a Journal) -> Result<Self> {
        let recovery = fileroach::inspect_replica_work(replica)?;
        Ok(Self {
            replica,
            journal,
            discards_unconfirmed_work: recovery.as_ref().map(fileroach::RecoveryWork::unconfirmed),
            discards_watch_deliveries: recovery
                .as_ref()
                .map(fileroach::RecoveryWork::watch_pending),
            recovery,
        })
    }

    fn print(&self) {
        println!("Replica {}  {}", self.replica, self.journal.path.display());
        if !self.journal.referenced_by.is_empty() {
            println!("  Referenced by {}", self.journal.referenced_by.join(", "));
        }
        if let Some(work) = &self.recovery {
            println!(
                "  {} prepared paths · {} paths awaiting checkpoint",
                work.prepared_paths, work.checkpoint_paths
            );
            println!(
                "  {} queued watch changes · {} unacknowledged batches",
                work.queued_watch_changes, work.unacknowledged_batches
            );
        } else {
            println!(
                "  Recovery contents unavailable. The journal may be active or require recovery."
            );
        }
    }
}

impl Command {
    pub fn json(&self) -> bool {
        match self {
            Self::List { json, .. } | Self::Cleanup { json, .. } => *json,
        }
    }

    pub fn run(self, explicit: Option<&Path>) -> Result<()> {
        let cleanup = matches!(self, Self::Cleanup { .. });
        ensure!(
            !matches!(self, Self::Cleanup { dry_run: false, .. }),
            "use --dry-run to preview journals; automatic removal is unavailable"
        );
        let config = find_config(explicit)?;
        let paths = config
            .as_deref()
            .map(|path| Config::state_roots(path, explicit.is_some()))
            .transpose()?
            .unwrap_or_default();
        let state_dir = fileroach::state_directory()?;
        let replica = match &self {
            Self::List { replica, .. } | Self::Cleanup { replica, .. } => replica,
        };
        if let Some(replica) = replica {
            ensure!(
                replica.len() == 32 && replica.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "invalid replica ID"
            );
            let path = state_dir.join(format!("replica-{replica}.redb"));
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("find journal for replica {replica:?}"))?;
            ensure!(metadata.is_file(), "journal must be a regular file");
            let mut journal = Journal::from_metadata(path, metadata);
            for (name, root) in paths {
                if fileroach::workspace_replica_id(&root)
                    .ok()
                    .flatten()
                    .as_ref()
                    == Some(replica)
                {
                    journal.referenced_by.push(name);
                }
            }
            let assessment = Assessment::new(replica, &journal)?;
            if self.json() {
                let mut output = serde_json::to_value(assessment)?;
                output["type"] = if cleanup { "state_cleanup" } else { "state" }.into();
                if cleanup {
                    output["dry_run"] = true.into();
                }
                println!("{output}");
            } else {
                assessment.print();
            }
            return Ok(());
        }
        let inventory = inventory(state_dir, config, paths)?;
        if self.json() {
            let mut output = serde_json::to_value(&inventory)?;
            output["type"] = if cleanup { "state_cleanup" } else { "state" }.into();
            if cleanup {
                output["dry_run"] = true.into();
            }
            println!("{output}");
            return Ok(());
        }
        println!("State directory {}", inventory.state_dir.display());
        if let Some(config) = &inventory.config {
            println!("Config {}", config.display());
        } else {
            println!("Select a config with --config to associate journals with workspace roots.");
        }
        if !cleanup {
            for (name, root) in inventory.roots {
                println!("{name}  {}", root.local.display());
                match root.state {
                    RootState::Missing => println!("  Workspace directory missing"),
                    RootState::Uninitialized => println!("  No replica marker for this directory"),
                    RootState::JournalMissing => println!("  Recovery journal missing"),
                    RootState::Ready => {}
                }
                if let Some(replica) = root.replica {
                    println!("  Replica {replica}");
                }
                if let Some(path) = root.journal {
                    println!("  Journal {}", path.display());
                }
                if let (Some(bytes), Some(allocated)) = (root.bytes, root.allocated_bytes) {
                    println!("  Journal size {bytes} bytes ({allocated} allocated)");
                }
            }
        }
        for journal in inventory.journals.values() {
            let status = match (cleanup, journal.referenced_by.is_empty()) {
                (true, true) => "Review",
                (true, false) => "Keep",
                (false, true) => "Unmapped journal",
                (false, false) => continue,
            };
            println!(
                "{status}  {}  {} bytes ({} allocated)",
                journal.path.display(),
                journal.bytes,
                journal.allocated_bytes
            );
        }
        if cleanup {
            println!("Dry run. Unreferenced journals may belong to other configs.");
        }
        Ok(())
    }
}

fn inventory(
    state_dir: PathBuf,
    config: Option<PathBuf>,
    paths: BTreeMap<String, PathBuf>,
) -> Result<Inventory> {
    let mut journals = scan_journals(&state_dir)?;
    let mut roots = BTreeMap::new();
    for (name, local) in paths {
        let (state, replica, journal, bytes, allocated_bytes) =
            match fileroach::workspace_replica_id(&local) {
                Err(error) if error.is::<io::Error>() && !local.try_exists()? => {
                    (RootState::Missing, None, None, None, None)
                }
                Err(error) => return Err(error).with_context(|| format!("inspect root {name:?}")),
                Ok(None) => (RootState::Uninitialized, None, None, None, None),
                Ok(Some(replica)) => {
                    let path = state_dir.join(format!("replica-{replica}.redb"));
                    let (state, bytes, allocated_bytes) = match journals.get_mut(&replica) {
                        Some(journal) => {
                            journal.referenced_by.push(name.clone());
                            (
                                RootState::Ready,
                                Some(journal.bytes),
                                Some(journal.allocated_bytes),
                            )
                        }
                        None => (RootState::JournalMissing, None, None),
                    };
                    (state, Some(replica), Some(path), bytes, allocated_bytes)
                }
            };
        roots.insert(
            name,
            Root {
                local,
                state,
                replica,
                journal,
                bytes,
                allocated_bytes,
            },
        );
    }
    Ok(Inventory {
        state_dir,
        config,
        roots,
        journals,
    })
}

fn scan_journals(directory: &Path) -> Result<BTreeMap<String, Journal>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("list {}", directory.display())),
    };
    let mut journals = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|name| name.strip_prefix("replica-"))
            .and_then(|name| name.strip_suffix(".redb"))
            .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        journals.insert(
            id.to_owned(),
            Journal::from_metadata(entry.path(), metadata),
        );
    }
    Ok(journals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn inventories_configured_and_unmapped_state_without_writing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let marker = root.join(".fileroach");
        let state = temp.path().join("state");
        let fresh = temp.path().join("fresh");
        let missing = temp.path().join("missing");
        fs::create_dir_all(&marker)?;
        fs::create_dir(&state)?;
        fs::create_dir(&fresh)?;
        let active = "11".repeat(16);
        let unmapped = "22".repeat(16);
        let linked = "33".repeat(16);
        let physical = fs::metadata(&root)?;
        fs::write(
            marker.join("replica"),
            format!("{active}\n{}:{}", physical.dev(), physical.ino()),
        )?;
        let active_journal = state.join(format!("replica-{active}.redb"));
        let unmapped_journal = state.join(format!("replica-{unmapped}.redb"));
        fs::write(&active_journal, b"test journal")?;
        fs::write(&unmapped_journal, b"unmapped journal")?;
        symlink(
            &active_journal,
            state.join(format!("replica-{linked}.redb")),
        )?;
        let info = inventory(
            state,
            None,
            BTreeMap::from([
                ("active".into(), root),
                ("fresh".into(), fresh.clone()),
                ("missing".into(), missing.clone()),
            ]),
        )?;
        assert!(matches!(info.roots["active"].state, RootState::Ready));
        assert_eq!(
            info.roots["active"].replica.as_deref(),
            Some(active.as_str())
        );
        assert_eq!(info.roots["active"].bytes, Some(12));
        assert!(matches!(
            info.roots["fresh"].state,
            RootState::Uninitialized
        ));
        assert!(matches!(info.roots["missing"].state, RootState::Missing));
        assert_eq!(info.journals.len(), 2);
        assert_eq!(info.journals[&active].referenced_by, ["active"]);
        assert!(info.journals[&unmapped].referenced_by.is_empty());
        assert_eq!(fs::read(active_journal)?, b"test journal");
        assert_eq!(fs::read(unmapped_journal)?, b"unmapped journal");
        assert!(!missing.exists() && !fresh.join(".fileroach").exists());
        Ok(())
    }
}
