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
        #[arg(long)]
        json: bool,
    },
    /// Preview which journals the selected config references.
    Cleanup {
        /// Inspect only. Journals outside this config may still be in use.
        #[arg(long)]
        dry_run: bool,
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

impl Command {
    pub fn json(&self) -> bool {
        match self {
            Self::List { json } | Self::Cleanup { json, .. } => *json,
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
        let inventory = inventory(fileroach::state_directory()?, config, paths)?;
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
        let modified_unix_seconds = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs());
        journals.insert(
            id.to_owned(),
            Journal {
                path: entry.path(),
                bytes: metadata.len(),
                allocated_bytes: metadata.blocks().saturating_mul(512),
                modified_unix_seconds,
                referenced_by: Vec::new(),
            },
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
