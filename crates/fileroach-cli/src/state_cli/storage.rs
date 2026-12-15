use anyhow::{Context, Result, ensure};
use cap_fs_ext::DirExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, MetadataExt as _},
};
use fileroach::JournalInfo;
use serde::Serialize;
use std::{
    fs, io,
    os::unix::fs::{MetadataExt as _, OpenOptionsExt},
    path::{Path, PathBuf},
};

#[derive(Default, Serialize)]
pub(super) struct Usage {
    pub count: u64,
    pub bytes: u64,
    pub allocated_bytes: u64,
}

impl Usage {
    pub fn add(&mut self, bytes: u64, allocated: u64) {
        self.count += 1;
        self.bytes += bytes;
        self.allocated_bytes += allocated;
    }
}

#[derive(Default, Serialize)]
pub(super) struct WorkspaceUsage {
    pub history: Usage,
    pub receipts: Usage,
    pub staging: Usage,
    pub metadata: Usage,
}

pub(super) fn workspace(root: &Path) -> Result<WorkspaceUsage> {
    let mut usage = WorkspaceUsage::default();
    let base = Dir::open_ambient_dir(root, ambient_authority())?;
    let dir = match base.open_dir_nofollow(".fileroach") {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(usage),
        Err(e) => return Err(e.into()),
    };
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let meta = match dir.symlink_metadata(&name) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let name = name.to_string_lossy();
        if name == "history" && meta.is_dir() {
            let archive = dir.open_dir_nofollow("history")?;
            for file in archive.entries()? {
                match archive.symlink_metadata(file?.file_name()) {
                    Ok(m) => usage.history.add(m.len(), m.blocks() * 512),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            continue;
        }
        let bucket = if name.ends_with(".ready") {
            &mut usage.history
        } else if name.starts_with("receipt-") {
            &mut usage.receipts
        } else if name.starts_with("stage-") || name.ends_with(".payload") {
            &mut usage.staging
        } else {
            &mut usage.metadata
        };
        bucket.add(meta.len(), meta.blocks() * 512);
    }
    Ok(usage)
}

#[derive(Serialize)]
pub(super) struct CachedBinary {
    path: PathBuf,
    pub version: String,
    pub platform: String,
    pub bytes: u64,
    pub allocated_bytes: u64,
    pub stale: bool,
}

fn children(dir: &Dir) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for child in dir.entries()? {
        let child = child?;
        if child.file_type()?.is_dir()
            && let Ok(name) = child.file_name().into_string()
        {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

// Include the former state-directory cache in accounting and cleanup only.
// Never use another directory as a fallback source of executable code.
pub(super) fn cache(state: &Path, cache_dir: &Path, prune: bool) -> Result<Vec<CachedBinary>> {
    let mut files = scan_cache(cache_dir, prune)?;
    if state != cache_dir && state.canonicalize().ok() != cache_dir.canonicalize().ok() {
        files.extend(scan_cache(state, prune)?);
    }
    Ok(files)
}

// Traverse only the fixed cache layout. Never recursively delete directories
// or follow symlinks, including at intermediate components.
fn scan_cache(state: &Path, prune: bool) -> Result<Vec<CachedBinary>> {
    let mut items = Vec::new();
    let cache = match Dir::open_ambient_dir(state, ambient_authority())
        .and_then(|dir| dir.open_dir_nofollow("verified-peer-binaries"))
    {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(items),
        Err(e) => return Err(e.into()),
    };
    let current = semver::Version::parse(env!("CARGO_PKG_VERSION"))?;
    for signing_key in children(&cache)? {
        if signing_key.len() != 64 || !signing_key.bytes().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let key = cache.open_dir_nofollow(&signing_key)?;
        for tag in children(&key)? {
            let Some(version) = tag
                .strip_prefix('v')
                .and_then(|v| semver::Version::parse(v).ok())
            else {
                continue;
            };
            let release = key.open_dir_nofollow(&tag)?;
            for platform in children(&release)? {
                if !matches!(
                    platform.as_str(),
                    "macos-aarch64" | "macos-x86_64" | "linux-aarch64" | "linux-x86_64"
                ) {
                    continue;
                }
                let dir = release.open_dir_nofollow(&platform)?;
                let meta = match dir.symlink_metadata("fileroach") {
                    Ok(m) if m.is_file() => m,
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                let stale = version < current && meta.nlink() == 1;
                if prune && stale {
                    dir.remove_file("fileroach")?;
                    dir.open(".")?.sync_all()?;
                }
                items.push(CachedBinary {
                    path: state
                        .join("verified-peer-binaries")
                        .join(&signing_key)
                        .join(&tag)
                        .join(&platform)
                        .join("fileroach"),
                    version: tag.clone(),
                    platform,
                    bytes: meta.len(),
                    allocated_bytes: meta.blocks() * 512,
                    stale,
                });
            }
        }
    }
    Ok(items)
}

pub(super) type Fingerprint = (u64, u64, i64, i64, u64);
pub(super) fn fingerprint(m: &fs::Metadata) -> Fingerprint {
    (m.dev(), m.ino(), m.ctime(), m.ctime_nsec(), m.len())
}

fn prune_journal(journal: &super::Journal, apply: bool, selected: bool) -> Result<Option<Usage>> {
    let JournalInfo::Available {
        current_format,
        marker,
        pending: 0,
        outbox: 0,
        queued_watch_changes: 0,
        unacknowledged_batches: 0,
        ..
    } = journal.info
    else {
        ensure!(
            !selected,
            "cannot prune a busy, unreadable or unsettled journal ({})",
            journal.info
        );
        return Ok(None);
    };
    if !selected && (!current_format || marker.is_none()) {
        return Ok(None);
    }
    let link = journal.path.with_extension("marker");
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&journal.path)
    else {
        return Ok(None);
    };
    // redb uses the same exclusive lock. Recheck the file inspected by the
    // read transaction after taking it, then verify the marker under lock.
    if file.try_lock().is_err() {
        return Ok(None);
    }
    let opened = file.metadata()?;
    let Ok(current) = fs::symlink_metadata(&journal.path) else {
        return Ok(None);
    };
    if !opened.is_file()
        || opened.nlink() != 1
        || fingerprint(&opened) != journal.fingerprint
        || fingerprint(&current) != journal.fingerprint
    {
        return Ok(None);
    }
    // Explicit selection can replace missing proof only for a journal that
    // never recorded a marker. A live, changed or unexpected link still vetoes removal.
    let mut usage = Usage::default();
    usage.add(journal.bytes, journal.allocated_bytes);
    match (marker, fs::symlink_metadata(&link)) {
        (Some(expected), Ok(m))
            if m.is_file()
                && m.nlink() == 1
                && m.dev().to_be_bytes() == expected[..8]
                && m.ino().to_be_bytes() == expected[8..] =>
        {
            usage.bytes += m.len();
            usage.allocated_bytes += m.blocks() * 512;
        }
        (None, Err(e)) if selected && e.kind() == io::ErrorKind::NotFound => {}
        _ => {
            ensure!(
                !selected,
                "workspace marker is still linked or cannot be verified"
            );
            return Ok(None);
        }
    }
    if apply {
        fs::remove_file(&journal.path)?;
        if marker.is_some() {
            fs::remove_file(link)?;
        }
    }
    Ok(Some(usage))
}

pub(super) fn prune_selected(
    state: &Path,
    id: &str,
    apply: bool,
    json: bool,
    explicit: Option<&Path>,
) -> Result<()> {
    let journal = super::read_journal(state.join(format!("replica-{id}.redb")))?
        .with_context(|| format!("journal {id} not found. Check fileroach state list"))?;
    let removed = prune_journal(&journal, apply, true)?
        .context("journal is locked or changed during inspection. Retry after stopping sync")?;
    if apply {
        fs::File::open(state)?.sync_all()?;
    }
    let verified = matches!(
        journal.info,
        JournalInfo::Available {
            marker: Some(_),
            ..
        }
    );
    if json {
        println!(
            "{}",
            serde_json::json!({
                "type":"state_prune", "dry_run":!apply, "state_dir":state, "journal":id,
                "path":journal.path, "info":journal.info, "workspace_removal_verified":verified,
                "allocated_bytes":removed.allocated_bytes, "journals":removed,
                "cached_binaries":Usage::default(), "kept_journals":0
            })
        );
    } else {
        println!(
            "{} {} from journal {id}",
            if apply { "Removed" } else { "Can reclaim" },
            size(removed.allocated_bytes)
        );
        println!("  {}", journal.path.display());
        println!("  {}", journal.info);
        if !apply {
            if !verified {
                println!(
                    "Workspace removal cannot be verified. Only proceed if this pairing is permanently retired."
                );
            }
            if matches!(
                journal.info,
                JournalInfo::Available {
                    current_format: false,
                    ..
                }
            ) {
                println!("Stop all legacy sync processes and keep them stopped during removal.");
            }
            let config = match explicit {
                Some(path) => format!(
                    " --config {}",
                    fileroach::cli_support::quote(
                        path.to_str()
                            .context("config path must be UTF-8 to print the apply command")?
                    )
                ),
                None => String::new(),
            };
            println!(
                "Run fileroach state prune{config} --journal {id} --apply to remove only this journal."
            );
        }
    }
    Ok(())
}

fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if n < 1024. || unit == "TiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.;
    }
    unreachable!()
}

pub(super) fn prune(state: &Path, cache_dir: &Path, apply: bool, json: bool) -> Result<()> {
    let journals = super::scan_journals(state)?;
    let mut removed = Usage::default();
    for j in journals.values() {
        if let Some(usage) = prune_journal(j, apply, false)? {
            removed.add(usage.bytes, usage.allocated_bytes);
        }
    }
    if apply && removed.count > 0 {
        fs::File::open(state)?.sync_all()?;
    }
    let mut binaries = Usage::default();
    for binary in cache(state, cache_dir, apply)?
        .into_iter()
        .filter(|b| b.stale)
    {
        binaries.add(binary.bytes, binary.allocated_bytes);
    }
    let kept = journals.len() as u64 - removed.count;
    let allocated = removed.allocated_bytes + binaries.allocated_bytes;
    if json {
        println!(
            "{}",
            serde_json::json!({"type":"state_prune","dry_run":!apply,"state_dir":state,"allocated_bytes":allocated,"journals":removed,"cached_binaries":binaries,"kept_journals":kept})
        );
    } else {
        println!(
            "{} {} across this account",
            if apply { "Removed" } else { "Can reclaim" },
            size(allocated)
        );
        println!(
            "  Unused journals      {}  ({})",
            removed.count,
            size(removed.allocated_bytes)
        );
        println!(
            "  Old peer binaries    {}  ({})",
            binaries.count,
            size(binaries.allocated_bytes)
        );
        if kept > 0 {
            println!("Kept {kept} journals with active, pending or unverified state.");
        }
        if !apply && removed.count + binaries.count > 0 {
            println!("Run fileroach state prune --apply to remove these files.");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_prune_settled_journals_with_verified_marker_loss() -> Result<()> {
        let _guard = crate::TEST_PROCESS_SPAWN.write().unwrap();
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let path = state.join(format!("replica-{}.redb", "aa".repeat(16)));
        let link = path.with_extension("marker");
        fs::write(&link, b"marker")?;
        let metadata = fs::metadata(&link)?;
        let marker = [metadata.dev().to_be_bytes(), metadata.ino().to_be_bytes()].concat();
        let db = redb::Database::create(&path)?;
        let txn = db.begin_write()?;
        let table = |name| redb::TableDefinition::<&str, &[u8]>::new(name);
        {
            let mut meta = txn.open_table(table("meta"))?;
            meta.insert(
                "binding",
                br#"{"peer":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","ignore":[]}"#.as_slice(),
            )?;
            meta.insert("format", b"2".as_slice())?;
            meta.insert("replica", "aa".repeat(16).as_bytes())?;
            meta.insert("marker", marker.as_slice())?;
        }
        txn.open_table(table("baseline"))?;
        txn.open_table(table("pending"))?;
        txn.commit()?;
        drop(db);
        for name in ["pending", "checkpoint_outbox", "watch_next", "watch_offer"] {
            let db = redb::Database::open(&path)?;
            let txn = db.begin_write()?;
            txn.open_table(table(name))?.insert("x", &[0u8][..])?;
            txn.commit()?;
            drop(db);
            assert!(prune_selected(state, &"aa".repeat(16), true, false, None).is_err());
            prune(state, state, true, false)?;
            assert!(path.exists());
            let db = redb::Database::open(&path)?;
            let txn = db.begin_write()?;
            txn.open_table(table(name))?.remove("x")?;
            txn.commit()?;
        }
        let scanned = super::super::scan_journals(state)?;
        let journal = scanned.values().next().unwrap();
        assert!(prune_journal(journal, false, false)?.is_some());
        let locked = redb::Database::open(&path)?;
        assert!(prune_journal(journal, true, false)?.is_none());
        drop(locked);
        let original = state.join("original");
        fs::rename(&link, &original)?;
        fs::write(&link, b"other marker")?;
        prune(state, state, true, false)?;
        assert!(path.exists());
        fs::remove_file(&link)?;
        symlink(&original, &link)?;
        assert!(prune_selected(state, &"aa".repeat(16), true, false, None).is_err());
        prune(state, state, true, false)?;
        assert!(path.exists());
        fs::remove_file(&link)?;
        fs::rename(&original, &link)?;
        let saved = state.join("saved.redb");
        fs::rename(&path, &saved)?;
        fs::write(&path, b"replacement")?;
        assert!(prune_journal(journal, true, false)?.is_none());
        assert_eq!(fs::read(&path)?, b"replacement");
        fs::rename(saved, &path)?;
        prune(state, state, true, false)?;
        assert!(!path.exists() && !link.exists());
        Ok(())
    }

    #[test]
    fn prune_only_old_regular_executables() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let cache = root.join("verified-peer-binaries").join("ab".repeat(32));
        let platform = |tag: &str| cache.join(tag).join("linux-x86_64");
        let current = concat!("v", env!("CARGO_PKG_VERSION"));
        for tag in ["v0.0.1", current, "v999.0.0", "scratch"] {
            fs::create_dir_all(platform(tag))?;
            fs::write(platform(tag).join("fileroach"), b"binary")?;
        }
        let old = platform("v0.0.1");
        fs::write(old.join("notes"), b"keep")?;
        symlink(platform(current), cache.join("v0.0.1/linux-aarch64"))?;
        fs::create_dir_all(platform("v0.0.2"))?;
        symlink(old.join("notes"), platform("v0.0.2").join("fileroach"))?;
        let files = super::cache(root, root, false)?;
        assert_eq!(files.len(), 3);
        assert_eq!(files.iter().filter(|f| f.stale).count(), 1);
        assert!(old.join("fileroach").exists());
        super::cache(root, root, true)?;
        assert!(!old.join("fileroach").exists());
        assert!(old.join("notes").exists());
        for tag in [current, "v999.0.0", "scratch", "v0.0.2"] {
            assert!(platform(tag).join("fileroach").exists());
        }
        Ok(())
    }
}
