mod storage;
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
use storage::{CachedBinary, Usage, WorkspaceUsage};

#[derive(Subcommand)]
pub enum Command {
    /// List replica markers and recovery journals.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Preview unused journals and outdated peer binaries across this account.
    Prune {
        /// Select only this retired replica, including a legacy journal without marker tracking.
        #[arg(long, value_name = "REPLICA_ID")]
        journal: Option<String>,
        /// Remove the eligible files. Without this flag nothing is deleted.
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
struct Inventory {
    state_dir: PathBuf,
    cache_dir: PathBuf,
    config: Option<PathBuf>,
    roots: BTreeMap<String, Root>,
    journals: BTreeMap<String, Journal>,
    journal_usage: Usage,
    cache_usage: Usage,
    cached_binaries: Vec<CachedBinary>,
}

#[derive(Serialize)]
struct Root {
    local: PathBuf,
    state: RootState,
    workspace: WorkspaceUsage,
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
    info: fileroach::JournalInfo,
    #[serde(skip)]
    fingerprint: storage::Fingerprint,
}

impl Command {
    pub fn json(&self) -> bool {
        match self {
            Self::List { json } | Self::Prune { json, .. } => *json,
        }
    }

    pub fn run(self, explicit: Option<&Path>) -> Result<()> {
        let state = fileroach::state_directory()?;
        if let Self::Prune {
            journal,
            apply,
            json,
        } = self
        {
            if let Some(id) = journal {
                ensure!(
                    valid_id(&id),
                    "use the full 32-digit hexadecimal replica ID from fileroach state list"
                );
                let config = find_config(explicit)?;
                // Keep cooperating config writers out until removal and directory sync finish.
                let _lock = config
                    .as_deref()
                    .map(crate::config_edit::lock_directory)
                    .transpose()?;
                if let Some(config) = &config {
                    for (name, local) in Config::state_roots(config, explicit.is_some())? {
                        if local.try_exists()? {
                            ensure!(
                                !fileroach::workspace_claims_replica(&local, &id)?,
                                "journal {id} still belongs to root {name:?} at {}",
                                local.display()
                            );
                        }
                    }
                }
                return storage::prune_selected(&state, &id, apply, json, explicit);
            }
            return storage::prune(
                &state,
                &crate::peer_release::cache_directory()?,
                apply,
                json,
            );
        }
        let cache = crate::peer_release::cache_directory()?;
        let config = find_config(explicit)?;
        let paths = config
            .as_deref()
            .map(|path| Config::state_roots(path, explicit.is_some()))
            .transpose()?
            .unwrap_or_default();
        let inventory = inventory(state, cache, config, paths)?;
        if self.json() {
            let mut output = serde_json::to_value(&inventory)?;
            output["type"] = "state".into();
            println!("{output}");
            return Ok(());
        }
        println!("State directory {}", inventory.state_dir.display());
        println!("Cache directory {}", inventory.cache_dir.display());
        if let Some(config) = &inventory.config {
            println!("Config {}", config.display());
        } else {
            println!("Select a config with --config to associate journals with workspace roots.");
        }
        println!(
            "{} journals ({} allocated bytes), {} cached binaries ({} allocated bytes)",
            inventory.journal_usage.count,
            inventory.journal_usage.allocated_bytes,
            inventory.cache_usage.count,
            inventory.cache_usage.allocated_bytes
        );
        for file in &inventory.cached_binaries {
            println!(
                "  {}  {}  {} allocated bytes",
                file.version, file.platform, file.allocated_bytes
            );
        }
        for (name, root) in inventory.roots {
            println!("{name}  {}", root.local.display());
            println!(
                "  Workspace allocated bytes: {} receipts, {} staged or displaced, {} metadata, {} history",
                root.workspace.receipts.allocated_bytes,
                root.workspace.staging.allocated_bytes,
                root.workspace.metadata.allocated_bytes,
                root.workspace.history.allocated_bytes
            );
            match root.state {
                RootState::Missing => println!("  Workspace directory missing"),
                RootState::Uninitialized => println!("  No replica marker for this directory"),
                RootState::JournalMissing => println!("  Recovery journal missing"),
                RootState::Ready => {}
            }
            if let Some(replica) = &root.replica {
                println!("  Replica {replica}");
            }
            if let Some(path) = root.journal {
                println!("  Journal {}", path.display());
            }
            if let (Some(bytes), Some(allocated)) = (root.bytes, root.allocated_bytes) {
                println!("  Journal size {bytes} bytes ({allocated} allocated)");
                if let Some(replica) = &root.replica {
                    println!("  {}", inventory.journals[replica].info);
                }
            }
        }
        for (id, journal) in inventory
            .journals
            .iter()
            .filter(|(_, j)| j.referenced_by.is_empty())
        {
            println!(
                "Unmapped journal  {}  {} bytes ({} allocated)",
                journal.path.display(),
                journal.bytes,
                journal.allocated_bytes
            );
            println!("  Replica {id}");
            println!("  {}", journal.info);
        }
        Ok(())
    }
}

fn inventory(
    state_dir: PathBuf,
    cache_dir: PathBuf,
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
                workspace: if matches!(state, RootState::Missing) {
                    WorkspaceUsage::default()
                } else {
                    storage::workspace(&local)?
                },
                local,
                state,
                replica,
                journal,
                bytes,
                allocated_bytes,
            },
        );
    }
    let mut journal_usage = Usage::default();
    for journal in journals.values() {
        journal_usage.add(journal.bytes, journal.allocated_bytes);
    }
    let cached_binaries = storage::cache(&state_dir, &cache_dir, false)?;
    let mut cache_usage = Usage::default();
    for binary in &cached_binaries {
        cache_usage.add(binary.bytes, binary.allocated_bytes);
    }
    Ok(Inventory {
        journal_usage,
        cache_usage,
        cached_binaries,
        state_dir,
        cache_dir,
        config,
        roots,
        journals,
    })
}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_journal(path: PathBuf) -> Result<Option<Journal>> {
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let modified_unix_seconds = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs());
    Ok(Some(Journal {
        fingerprint: storage::fingerprint(&metadata),
        info: fileroach::journal_info(&path),
        path,
        bytes: metadata.len(),
        allocated_bytes: metadata.blocks().saturating_mul(512),
        modified_unix_seconds,
        referenced_by: Vec::new(),
    }))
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
            .filter(|id| valid_id(id))
        else {
            continue;
        };
        if let Some(journal) = read_journal(entry.path())? {
            journals.insert(id.to_owned(), journal);
        }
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
            state.clone(),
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
