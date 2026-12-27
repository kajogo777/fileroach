pub mod history;
mod install;

use crate::{IgnoreRule, ignore::Rules};
use crate::{
    delta::{self, Content},
    observer::{Dirty, Observer},
};
use anyhow::{Context, Result, bail, ensure};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{
        Dir, DirBuilder, DirBuilderExt, File, MetadataExt, OpenOptions, OpenOptionsExt,
        Permissions, PermissionsExt,
    },
};
use install::{InstallMember, payload_name};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    io::{self, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::fs::MetadataExt as UnixMetadataExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
pub(crate) mod apfs;

const STATE_DIR: &str = ".fileroach";
const MAX_RECEIPT_GROUPS: usize = 16_384;
const RECEIPT_COMPACT_GROUPS: usize = 128;
pub(crate) type Receipt = [u8; 32];

#[derive(Clone, Copy)]
pub(crate) struct BatchEvidence<'a> {
    pub scope: &'a Receipt,
    pub proofs: &'a [Receipt],
}

#[derive(Clone, Copy)]
pub(crate) struct BatchSync {
    pub file_workers: usize,
    pub group_seed_data: bool,
    directory_workers: usize,
}

const STAGING_SPACE_INTERVAL: u64 = 32 * 1024 * 1024;
const DIRECTORY_REPLACEMENT_GRACE: Duration = Duration::from_millis(30);
const TRUNCATION_GRACE: Duration = Duration::from_millis(30);
pub const DEFAULT_IGNORES: &[&str] = &[
    STATE_DIR,
    ".bento",
    "bento.toml",
    "fileroach.toml",
    ".fileroach-enroll-*",
    ".fileroach-config-*",
    ".fileroach-peer.*",
];

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Snapshot {
    pub size: u64,
    pub hash: ContentId,
    pub executable: bool,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ContentId(pub [u8; 32]);

impl Serialize for ContentId {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

impl<'de> Deserialize<'de> for ContentId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let value = std::borrow::Cow::<str>::deserialize(d)?;
        let mut bytes = [0; 32];
        hex::decode_to_slice(value.as_bytes(), &mut bytes).map_err(serde::de::Error::custom)?;
        Ok(Self(bytes))
    }
}

impl Snapshot {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.size <= i64::MAX as u64,
            "file size exceeds filesystem range"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Entry {
    File(Snapshot),
    Directory,
    Symlink(String),
    Unsupported,
}

impl Entry {
    pub(crate) fn validate(&self, path: &str) -> Result<()> {
        match self {
            Self::File(file) => file.validate(),
            Self::Directory => Ok(()),
            Self::Symlink(target) => {
                ensure!(
                    safe_link(path, target),
                    "unsafe relative symlink at {path:?}"
                );
                Ok(())
            }
            Self::Unsupported => bail!("unsupported filesystem entry at {path:?}"),
        }
    }
}

pub(crate) type Manifest = BTreeMap<String, Entry>;
pub(crate) type Patch = BTreeMap<String, Option<Entry>>;

pub(crate) fn apply_patch(tree: &mut Manifest, patch: Patch, report: bool) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for (path, entry) in patch {
        if report {
            paths.insert(path.clone());
        }
        if let Some(entry) = entry {
            tree.insert(path, entry);
        } else {
            tree.remove(&path);
        }
    }
    paths
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    device: u64,
    inode: u64,
    mtime: i64,
    ctime: i64,
    mode: u32,
    mtime_ns: u32,
    ctime_ns: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileVersion {
    size: u64,
    identity: Fingerprint,
}

impl Fingerprint {
    fn same_file_and_mode(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode && self.mode == other.mode
    }
}

const MAX_APPEND_PROOFS: usize = 64;
const MIN_APPEND_BASIS: u64 = 8 * 1024;

#[derive(Debug)]
struct SourceChanged(String);

impl std::fmt::Display for SourceChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub(crate) fn source_changed(error: &anyhow::Error) -> bool {
    error.is::<SourceChanged>()
        || error.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        })
}

#[derive(Default)]
struct ScanCache {
    // Only the independent history observer needs the bytes it hashes.
    history: Option<history::ScanBuffer>,
    files: HashMap<Box<str>, Fingerprint>,
    append_prefixes: BTreeMap<String, Snapshot>,
}

impl ScanCache {
    fn forget(&mut self, path: &str) {
        self.files.remove(path);
        self.append_prefixes.remove(path);
    }

    fn scan_file(
        &mut self,
        path: &str,
        file: File,
        previous: Option<&Snapshot>,
    ) -> Result<Snapshot> {
        let version = file_version(&file)?;
        if let Some(buffer) = &mut self.history
            && buffer.can_fit(version.size)
        {
            let value = buffer.read(file, version)?;
            self.files.insert(path.into(), version.identity);
            return Ok(value);
        }
        let prefix = previous
            .filter(|snapshot| snapshot.size >= MIN_APPEND_BASIS && snapshot.size < version.size);
        let (value, verified) = snapshot_and_prefix(file, version, prefix, self.history.is_none())?;
        let proof = prefix.filter(|_| verified).cloned();
        self.append_prefixes.remove(path);
        if let Some(proof) = proof {
            if self.append_prefixes.len() == MAX_APPEND_PROOFS {
                self.append_prefixes.pop_first();
            }
            self.append_prefixes.insert(path.to_owned(), proof);
        }
        self.files.insert(path.into(), version.identity);
        Ok(value)
    }
}

// Bound local enumeration before building a complete map. Use the same
// path, entry and symlink accounting as the peer protocol.
#[derive(Default, Clone, Copy)]
struct ManifestUsage {
    entries: usize,
    bytes: usize,
}

impl ManifestUsage {
    fn check(&self) -> Result<()> {
        ensure!(
            self.entries <= crate::protocol::MAX_MANIFEST_ENTRIES
                && self.bytes <= crate::protocol::MAX_MANIFEST_BYTES,
            "local workspace exceeds the manifest limit. Exclude files or split the root"
        );
        Ok(())
    }

    fn add(&mut self, path: &str, entry: &Entry) -> Result<()> {
        self.entries += 1;
        self.bytes += crate::protocol::manifest_entry_bytes(path.len(), Some(entry));
        self.check()
    }

    // Validate the entire replacement before changing the current manifest.
    fn updated(mut self, current: &Manifest, patch: &Patch) -> Result<Self> {
        for (path, after) in patch {
            if let Some(before) = current.get(path) {
                self.entries -= 1;
                self.bytes -= crate::protocol::manifest_entry_bytes(path.len(), Some(before));
            }
            if let Some(entry) = after {
                self.entries += 1;
                self.bytes += crate::protocol::manifest_entry_bytes(path.len(), Some(entry));
            }
        }
        self.check()?;
        Ok(self)
    }
}

pub(crate) struct Workspace {
    pub(crate) journal_directory: Option<PathBuf>,
    root: Dir,
    path: PathBuf,
    observer: Observer,
    case_sensitive: bool,
    last_verified: Option<Instant>,
    pub manifest: Manifest,
    usage: ManifestUsage,
    state: Arc<Dir>,
    receipts: Mutex<BTreeSet<u64>>,
    max_staging_bytes: u64,
    #[cfg(target_os = "linux")]
    seed_data_barrier: SeedDataBarrier,
    #[cfg(target_os = "linux")]
    grouped_seed_resume: Mutex<Option<Instant>>,
    pub id: String,
    ignores: Rules,
    cache: ScanCache,
    pub(crate) activity: Option<crate::ActivityObserver>,
    revoked: Option<Arc<AtomicBool>>,
    _lock: std::fs::File,
    history: Option<Arc<history::Archive>>,
    restoring: bool,
}

fn read_replica_marker(root: &Dir, directory: &str) -> Result<Option<String>> {
    let state = match root.open_dir_nofollow(directory) {
        Ok(state) => state,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let Some(marker) = read_state(&state, "replica")? else {
        return Ok(None);
    };
    let mut contents = String::new();
    marker.take(128).read_to_string(&mut contents)?;
    Ok(Some(contents))
}

/// Conservative read-only check for journal retirement. Older clients also
/// accept ID-only markers and can migrate .bento when opening a workspace.
/// A possible owner vetoes deletion without authorizing sync with that ID.
pub fn workspace_claims_replica(path: &Path, replica: &str) -> Result<bool> {
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    for directory in [STATE_DIR, ".bento"] {
        if let Some(contents) = read_replica_marker(&root, directory)? {
            let id = contents.split('\n').next().unwrap_or_default();
            ensure!(
                valid_id(id),
                "cannot verify {directory}/replica in {}",
                path.display()
            );
            if id.eq_ignore_ascii_case(replica) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Read the replica marker if it still belongs to this physical directory.
pub fn workspace_replica_id(path: &Path) -> Result<Option<String>> {
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    let Some(contents) = read_replica_marker(&root, STATE_DIR)? else {
        return Ok(None);
    };
    let metadata = root.dir_metadata()?;
    let physical = format!("{}:{}", metadata.dev(), metadata.ino());
    Ok(contents
        .split_once('\n')
        .filter(|(id, origin)| valid_id(id) && *origin == physical)
        .map(|(id, _)| id.to_owned()))
}

impl Workspace {
    pub(crate) fn preview_scan(
        path: &Path,
        ignore: &[IgnoreRule],
        mut baseline: Manifest,
        mut changed: impl FnMut(&str, Option<Entry>, Option<Entry>),
    ) -> Result<()> {
        let root = Dir::open_ambient_dir(path, ambient_authority())?;
        let ignores = compile_ignores(ignore)?;
        let mut usage = ManifestUsage::default();
        TreeScan {
            ignores: &ignores,
            previous: &Manifest::new(),
            cache: &mut ScanCache::default(),
        }
        .directory(&root, "", &mut |path, entry| {
            usage.add(path, &entry)?;
            let before = baseline.remove(path);
            if before.as_ref() != Some(&entry) {
                changed(path, before, Some(entry));
            }
            Ok(())
        })?;
        for (path, entry) in baseline {
            if !ignored_tree(&ignores, &path) {
                changed(&path, Some(entry), None);
            }
        }
        Ok(())
    }

    pub fn seed_scanner(&mut self) -> Result<SeedScanner> {
        self.observer.take()?;
        self.verify_root()?;
        Ok(SeedScanner {
            root: self.root.try_clone()?,
            ignores: self.ignores.clone(),
        })
    }

    pub fn complete_seed_scan(&mut self, scan: SeedScan) {
        self.usage = scan.usage;
        self.manifest = scan.manifest;
        self.cache = scan.cache;
        self.last_verified = Some(Instant::now());
        for (path, entry) in &self.manifest {
            if entry == &Entry::Directory {
                self.observer.watch_directory(path);
            }
        }
    }

    pub fn open(path: &Path, ignore: &[IgnoreRule]) -> Result<Self> {
        Self::open_beneath(path, None, ignore)
    }

    pub fn open_beneath(
        base: &Path,
        relative: Option<&str>,
        ignore: &[IgnoreRule],
    ) -> Result<Self> {
        Self::open_inner(base, relative, ignore, None, None)
    }

    fn open_inner(
        base: &Path,
        relative: Option<&str>,
        ignore: &[IgnoreRule],
        owner: Option<&Workspace>,
        history_cache: Option<usize>,
    ) -> Result<Self> {
        let max_staging_bytes = std::env::var_os("FILEROACH_MAX_STAGING_BYTES")
            .map(|value| {
                value
                    .to_str()
                    .and_then(|value| value.parse::<std::num::NonZeroU64>().ok())
                    .map(std::num::NonZeroU64::get)
                    .context("FILEROACH_MAX_STAGING_BYTES must be a positive byte count")
            })
            .transpose()?
            .unwrap_or(u64::MAX);
        let ignores = compile_ignores(ignore)?;
        let mut path = base
            .canonicalize()
            .with_context(|| format!("resolve workspace {}", base.display()))?;
        let mut root = Dir::open_ambient_dir(&path, ambient_authority())
            .with_context(|| format!("open workspace {}", path.display()))?;
        if let Some(relative) = relative {
            ensure!(valid_path(relative), "invalid root path");
            ensure!(!ignored_tree(&ignores, relative), "root path is excluded");
            for component in relative.split('/') {
                root = root
                    .open_dir_nofollow(component)
                    .with_context(|| format!("open authorized root {relative:?}"))?;
                path.push(component);
            }
        }
        let watcher_ignores = ignores.clone();
        let observer = Observer::watch(&path, root.as_fd(), move |relative| {
            relative.to_str().is_none_or(|p| {
                !ignored_tree(&watcher_ignores, p) || !watcher_ignores.spellings(p).is_empty()
            })
        })?;
        match root.create_dir_with(STATE_DIR, DirBuilder::new().mode(0o700)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let state = Arc::new(root.open_dir_nofollow(STATE_DIR)?);
        let state_metadata = state.dir_metadata()?;
        // Existing state may use the old default mode, but only its owner may write it.
        ensure!(
            state_metadata.uid() == unsafe { libc::geteuid() }
                && state_metadata.mode() & 0o022 == 0,
            "workspace state must be owned by the agent user and protected from other writers"
        );
        ensure_git_ignore(&state)?;
        let lock = if let Some(owner) = owner {
            owner.verify_root()?;
            let expected = owner.state.dir_metadata()?;
            ensure!(
                expected.dev() == state_metadata.dev() && expected.ino() == state_metadata.ino(),
                "workspace state replaced"
            );
            owner._lock.try_clone()?
        } else {
            let lock = state
                .open_with(
                    "lock",
                    OpenOptions::new()
                        .write(true)
                        .create(true)
                        .follow(FollowSymlinks::No)
                        .mode(0o600),
                )?
                .into_std();
            lock.try_lock()
                .with_context(|| format!("lock workspace {}", path.display()))?;
            lock
        };
        let identity = root.dir_metadata()?;
        let physical = format!("{}:{}", identity.dev(), identity.ino());
        let id = match read_state(&state, "replica")? {
            Some(mut file) => {
                let mut marker = String::new();
                (&mut file).take(128).read_to_string(&mut marker)?;
                match marker.split_once('\n') {
                    Some((id, previous)) if valid_id(id) && previous == physical => id.to_owned(),
                    Some((id, _)) if valid_id(id) => random_id()?,
                    _ => bail!("invalid workspace replica identity"),
                }
            }
            None => random_id()?,
        };
        let marker = format!("{id}\n{physical}");
        if read_state(&state, "replica")?
            .map(|file| {
                let mut contents = String::new();
                file.take(128)
                    .read_to_string(&mut contents)
                    .map(|_| contents)
            })
            .transpose()?
            .as_deref()
            != Some(&marker)
        {
            atomic_write(&state, "replica", |file| {
                Ok(file.write_all(marker.as_bytes())?)
            })?;
        }
        // Probe the destination filesystem instead of hard-coding a platform assumption.
        let case_probe = Stage::new(&state)?;
        let case_sensitive = match state.symlink_metadata(case_probe.name.to_ascii_uppercase()) {
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error.into()),
        };
        drop(case_probe);
        #[cfg(target_os = "linux")]
        let seed_data_barrier = seed_data_barrier(&path, &root, &state);
        let (receipts, leftovers) = inventory_state(&state)?;
        let history = if let Some(owner) = owner {
            ensure!(owner.id == id, "history replica changed");
            owner.history.clone()
        } else if let Some(bytes) = history_cache {
            Some(Arc::new(history::Archive::open(&state, &id, bytes)?))
        } else {
            None
        };
        let workspace = Self {
            journal_directory: None,
            history,
            restoring: false,
            root,
            path,
            observer,
            case_sensitive,
            last_verified: None,
            manifest: Manifest::new(),
            usage: ManifestUsage::default(),
            state,
            receipts: Mutex::new(receipts),
            max_staging_bytes,
            #[cfg(target_os = "linux")]
            seed_data_barrier,
            #[cfg(target_os = "linux")]
            grouped_seed_resume: Mutex::new(None),
            id,
            ignores,
            cache: ScanCache::default(),
            activity: None,
            revoked: None,
            _lock: lock,
        };
        workspace.recover_applications(leftovers)?;
        Ok(workspace)
    }

    pub(crate) fn report_activity(&self, phase: &'static str, entries: usize) {
        if let Some(observer) = &self.activity {
            observer(phase, entries, 0, None);
        }
    }

    pub(crate) fn watch_revocation(&mut self, revoked: Arc<AtomicBool>) {
        self.revoked = Some(revoked);
    }

    pub(crate) fn check_active(&self) -> Result<()> {
        ensure!(
            !self
                .revoked
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire)),
            "workspace session has stopped"
        );
        Ok(())
    }

    fn recover_applications(&self, leftovers: Vec<String>) -> Result<()> {
        // Inspect all descriptors before sweeping unreferenced payloads.
        let mut unreferenced_payloads = Vec::new();
        for name in leftovers {
            if name.ends_with(".ready") {
                self.queue_ready(&name)?;
                continue;
            }
            if let Some(key) = name.strip_suffix(".pending") {
                self.replay_install(key)
                    .with_context(|| format!("recover {name}"))?;
            } else if name.starts_with("stage-") {
                remove_entry(&self.state, &name)?;
            } else {
                unreferenced_payloads.push(name);
            }
        }
        // A direct payload may have been staged before its recovery record was
        // installed. An armed payload was already inspected above. Any unresolved
        // recovery stops that pass before we reach this cleanup.
        let mut removed = false;
        let mut owned = HashSet::new();
        if let Some(archive) = &self.history {
            archive.ready_payloads(self, &mut owned)?;
        }
        for payload in unreferenced_payloads {
            if owned.contains(&payload) {
                continue;
            }
            match remove_entry(&self.state, payload) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if removed {
            sync_dir(&self.state)?;
        }
        Ok(())
    }

    fn recover_install(
        &self,
        payload: &str,
        record: &Application,
        receipt: Option<&RecoveryReceipt>,
    ) -> Result<(bool, Option<Receipt>)> {
        self.check_path(&record.path)?;
        if record.before.is_none() {
            let staged = match self.state.symlink_metadata(payload) {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            // Fresh installs consume the stage with an exclusive rename. Until
            // then the file can still be private, including during a data flush.
            let expected = if staged { None } else { record.after.as_ref() };
            let mut proof = None;
            if let Some(receipt) = receipt
                && self.confirm_recovered_entry(&record.path, expected)?
            {
                proof = Some(if staged {
                    unpublished_receipt(&receipt.proof)
                } else {
                    receipt.proof
                });
            }
            return Ok((
                staged,
                proof.or_else(|| receipt.map(|receipt| uncertain_receipt(&receipt.proof))),
            ));
        }
        let staged = optional_entry(&self.state, payload, &record.path)?;
        let installed = match staged.as_ref() {
            Some(entry) if Some(entry) == record.before.as_ref() => {
                ensure!(
                    *entry != Entry::Directory
                        || self
                            .state
                            .open_dir_nofollow(payload)?
                            .entries()?
                            .next()
                            .is_none(),
                    "displaced directory has contents at {}/.fileroach/{payload}",
                    self.path.display()
                );
                Some(Some(entry) != record.after.as_ref())
            }
            Some(entry) if Some(entry) == record.after.as_ref() => Some(false),
            Some(_) => bail!(
                "divergent displaced entry at {}/.fileroach/{payload} for {:?}",
                self.path.display(),
                record.path
            ),
            // A deletion moves the old entry into a private payload that did
            // not exist before it ran.
            None if record.after.is_none() => Some(false),
            None => None,
        };
        let proof = match (receipt, installed) {
            (Some(receipt), Some(installed)) => {
                let expected = if installed {
                    &record.after
                } else {
                    &record.before
                };
                self.confirm_recovered_entry(&record.path, expected.as_ref())?
                    .then(|| {
                        if installed {
                            receipt.proof
                        } else {
                            unpublished_receipt(&receipt.proof)
                        }
                    })
            }
            _ => None,
        };
        Ok((
            staged.is_some(),
            proof.or_else(|| receipt.map(|receipt| uncertain_receipt(&receipt.proof))),
        ))
    }

    fn confirm_recovered_entry(&self, path: &str, expected: Option<&Entry>) -> Result<bool> {
        let Ok((parent, name)) = self.parent(path, false) else {
            return Ok(false);
        };
        if optional_entry(&parent, &name, path)?.as_ref() != expected {
            return Ok(false);
        }
        if matches!(expected, Some(Entry::File(_))) {
            open_regular(&parent, &name)?.sync_all()?;
        }
        sync_dir(&parent)?;
        sync_dir(&self.state)?;
        Ok(true)
    }

    fn retain_recovered_receipts(&self, scope: &Receipt, proofs: Vec<Receipt>) -> Result<()> {
        let mut missing: HashSet<_> = proofs.into_iter().collect();
        let mut cursor = Some(0);
        while let Some(after) = cursor.filter(|_| !missing.is_empty()) {
            let (present, next) = self.receipt_page(scope, after)?;
            for proof in present {
                missing.remove(&proof);
            }
            cursor = next;
        }
        if !missing.is_empty() {
            self.advance_receipts(scope, &missing.into_iter().collect::<Vec<_>>())?;
        }
        Ok(())
    }

    // A second name for the existing marker survives workspace renames. When
    // hard links are unavailable (e.g. another volume), pruning must skip it.
    pub(crate) fn link_marker(&self, parent: &Path) -> io::Result<[u8; 16]> {
        let dir = Dir::open_ambient_dir(parent, ambient_authority())?;
        let name = format!("replica-{}.marker", self.id);
        let marker = self.state.symlink_metadata("replica")?;
        if !marker.is_file() {
            return Err(io::Error::other("invalid replica marker"));
        }
        match self.state.hard_link("replica", &dir, &name) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let link = dir.symlink_metadata(name)?;
        if link.dev() != marker.dev() || link.ino() != marker.ino() || link.nlink() < 2 {
            return Err(io::Error::other("replica marker link mismatch"));
        }
        let mut id = [0; 16];
        id[..8].copy_from_slice(&link.dev().to_be_bytes());
        id[8..].copy_from_slice(&link.ino().to_be_bytes());
        Ok(id)
    }

    pub fn physical_path(&self) -> &Path {
        &self.path
    }

    pub fn generation(&self) -> Result<u64> {
        let last = self.receipts.lock().unwrap().last().copied().unwrap_or(0);
        Ok(last.max(self.base_generation()?))
    }

    pub(crate) fn base_generation(&self) -> Result<u64> {
        let Some(mut file) = read_state(&self.state, "generation")? else {
            return Ok(0);
        };
        let mut value = [0; 8];
        file.read_exact(&mut value)?;
        ensure!(file.read(&mut [0])? == 0, "invalid replica generation");
        Ok(u64::from_be_bytes(value))
    }

    pub fn advance(&self) -> Result<u64> {
        self.verify_root()?;
        let value = self
            .generation()?
            .checked_add(1)
            .context("replica generation exhausted")?;
        self.write_generation(value)?;
        Ok(value)
    }

    fn write_generation(&self, value: u64) -> Result<()> {
        atomic_write(&self.state, "generation", |file| {
            file.write_all(&value.to_be_bytes())?;
            Ok(())
        })
    }

    pub(crate) fn check_receipt_space(&self, groups: usize) -> Result<()> {
        ensure!(
            self.receipts.lock().unwrap().len() + groups <= MAX_RECEIPT_GROUPS,
            "the peer must acknowledge its checkpoint before installing more changes"
        );
        Ok(())
    }

    pub(crate) fn advance_receipts(&self, scope: &Receipt, proofs: &[Receipt]) -> Result<u64> {
        self.verify_root()?;
        self.check_receipt_space(1)?;
        ensure!(
            (1..=crate::protocol::MAX_SEED_FILES).contains(&proofs.len()),
            "invalid receipt group"
        );
        let value = self
            .generation()?
            .checked_add(1)
            .context("replica generation exhausted")?;
        atomic_write(&self.state, &receipt_name(value), |file| {
            file.write_all(scope)?;
            for proof in proofs {
                file.write_all(proof)?;
            }
            Ok(())
        })?;
        self.receipts.lock().unwrap().insert(value);
        Ok(value)
    }

    pub(crate) fn receipt_page(
        &self,
        scope: &Receipt,
        after: u64,
    ) -> Result<(Vec<Receipt>, Option<u64>)> {
        use std::ops::Bound::{Excluded, Unbounded};

        let groups = self.receipts.lock().unwrap();
        let mut matching = Vec::new();
        let mut cursor = after;
        for &generation in groups.range((Excluded(after), Unbounded)) {
            if matching.len() >= crate::protocol::MAX_SEED_FILES * 2 {
                return Ok((matching, Some(cursor)));
            }
            cursor = generation;
            let mut file = open_regular(&self.state, &receipt_name(generation))?;
            let mut expected = [0; 32];
            file.read_exact(&mut expected)?;
            let length = file.metadata()?.len();
            ensure!(
                (64..=32 * (crate::protocol::MAX_SEED_FILES as u64 + 1)).contains(&length)
                    && length % 32 == 0,
                "invalid receipt group"
            );
            if expected == *scope {
                for _ in 1..length / 32 {
                    let mut receipt = [0; 32];
                    file.read_exact(&mut receipt)?;
                    matching.push(receipt);
                }
            }
        }
        Ok((matching, None))
    }

    pub(crate) fn compact_receipts(&self, through: u64) -> Result<()> {
        ensure!(through <= self.generation()?, "invalid receipt checkpoint");
        let mut groups = self.receipts.lock().unwrap();
        if groups.len() < RECEIPT_COMPACT_GROUPS || groups.first().is_none_or(|g| *g > through) {
            return Ok(());
        }
        if self.base_generation()? < through {
            self.write_generation(through)?;
        }
        while let Some(generation) = groups.first().copied().filter(|g| *g <= through) {
            self.state.remove_file(receipt_name(generation))?;
            groups.remove(&generation);
        }
        sync_dir(&self.state)
    }

    pub(crate) fn compact_local_receipts(&self, scope: &Receipt) -> Result<()> {
        let generation = self.generation()?;
        let mut groups = self.receipts.lock().unwrap();
        let mut installed = Vec::new();
        for &group in groups.iter() {
            let mut file = open_regular(&self.state, &receipt_name(group))?;
            let mut actual = [0; 32];
            file.read_exact(&mut actual)?;
            if actual == *scope {
                installed.push(group);
            }
        }
        if !installed.is_empty() {
            if self.base_generation()? < generation {
                self.write_generation(generation)?;
            }
            for group in installed {
                self.state.remove_file(receipt_name(group))?;
                groups.remove(&group);
            }
            sync_dir(&self.state)?;
        }
        Ok(())
    }

    pub(crate) fn commit_install(
        &self,
        installed: Option<Installed>,
        receipt: Option<&RecoveryReceipt>,
    ) -> Result<()> {
        if let Some(receipt) = receipt {
            self.advance_receipts(&receipt.scope, &[receipt.proof])?;
        }
        self.cleanup_installs(installed)
    }

    pub fn remember(&mut self, path: &str, entry: Option<Entry>) -> Result<()> {
        self.cache.forget(path);
        let patch = BTreeMap::from([(path.to_owned(), entry)]);
        self.usage = self.usage.updated(&self.manifest, &patch)?;
        self.observer.update_directories(&patch);
        apply_patch(&mut self.manifest, patch, false);
        Ok(())
    }

    pub fn event_fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        self.observer.fds()
    }

    pub fn verification_interval(&self) -> Duration {
        self.observer.interval()
    }

    pub fn verify_root(&self) -> Result<()> {
        let opened = self.root.dir_metadata()?;
        let current = std::fs::symlink_metadata(&self.path)
            .with_context(|| format!("workspace root disappeared: {}", self.path.display()))?;
        ensure!(
            current.is_dir() && opened.dev() == current.dev() && opened.ino() == current.ino(),
            "workspace root was replaced: {}",
            self.path.display()
        );
        let opened = self.state.dir_metadata()?;
        let current = self.root.symlink_metadata(STATE_DIR)?;
        ensure!(
            current.is_dir() && opened.dev() == current.dev() && opened.ino() == current.ino(),
            "workspace metadata was replaced: {}",
            self.path.display()
        );
        let mut id = String::new();
        open_regular(&self.state, "replica")?
            .take(128)
            .read_to_string(&mut id)?;
        ensure!(
            id == format!(
                "{}\n{}:{}",
                self.id,
                self.root.dir_metadata()?.dev(),
                self.root.dir_metadata()?.ino()
            ),
            "workspace replica identity changed: {}",
            self.path.display()
        );
        Ok(())
    }

    pub fn refresh(&mut self, verify: bool, report: bool) -> Result<Patch> {
        self.refresh_inner(verify, report).inspect_err(|_| {
            // A partial scan must not leave cached fingerprints or consume
            // dirty hints that would let a retry bypass the failed scan.
            self.last_verified = None;
            self.cache.files.clear();
            self.cache.append_prefixes.clear();
        })
    }

    fn refresh_inner(&mut self, verify: bool, report: bool) -> Result<Patch> {
        // Check identity after draining root move notifications. A failed
        // check must not lose those edits if a history worker retries.
        let dirty = self.observer.take()?;
        self.verify_root()
            .inspect_err(|_| self.last_verified = None)?;
        if verify
            || self
                .last_verified
                .is_none_or(|t| t.elapsed() >= self.observer.interval())
            || matches!(dirty, Dirty::All)
        {
            if !self.manifest.is_empty() {
                return self.refresh_existing(report);
            }
            let mut entries = Manifest::new();
            let mut usage = ManifestUsage::default();
            TreeScan {
                ignores: &self.ignores,
                previous: &self.manifest,
                cache: &mut self.cache,
            }
            .directory(&self.root, "", &mut |path, entry| {
                usage.add(path, &entry)?;
                entries.insert(path.to_owned(), entry);
                Ok(())
            })?;
            let mut patch = Patch::new();
            for (path, entry) in &entries {
                if entry == &Entry::Directory {
                    self.observer.watch_directory(path);
                }
                if report {
                    patch.insert(path.clone(), Some(entry.clone()));
                }
            }
            self.observer.update_directories(&patch);
            self.usage = usage;
            self.manifest = entries;
            self.prune_scan_cache();
            self.last_verified = Some(Instant::now());
            return Ok(patch);
        }
        let Dirty::Paths(paths) = dirty else {
            return Ok(Patch::new());
        };
        let mut candidates = BTreeSet::new();
        for path in paths {
            let path = path
                .to_str()
                .context("workspace contains a non-UTF-8 name")?;
            if self
                .ignores
                .spellings(path)
                .iter()
                .any(|spelling| spelling != path)
            {
                return self.refresh_existing(report);
            }
            self.check_path(path)?;
            let topmost_unknown = path.match_indices('/').find_map(|(end, _)| {
                let parent = &path[..end];
                (!matches!(self.manifest.get(parent), Some(Entry::Directory))).then_some(parent)
            });
            let candidate = topmost_unknown.unwrap_or(path);
            if !candidate
                .match_indices('/')
                .any(|(end, _)| candidates.contains(&candidate[..end]))
            {
                candidates.insert(candidate.to_owned());
            }
        }

        let mut patch = Patch::new();
        let mut scanned = ManifestUsage::default();
        let mut absent_directories = Vec::new();
        for path in candidates {
            let entries = self.scan_candidate(&path, &mut scanned)?;
            if entries.is_empty() && self.manifest.get(&path) == Some(&Entry::Directory) {
                absent_directories.push(path);
            } else {
                self.record_candidate(&path, entries, &mut patch);
            }
        }
        if !absent_directories.is_empty() {
            // Moving the old directory away and renaming its replacement into
            // place can briefly look like deletion of an entire subtree.
            std::thread::sleep(DIRECTORY_REPLACEMENT_GRACE);
            for path in absent_directories {
                let entries = self.scan_candidate(&path, &mut scanned)?;
                self.record_candidate(&path, entries, &mut patch);
            }
        }
        self.confirm_newly_empty(&mut patch)?;
        // Skip the separate history scanner, initial copies and batches. A
        // missed hint is harmless because FSEvents still covers the whole tree.
        #[cfg(target_os = "macos")]
        if self.cache.history.is_none()
            && patch.len() == 1
            && let Some((path, Some(Entry::File(_)))) = patch.first_key_value()
            && matches!(self.manifest.get(path), Some(Entry::File(_)))
            && let Ok((parent, name)) = self.parent(path, false)
            && let Ok(file) = parent.open_with(
                name,
                OpenOptions::new()
                    .read(true)
                    .follow(FollowSymlinks::No)
                    .custom_flags(libc::O_EVTONLY | libc::O_NONBLOCK),
            )
        {
            self.observer.watch_file(path, file);
        }
        self.usage = self.usage.updated(&self.manifest, &patch)?;
        self.observer.update_directories(&patch);
        apply_patch(&mut self.manifest, patch.clone(), false);
        Ok(patch)
    }

    fn scan_candidate(&mut self, path: &str, scanned: &mut ManifestUsage) -> Result<Manifest> {
        let mut entries = Manifest::new();
        let mut retries = 3;
        let initial = *scanned;
        loop {
            *scanned = initial;
            match self.scan_into(path, &mut entries, scanned) {
                Ok(()) => return Ok(entries),
                Err(error) if retries > 0 && source_changed(&error) => {
                    retries -= 1;
                    // A save may rename a file between readdir and open. The
                    // manifest still holds the old snapshots, so never pair
                    // them with fingerprints from this abandoned traversal.
                    for name in entries.keys() {
                        self.cache.forget(name);
                    }
                    entries.clear();
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn scan_into(
        &mut self,
        path: &str,
        entries: &mut Manifest,
        scanned: &mut ManifestUsage,
    ) -> Result<()> {
        match self.parent(path, false) {
            Ok((parent, name)) => match parent.symlink_metadata(&name) {
                Ok(_)
                    if self
                        .ignores
                        .spellings(path)
                        .iter()
                        .any(|spelling| spelling == path)
                        && !has_exact_spelling(&parent, &name)? =>
                {
                    scanned.add(path, &Entry::Unsupported)?;
                    entries.insert(path.into(), Entry::Unsupported);
                }
                Ok(meta) => TreeScan {
                    ignores: &self.ignores,
                    previous: &self.manifest,
                    cache: &mut self.cache,
                }
                .entry(
                    &parent,
                    &name,
                    path,
                    meta.file_type(),
                    &mut |path, entry| {
                        scanned.add(path, &entry)?;
                        entries.insert(path.to_owned(), entry);
                        Ok(())
                    },
                )?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            },
            Err(error)
                if error.chain().any(|cause| {
                    cause.downcast_ref::<io::Error>().is_some_and(|io| {
                        matches!(
                            io.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        )
                    })
                }) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn recheck_sources(&self, paths: &BTreeSet<String>) {
        self.observer.recheck(paths);
    }

    fn record_candidate(&mut self, path: &str, entries: Manifest, patch: &mut Patch) {
        if self.manifest.contains_key(path) && !entries.contains_key(path) {
            patch.insert(path.to_owned(), None);
            self.cache.forget(path);
        }
        let old_subtree = format!("{path}/");
        for (old, _) in self
            .manifest
            .range(old_subtree.clone()..)
            .take_while(|(p, _)| p.starts_with(&old_subtree))
        {
            if !entries.contains_key(old) {
                patch.insert(old.clone(), None);
                self.cache.forget(old);
            }
        }
        for (path, entry) in entries {
            if entry == Entry::Directory {
                self.observer.watch_directory(&path);
            }
            if self.manifest.get(&path) != Some(&entry) {
                patch.insert(path, Some(entry));
            }
        }
    }

    fn refresh_existing(&mut self, report: bool) -> Result<Patch> {
        let mut patch = self.scan_existing()?;
        if patch.iter().any(|(path, entry)| {
            entry.is_none() && self.manifest.get(path) == Some(&Entry::Directory)
        }) {
            // The first scan stored new fingerprints for these paths while the
            // manifest still holds their previous snapshots.
            for (path, entry) in &patch {
                if matches!(entry, Some(Entry::File(_))) {
                    self.cache.forget(path);
                }
            }
            std::thread::sleep(DIRECTORY_REPLACEMENT_GRACE);
            patch = self.scan_existing()?;
        }
        self.confirm_newly_empty(&mut patch)?;
        self.usage = self.usage.updated(&self.manifest, &patch)?;
        self.observer.update_directories(&patch);
        let reported = if report { patch.clone() } else { Patch::new() };
        apply_patch(&mut self.manifest, patch, false);
        self.prune_scan_cache();
        self.last_verified = Some(Instant::now());
        Ok(reported)
    }

    fn confirm_newly_empty(&mut self, patch: &mut Patch) -> Result<()> {
        let paths: Vec<_> = patch
            .iter()
            .filter(|(path, after)| {
                matches!(after, Some(Entry::File(file)) if file.size == 0)
                    && matches!(self.manifest.get(*path), Some(Entry::File(file)) if file.size != 0)
            })
            .map(|(path, _)| path.clone())
            .collect();
        if paths.is_empty() {
            return Ok(());
        }
        // In-place writers can expose an empty file between truncating and writing.
        #[cfg(feature = "fault-injection")]
        crate::pause_at("before_truncation_rescan")?;
        std::thread::sleep(TRUNCATION_GRACE);
        let mut scanned = ManifestUsage::default();
        for path in paths {
            self.cache.forget(&path);
            patch.remove(&path);
            let entries = self.scan_candidate(&path, &mut scanned)?;
            self.record_candidate(&path, entries, patch);
        }
        Ok(())
    }

    fn scan_existing(&mut self) -> Result<Patch> {
        let mut usage = ManifestUsage::default();
        let mut seen = HashSet::with_capacity(self.manifest.len());
        let mut patch = Patch::new();
        TreeScan {
            ignores: &self.ignores,
            previous: &self.manifest,
            cache: &mut self.cache,
        }
        .directory(&self.root, "", &mut |path, entry| {
            usage.add(path, &entry)?;
            if entry == Entry::Directory {
                self.observer.watch_directory(path);
            }
            if let Some((path, previous)) = self.manifest.get_key_value(path) {
                seen.insert(path);
                if *previous == entry {
                    return Ok(());
                }
            }
            patch.insert(path.to_owned(), Some(entry));
            Ok(())
        })?;
        for path in self.manifest.keys() {
            if !seen.contains(path) {
                patch.insert(path.clone(), None);
            }
        }
        Ok(patch)
    }

    fn prune_scan_cache(&mut self) {
        self.cache
            .files
            .retain(|path, _| matches!(self.manifest.get(path.as_ref()), Some(Entry::File(_))));
        self.cache
            .append_prefixes
            .retain(|path, _| self.cache.files.contains_key(path.as_str()));
    }

    pub fn check_path(&self, path: &str) -> Result<()> {
        ensure!(
            valid_path(path) && !ignored_tree(&self.ignores, path),
            "excluded or invalid path {path:?}"
        );
        Ok(())
    }

    fn parent(&self, path: &str, create: bool) -> Result<(Dir, String)> {
        self.check_path(path)?;
        let (parents, name) = path.rsplit_once('/').unwrap_or(("", path));
        Ok((self.open_directory(parents, create)?, name.to_owned()))
    }

    fn open_directory(&self, parents: &str, create: bool) -> Result<Dir> {
        let mut dir = self.root.try_clone()?;
        for part in parents.split('/').filter(|part| !part.is_empty()) {
            if create {
                match dir.create_dir(part) {
                    Ok(()) => sync_dir(&dir)?,
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let child = dir.open_dir_nofollow(part)?;
            if !self.case_sensitive && !has_open_spelling(&child, part) {
                ensure_exact_spelling(&dir, part)?;
            }
            dir = child;
        }
        Ok(dir)
    }

    fn verify_batch_parents(&self, directories: &BTreeMap<String, Dir>) -> Result<()> {
        self.verify_root()?;
        for (path, directory) in directories {
            let expected = directory.dir_metadata()?;
            let actual = self
                .open_directory(path, false)
                .with_context(|| format!("reopen batch destination directory {path:?}"))?
                .dir_metadata()?;
            ensure!(
                actual.dev() == expected.dev() && actual.ino() == expected.ino(),
                "destination directory moved during sync: {path:?}"
            );
        }
        Ok(())
    }

    pub fn open_file(&self, path: &str, expected: &Snapshot) -> Result<File> {
        let (dir, name) = self.parent(path, false)?;
        self.open_expected_file(&dir, &name, path, expected, false)
    }

    // Only for outgoing bodies bounded by expected.size. Destination bases,
    // history protection and conflict resolution still require an exact file.
    pub fn open_source(&self, path: &str, expected: &Snapshot) -> Result<File> {
        let (dir, name) = self.parent(path, false)?;
        self.open_expected_file(&dir, &name, path, expected, true)
    }

    pub fn open_batch_file<'a>(
        &self,
        path: &'a str,
        expected: &Snapshot,
        parents: &mut BTreeMap<&'a str, Dir>,
    ) -> Result<File> {
        self.check_path(path)?;
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let directory = match parents.entry(parent) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(self.parent(path, false)?.0)
            }
        };
        self.open_expected_file(directory, name, path, expected, true)
    }

    fn open_expected_file(
        &self,
        directory: &Dir,
        name: &str,
        path: &str,
        expected: &Snapshot,
        allow_growth: bool,
    ) -> Result<File> {
        ensure!(
            !self.ignores.excludes(path, false),
            "excluded file {path:?}"
        );
        let mut file = open_regular(directory, name)?;
        if !self.case_sensitive && !has_open_spelling(&file, name) {
            ensure_exact_spelling(directory, name)?;
        }
        let current = file_version(&file)?;
        let scanned = self.cache.files.get(path).filter(|_| {
            matches!(self.manifest.get(path), Some(Entry::File(snapshot)) if snapshot == expected)
        });
        let exact = current.size == expected.size
            && scanned.is_none_or(|scanned| *scanned == current.identity);
        ensure!(
            executable(current.identity.mode) == expected.executable
                && (exact
                    || (allow_growth
                        && current.size > expected.size
                        && scanned.is_none_or(|key| key.same_file_and_mode(current.identity))
                        && verify_prefix(&mut file, current, expected)?)),
            SourceChanged(format!("source changed during sync: {path:?}"))
        );
        // The receiving workspace verifies the streamed bytes against the scan.
        Ok(file)
    }

    pub fn choose_content(
        &self,
        path: &str,
        source: &mut File,
        after: &Snapshot,
        before: Option<&Snapshot>,
    ) -> Result<Content> {
        if let Some(before) =
            before.filter(|before| self.cache.append_prefixes.get(path) == Some(*before))
            && let Some(key) = self.cache.files.get(path)
            && matches!(self.manifest.get(path), Some(Entry::File(current)) if current == after)
            && file_version(source)?
                == (FileVersion {
                    size: after.size,
                    identity: *key,
                })
        {
            source.seek(SeekFrom::Start(before.size))?;
            return Ok(Content::Append);
        }
        delta::choose(source, after.size, before)
    }

    pub fn put(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Entry>,
        body: &mut dyn Read,
    ) -> Result<()> {
        let mut stage = self.begin_incoming(path, incoming)?;
        stage.receive(incoming.size, body)?;
        self.finish_incoming(path, incoming, before, stage)
    }

    pub fn begin_incoming(&self, path: &str, incoming: &Snapshot) -> Result<Incoming> {
        self.begin_incoming_with_space(path, incoming, incoming.size)
    }

    pub fn begin_incoming_with_space(
        &self,
        path: &str,
        incoming: &Snapshot,
        bytes: u64,
    ) -> Result<Incoming> {
        self.check_path(path)?;
        ensure!(
            !self.ignores.excludes(path, false),
            "excluded file {path:?}"
        );
        self.verify_root()?;
        self.check_staging_budget(incoming.size, bytes)?;
        self.stage_incoming_as(incoming, None)
    }

    pub fn check_staging_budget(&self, logical_bytes: u64, allocated_bytes: u64) -> Result<()> {
        ensure!(
            logical_bytes <= self.max_staging_bytes,
            "transfer exceeds FILEROACH_MAX_STAGING_BYTES"
        );
        check_staging_space(&self.state, allocated_bytes)
    }

    pub fn stage_incoming_as(&self, incoming: &Snapshot, name: Option<String>) -> Result<Incoming> {
        incoming.validate()?;
        Ok(Incoming {
            activity: self.activity.clone(),
            stage: match name {
                Some(name) => Stage::named(&self.state, name)?,
                None => Stage::new(&self.state)?,
            },
            bytes: 0,
            digest: Sha256::new(),
            limit: incoming.size,
            next_space_check: STAGING_SPACE_INTERVAL,
        })
    }

    pub fn finish_incoming(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Entry>,
        received: Incoming,
    ) -> Result<()> {
        let record =
            self.finish_incoming_after(path, incoming, before, received, None, || Ok(()))?;
        self.cleanup_installs(record)
    }

    pub fn finish_incoming_after(
        &self,
        path: &str,
        incoming: &Snapshot,
        before: Option<&Entry>,
        received: Incoming,
        receipt: Option<RecoveryReceipt>,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<Option<Installed>> {
        self.verify_root()?;
        let recorded = before.is_some() || receipt.is_some();
        let staged = received.seal(path, incoming, recorded, true)?;
        crate::crash_at("receiver.after_verification");
        authorize()?;
        #[cfg(feature = "fault-injection")]
        crate::pause_at("before_file_publication")?;
        self.check_active()?;
        let (dir, name) = self.parent(path, true)?;
        if recorded {
            let record = InstallMember {
                index: 0,
                application: Application {
                    path: path.into(),
                    before: before.cloned(),
                    after: Some(Entry::File(incoming.clone())),
                },
                receipt,
            };
            return self
                .install_recorded(&dir, &name, record, Some(&staged.name))
                .with_context(|| format!("install {path:?}"))
                .map(Some);
        } else {
            // An initial copy must never replace an existing file or symlink.
            self.state
                .hard_link(&staged.name, &dir, &name)
                .with_context(|| format!("create {path:?} without overwriting"))?;
            sync_dir(&dir)?;
        }
        Ok(None)
    }

    pub(crate) fn prepare_batch_sync<'a>(
        &self,
        staged: impl ExactSizeIterator<Item = &'a Incoming>,
        replacing: bool,
        has_receipts: bool,
        cold_seed: bool,
    ) -> Result<BatchSync> {
        let files = staged.len();
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        #[cfg(target_os = "linux")]
        if replacing && files >= 32 && matches!(self.seed_data_barrier, SeedDataBarrier::Btrfs) {
            // Queue all data before the first wave of fsyncs. File and
            // directory workers run in separate phases, never concurrently.
            for file in staged {
                file.start_writeback()?;
            }
            let workers = (2 * cores).min(32).min(files);
            return Ok(BatchSync {
                file_workers: workers,
                group_seed_data: false,
                directory_workers: workers,
            });
        }
        Ok(BatchSync {
            file_workers: cores
                .min(if cfg!(target_os = "macos") { 16 } else { 8 })
                .min(files),
            group_seed_data: !replacing && self.group_seed_data(cold_seed, files, has_receipts),
            directory_workers: cores.min(8),
        })
    }

    fn group_seed_data(&self, cold_seed: bool, files: usize, has_receipts: bool) -> bool {
        #[cfg(target_os = "macos")]
        {
            // Receipt-backed creates already share the install descriptor's flush.
            let _ = (cold_seed, files);
            !has_receipts && apfs::is_apfs(&self.state)
        }
        #[cfg(target_os = "linux")]
        {
            let _ = has_receipts;
            match self.seed_data_barrier {
                SeedDataBarrier::Files => false,
                SeedDataBarrier::DedicatedVolume => true,
                SeedDataBarrier::Btrfs => {
                    cold_seed
                        && files >= 16
                        && !self
                            .grouped_seed_resume
                            .lock()
                            .unwrap()
                            .is_some_and(|until| Instant::now() < until)
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = (cold_seed, files, has_receipts);
            false
        }
    }

    pub fn sync_seed_data(&self) -> Result<()> {
        // Every stage is in self.state. The seal workers have all completed
        // fsync, including mode changes. Require a full flush before linking.
        #[cfg(target_os = "macos")]
        apfs::flush_directory(&self.state)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let directory = self.state.open(".")?;
            let started = Instant::now();
            // syncfs waits for file contents and metadata on this filesystem.
            if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error()).context("sync seed data");
            }
            // Btrfs shares this barrier with other writers on the same volume.
            // Temporarily use per-file durability after a slow barrier.
            if matches!(self.seed_data_barrier, SeedDataBarrier::Btrfs)
                && started.elapsed() > Duration::from_millis(120)
            {
                *self.grouped_seed_resume.lock().unwrap() =
                    Some(Instant::now() + Duration::from_millis(250));
            }
        }
        Ok(())
    }

    pub fn finish_batch(
        &self,
        incoming: Vec<StagedFile>,
        key: Option<&str>,
        evidence: Option<BatchEvidence<'_>>,
        sync: BatchSync,
    ) -> Result<Option<u64>> {
        #[cfg(feature = "fault-injection")]
        crate::pause_at("before_batch_publication")?;
        self.check_active()?;
        self.verify_root()?;
        if let Some(evidence) = evidence {
            ensure!(
                evidence.proofs.len() == incoming.len(),
                "incomplete batch receipts"
            );
        }
        let mut descriptors = Vec::new();
        let mut directories = BTreeMap::new();
        let mut writes = Vec::new();
        for (index, file) in incoming.into_iter().enumerate() {
            self.check_path(&file.path)?;
            ensure!(
                !self.ignores.excludes(&file.path, false),
                "excluded file {:?}",
                file.path
            );
            let (parent, name) = file.path.rsplit_once('/').unwrap_or(("", &file.path));
            let directory = match directories.entry(parent.to_owned()) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(self.parent(&file.path, true)?.0)
                }
            };
            let payload = if file.before.is_some() || evidence.is_some() {
                let key = key.context("protected batch has no recovery key")?;
                ensure!(
                    file.stage.name == payload_name(key, index),
                    "invalid replacement payload"
                );
                if let Some(before) = &file.before {
                    ensure!(
                        entry_snapshot_named(directory, name, &file.path, !self.case_sensitive)?
                            == *before,
                        "destination changed during sync: {:?}",
                        file.path
                    );
                }
                let payload = file.stage.name.clone();
                descriptors.push(InstallMember {
                    index,
                    receipt: evidence.map(|evidence| RecoveryReceipt {
                        scope: *evidence.scope,
                        proof: evidence.proofs[index],
                    }),
                    application: Application {
                        path: file.path.clone(),
                        before: file.before.clone(),
                        after: Some(Entry::File(file.after.clone())),
                    },
                });
                Some(payload)
            } else {
                None
            };
            let parent = parent.to_owned();
            let name = name.to_owned();
            writes.push((file, parent, name, payload));
        }
        let descriptor = if let Some(key) = key.filter(|_| !descriptors.is_empty()) {
            crate::crash_at("receiver.before_batch_record");
            // The descriptor owns these payloads even if its write returns an
            // ambiguous error. Recovery examines them before cleaning orphans.
            for (file, _, _, payload) in &mut writes {
                if payload.is_some() {
                    file.stage.cleanup = false;
                }
            }
            let name = self.write_install(key, &descriptors)?;
            crate::crash_at("receiver.after_batch_record");
            Some((key, name))
        } else {
            None
        };
        if sync.group_seed_data {
            crate::crash_at("receiver.before_seed_data_sync");
            self.sync_seed_data()?;
            crate::crash_at("receiver.after_seed_data_sync");
        }
        #[cfg(feature = "fault-injection")]
        crate::pause_at("before_batch_swap")?;
        self.verify_batch_parents(&directories)?;
        for (file, parent, name, payload) in &writes {
            let directory = &directories[parent];
            if let (Some(payload), Some(_)) = (payload, &file.before) {
                swap(&self.state, payload, directory, name)?;
                if entry_snapshot(&self.state, payload, &file.path)
                    .ok()
                    .as_ref()
                    != file.before.as_ref()
                {
                    #[cfg(feature = "fault-injection")]
                    crate::pause_at("before_batch_restore")?;
                    restore_displaced(
                        &self.state,
                        payload,
                        directory,
                        name,
                        &file.path,
                        Some(&Entry::File(file.after.clone())),
                    )?;
                    bail!("destination changed during installation: {:?}", file.path);
                }
                crate::crash_at("receiver.after_batch_swap");
            } else if let Some(payload) = payload {
                rename_entry(&self.state, payload, directory, name, false)
                    .with_context(|| format!("create {:?} without overwriting", file.path))?;
                crate::crash_at("receiver.after_batch_create");
            } else {
                self.state
                    .hard_link(&file.stage.name, directory, name)
                    .with_context(|| format!("create {:?} without overwriting", file.path))?;
            }
        }
        crate::crash_at("receiver.before_batch_directory_sync");
        sync_batch_directories(&directories, sync.directory_workers)?;
        crate::crash_at("receiver.after_batch_directory_sync");
        self.verify_batch_parents(&directories)?;
        let generation = evidence
            .map(|evidence| self.advance_receipts(evidence.scope, evidence.proofs))
            .transpose()?;
        if let Some((key, descriptor)) = descriptor {
            let displaced = descriptors
                .iter()
                .any(|record| record.application.before.is_some());
            if displaced && self.history.is_some() {
                self.handoff(&descriptor)?;
                sync_dir(&self.state)?;
                self.queue_ready(&descriptor.replace(".pending", ".ready"))?;
                return Ok(generation);
            }
            for record in descriptors {
                if record.application.before.is_some() {
                    self.state.remove_file(payload_name(key, record.index))?;
                }
            }
            self.state.remove_file(&descriptor)?;
            if displaced {
                sync_dir(&self.state)?;
            }
        }
        Ok(generation)
    }

    pub(crate) fn apply_recorded(
        &self,
        path: &str,
        before: Option<&Entry>,
        after: Option<&Entry>,
        receipt: Option<RecoveryReceipt>,
    ) -> Result<Option<Installed>> {
        self.check_active()?;
        self.verify_root()?;
        if let Some(entry) = before {
            ensure!(
                !self
                    .ignores
                    .excludes(path, matches!(entry, Entry::Directory)),
                "excluded entry {path:?}"
            );
            entry.validate(path)?;
        }
        if let Some(entry) = after {
            ensure!(
                !self
                    .ignores
                    .excludes(path, matches!(entry, Entry::Directory)),
                "excluded entry {path:?}"
            );
            entry.validate(path)?;
        }
        let (dir, name) = self.parent(path, after.is_some())?;
        let entry = optional_entry(&dir, &name, path)?;
        if !self.case_sensitive && entry.is_some() {
            ensure_exact_spelling(&dir, &name)?;
        }
        if entry.as_ref() == after {
            if receipt.is_some() {
                sync_dir(&dir)?;
            }
            return Ok(None);
        }
        ensure!(
            entry.as_ref() == before,
            "destination changed during sync: {path:?}"
        );
        let record = InstallMember {
            index: 0,
            application: Application {
                path: path.into(),
                before: before.cloned(),
                after: after.cloned(),
            },
            receipt,
        };
        match (before, after, record.receipt.is_some()) {
            (None, Some(Entry::Directory), false) => dir.create_dir(&name)?,
            (Some(Entry::Directory), None, false) if self.history.is_none() => {
                // Only remove empty directories. Excluded and concurrently created data
                // must survive even if the remote directory was removed.
                dir.remove_dir(&name)?;
            }
            (None, Some(Entry::Symlink(target)), false) => dir.symlink_contents(target, &name)?,
            (_, Some(after @ (Entry::Directory | Entry::Symlink(_))), _) => {
                let staged = format!("stage-{}", random_id()?);
                match after {
                    Entry::Directory => self.state.create_dir(&staged)?,
                    Entry::Symlink(target) => self.state.symlink_contents(target, &staged)?,
                    _ => unreachable!(),
                }
                let result = self.install_recorded(&dir, &name, record, Some(&staged));
                if self.state.symlink_metadata(&staged).is_ok() {
                    remove_entry(&self.state, &staged)?;
                }
                return result.map(Some);
            }
            (Some(Entry::Directory | Entry::File(_) | Entry::Symlink(_)), None, _) => {
                return self.install_recorded(&dir, &name, record, None).map(Some);
            }
            _ => bail!("cannot apply unsupported filesystem transition at {path:?}"),
        }
        sync_dir(&dir)?;
        Ok(None)
    }
}

#[derive(Clone)]
struct Application {
    path: String,
    before: Option<Entry>,
    after: Option<Entry>,
}

#[derive(Clone)]
pub(crate) struct RecoveryReceipt {
    pub scope: Receipt,
    pub proof: Receipt,
}

pub(crate) struct Installed {
    protected: bool,
    descriptor: String,
    payload: String,
}

pub(crate) struct StagedFile {
    path: String,
    after: Snapshot,
    before: Option<Entry>,
    stage: Stage,
}

impl Workspace {
    fn install_recorded(
        &self,
        dir: &Dir,
        name: &str,
        record: InstallMember,
        staged: Option<&str>,
    ) -> Result<Installed> {
        let state = &self.state;
        let Application {
            path,
            before,
            after,
        } = &record.application;
        if let Some(before) = before {
            ensure!(
                entry_snapshot_named(dir, name, path, !self.case_sensitive)? == *before,
                "destination changed during sync"
            );
        }
        if matches!(before, Some(Entry::Directory)) {
            ensure!(
                dir.open_dir_nofollow(name)?.entries()?.next().is_none(),
                "directory still has contents at {path:?}"
            );
        }
        let key = format!("recovery-{}", random_id()?);
        let payload = payload_name(&key, 0);
        if let Some(staged) = staged {
            state.rename(staged, state, &payload)?;
            crate::crash_at("receiver.before_replacement_record");
        }
        // Publishing the descriptor makes the adjacent payload name durable in the
        // same directory barrier. A crash before this point cannot have exchanged it.
        let descriptor = self.write_install(&key, std::slice::from_ref(&record))?;
        if before.is_none() {
            crate::crash_at("receiver.before_create_rename");
            rename_entry(state, &payload, dir, name, false)?;
            crate::crash_at("receiver.after_create_rename");
        } else if staged.is_some() {
            crate::crash_at("receiver.before_exchange");
            swap(state, &payload, dir, name)?;
            crate::crash_at("receiver.after_exchange");
        } else {
            crate::crash_at("receiver.before_delete_rename");
            rename_entry(dir, name, state, &payload, false)?;
            crate::crash_at("receiver.after_delete_rename");
        }
        sync_install_directories(dir, state)?;

        if let Some(before) = before {
            let displaced = entry_snapshot(state, &payload, path)?;
            let unexpected_children = displaced == Entry::Directory
                && state
                    .open_dir_nofollow(&payload)?
                    .entries()?
                    .next()
                    .is_some();
            if displaced != *before || unexpected_children {
                restore_displaced(state, &payload, dir, name, path, after.as_ref())?;
                state.remove_file(&descriptor)?;
                sync_dir(state)?;
                bail!("destination changed during installation: {path:?}");
            }
        }
        Ok(Installed {
            protected: self.history.is_some() && before.is_some(),
            descriptor,
            payload,
        })
    }

    pub(crate) fn cleanup_installs(
        &self,
        installs: impl IntoIterator<Item = Installed>,
    ) -> Result<()> {
        let mut cleaned = false;
        let mut ready = Vec::new();
        for install in installs {
            if install.protected {
                self.handoff(&install.descriptor)?;
                ready.push(install.descriptor.replace(".pending", ".ready"));
                cleaned = true;
                continue;
            }
            match remove_entry(&self.state, &install.payload) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            self.state.remove_file(install.descriptor)?;
            cleaned = true;
        }
        if cleaned {
            sync_dir(&self.state)?;
            for name in ready {
                self.queue_ready(&name)?;
            }
        }
        Ok(())
    }
}

fn restore_displaced(
    state: &Dir,
    payload: &str,
    dir: &Dir,
    name: &str,
    path: &str,
    installed: Option<&Entry>,
) -> Result<()> {
    let restore = || -> Result<()> {
        if let Some(installed) = installed {
            ensure!(
                entry_snapshot(dir, name, path)? == *installed,
                "live destination changed again"
            );
            swap(state, payload, dir, name)?;
            sync_dir(dir)?;
            sync_dir(state)?;
            ensure!(
                entry_snapshot(state, payload, path)? == *installed,
                "installed entry changed during rollback"
            );
            remove_entry(state, payload)?;
        } else {
            rename_entry(state, payload, dir, name, false)?;
            sync_dir(dir)?;
        }
        sync_dir(state)
    };
    restore().with_context(|| format!("destination changed during installation; inspect .fileroach/{payload} for the displaced version of {path:?}"))
}

fn remove_entry(dir: &Dir, name: impl AsRef<Path>) -> io::Result<()> {
    if dir.symlink_metadata(name.as_ref())?.is_dir() {
        dir.remove_dir(name)?;
    } else {
        dir.remove_file(name)?;
    }
    Ok(())
}

fn swap(from: &Dir, source: &str, to: &Dir, destination: &str) -> Result<()> {
    rename_entry(from, source, to, destination, true)
}

pub(crate) fn rename_entry(
    from: &Dir,
    source: &str,
    to: &Dir,
    destination: &str,
    exchange: bool,
) -> Result<()> {
    use std::{ffi::CString, os::fd::AsRawFd};
    let source = CString::new(source)?;
    let destination = CString::new(destination)?;
    // Both names are single components and both file descriptors are confined.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            from.as_raw_fd(),
            source.as_ptr(),
            to.as_raw_fd(),
            destination.as_ptr(),
            if exchange {
                libc::RENAME_EXCHANGE
            } else {
                libc::RENAME_NOREPLACE
            },
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe {
        libc::renameatx_np(
            from.as_raw_fd(),
            source.as_ptr(),
            to.as_raw_fd(),
            destination.as_ptr(),
            if exchange {
                libc::RENAME_SWAP
            } else {
                libc::RENAME_EXCL
            },
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("atomically move workspace entry");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn has_open_spelling(file: &impl std::os::fd::AsRawFd, name: &str) -> bool {
    use std::{
        ffi::{CStr, OsStr},
        os::unix::ffi::OsStrExt,
    };
    let mut path = [0i8; libc::PATH_MAX as usize];
    // F_GETPATH writes at most PATH_MAX bytes to the supplied buffer.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, path.as_mut_ptr()) };
    if result != 0 {
        return false;
    }
    let bytes = unsafe { CStr::from_ptr(path.as_ptr()) }.to_bytes();
    Path::new(OsStr::from_bytes(bytes)).file_name() == Some(OsStr::new(name))
}

#[cfg(not(target_os = "macos"))]
fn has_open_spelling(_file: &impl std::os::fd::AsRawFd, _name: &str) -> bool {
    false
}

fn has_exact_spelling(dir: &Dir, name: &str) -> Result<bool> {
    for entry in dir.entries()? {
        if entry?.file_name() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_exact_spelling(dir: &Dir, name: &str) -> Result<()> {
    if has_exact_spelling(dir, name)? {
        return Ok(());
    }
    match dir.symlink_metadata(name) {
        Ok(_) => bail!("filesystem spelling collides with {name:?}"),
        Err(error) => Err(error.into()),
    }
}

fn entry_snapshot(dir: &Dir, name: &str, path: &str) -> Result<Entry> {
    entry_snapshot_named(dir, name, path, false)
}

fn optional_entry(dir: &Dir, name: &str, path: &str) -> Result<Option<Entry>> {
    match entry_snapshot(dir, name, path) {
        Ok(entry) => Ok(Some(entry)),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn entry_snapshot_named(dir: &Dir, name: &str, path: &str, check_spelling: bool) -> Result<Entry> {
    let kind = dir.symlink_metadata(name)?.file_type();
    if kind.is_file() {
        let file = open_regular(dir, name)?;
        if check_spelling && !has_open_spelling(&file, name) {
            ensure_exact_spelling(dir, name)?;
        }
        return Ok(Entry::File(snapshot(file)?));
    }
    if check_spelling {
        ensure_exact_spelling(dir, name)?;
    }
    if kind.is_symlink() {
        link_entry(dir, name, path)
    } else if kind.is_dir() {
        Ok(Entry::Directory)
    } else {
        Ok(Entry::Unsupported)
    }
}

fn link_entry(dir: &Dir, name: &str, path: &str) -> Result<Entry> {
    let target = dir.read_link_contents(name)?;
    Ok(match target.to_str() {
        Some(target) if safe_link(path, target) => Entry::Symlink(target.to_owned()),
        _ => Entry::Unsupported,
    })
}

fn safe_link(path: &str, target: &str) -> bool {
    if target.is_empty()
        || target.starts_with('/')
        || target.contains(['\0', '\\'])
        || target.len() > 4096
    {
        return false;
    }
    let mut depth = path.bytes().filter(|byte| *byte == b'/').count();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if depth == 0 => return false,
            ".." => depth -= 1,
            _ => depth += 1,
        }
    }
    true
}

struct TreeScan<'a> {
    ignores: &'a Rules,
    previous: &'a Manifest,
    cache: &'a mut ScanCache,
}

pub(crate) struct SeedScanner {
    root: Dir,
    ignores: Rules,
}

pub(crate) struct SeedScan {
    usage: ManifestUsage,
    manifest: Manifest,
    cache: ScanCache,
}

impl SeedScanner {
    pub fn walk(
        self,
        batch_files: usize,
        file_limit: u64,
        output: std::sync::mpsc::SyncSender<Vec<(String, Snapshot)>>,
    ) -> Result<SeedScan> {
        use crate::protocol::MAX_BATCH_BYTES;

        let mut usage = ManifestUsage::default();
        let mut manifest = Manifest::new();
        let mut cache = ScanCache::default();
        let mut batch = Vec::new();
        let mut bytes = 0;
        TreeScan {
            ignores: &self.ignores,
            previous: &Manifest::new(),
            cache: &mut cache,
        }
        .directory(&self.root, "", &mut |path, entry| {
            usage.add(path, &entry)?;
            if let Entry::File(file) = &entry
                && file.size <= file_limit
            {
                if batch.len() == batch_files || bytes + file.size > MAX_BATCH_BYTES {
                    output
                        .send(std::mem::take(&mut batch))
                        .context("seed sender stopped")?;
                    bytes = 0;
                }
                batch.push((path.to_owned(), file.clone()));
                bytes += file.size;
            }
            manifest.insert(path.to_owned(), entry);
            Ok(())
        })?;
        if !batch.is_empty() {
            output.send(batch).context("seed sender stopped")?;
        }
        Ok(SeedScan {
            manifest,
            cache,
            usage,
        })
    }
}

impl TreeScan<'_> {
    fn directory(
        &mut self,
        dir: &Dir,
        prefix: &str,
        visit: &mut impl FnMut(&str, Entry) -> Result<()>,
    ) -> Result<()> {
        for item in dir.entries()? {
            let item = item?;
            let name = item.file_name();
            let name = name
                .to_str()
                .context("workspace contains a non-UTF-8 name")?;
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            self.entry(dir, name, &path, item.file_type()?, visit)?;
        }
        Ok(())
    }

    fn entry(
        &mut self,
        dir: &Dir,
        name: &str,
        path: &str,
        kind: cap_std::fs::FileType,
        visit: &mut impl FnMut(&str, Entry) -> Result<()>,
    ) -> Result<()> {
        for expected in self
            .ignores
            .spellings(path)
            .iter()
            .filter(|expected| *expected != path)
        {
            let (_, expected_name) = expected.rsplit_once('/').unwrap_or(("", expected));
            if !self.ignores.excludes_entry(expected, true)
                && dir.symlink_metadata(expected_name).is_ok()
                && !has_exact_spelling(dir, expected_name)?
            {
                // Filesystem lookup can alias a different spelling. Only
                // publish the obstruction, keeping the exact-name policy.
                visit(expected, Entry::Unsupported)?;
            }
        }
        if self.ignores.excludes_entry(path, kind.is_dir()) {
            // A private entry at a required parent blocks its descendants.
            // Describe the obstruction without exposing the entry's contents.
            if self.ignores.blocks_traversal(path) {
                visit(path, Entry::Unsupported)?;
            }
            return Ok(());
        }
        ensure!(valid_path(path), "unsupported path {path:?}");
        let value = if kind.is_dir() {
            self.directory(&dir.open_dir_nofollow(name)?, path, visit)
                .with_context(|| format!("scan {path:?}"))?;
            Entry::Directory
        } else if kind.is_file() {
            let previous = match self.previous.get(path) {
                Some(Entry::File(snapshot)) => Some(snapshot),
                _ => None,
            };
            let cached = if let Some(previous) = previous
                && let Some(key) = self.cache.files.get(path)
            {
                let meta = dir.symlink_metadata(name)?;
                (meta.is_file()
                    && meta.len() == previous.size
                    && *key == metadata_fingerprint(&meta))
                .then_some(previous)
            } else {
                None
            };
            let value = if let Some(cached) = cached {
                cached.clone()
            } else {
                #[cfg(feature = "fault-injection")]
                crate::pause_at("before_scan_open")?;
                let file = open_regular(dir, name).with_context(|| format!("open {path:?}"))?;
                self.cache
                    .scan_file(path, file, previous)
                    .with_context(|| format!("scan {path:?}"))?
            };
            Entry::File(value)
        } else if kind.is_symlink() {
            link_entry(dir, name, path)?
        } else {
            Entry::Unsupported
        };
        visit(path, value)
    }
}

fn open_regular(dir: &Dir, name: &str) -> Result<File> {
    let file = dir.open_with(
        name,
        OpenOptions::new()
            .read(true)
            .follow(FollowSymlinks::No)
            .custom_flags(libc::O_NONBLOCK),
    )?;
    ensure!(
        file.metadata()?.is_file(),
        "expected a regular file at {name:?}"
    );
    Ok(file)
}

fn file_version(file: &File) -> Result<FileVersion> {
    let metadata = file.metadata()?;
    Ok(FileVersion {
        size: metadata.len(),
        identity: metadata_fingerprint(&metadata),
    })
}

fn metadata_fingerprint(meta: &cap_std::fs::Metadata) -> Fingerprint {
    Fingerprint {
        device: meta.dev(),
        inode: meta.ino(),
        mtime: meta.mtime(),
        ctime: meta.ctime(),
        mode: meta.mode(),
        mtime_ns: meta.mtime_nsec() as u32,
        ctime_ns: meta.ctime_nsec() as u32,
    }
}

fn executable(mode: u32) -> bool {
    mode & 0o111 != 0
}

fn snapshot(file: File) -> Result<Snapshot> {
    let before = file_version(&file)?;
    Ok(snapshot_and_prefix(file, before, None, false)?.0)
}

// Growth alone cannot distinguish an append from a rewrite. Read exactly
// the announced bytes again, even if the writer keeps extending the file.
fn verify_prefix(file: &mut File, current: FileVersion, expected: &Snapshot) -> Result<bool> {
    // A transient truncation has no bytes with which to prove continuity.
    if expected.size == 0 {
        return Ok(false);
    }
    file.rewind()?;
    let mut hash = Sha256::new();
    let read = io::copy(&mut file.take(expected.size), &mut hash)?;
    file.rewind()?;
    let after = file_version(file)?;
    Ok(read == expected.size
        && ContentId(hash.finalize().into()) == expected.hash
        && after.size >= current.size
        && after.identity.same_file_and_mode(current.identity))
}

fn snapshot_and_prefix(
    mut file: File,
    before: FileVersion,
    prefix: Option<&Snapshot>,
    allow_growth: bool,
) -> Result<(Snapshot, bool)> {
    let mut hasher = Sha256::new();
    let prefix_bytes = prefix.map_or(0, |snapshot| snapshot.size);
    let read_prefix = io::copy(&mut (&mut file).take(prefix_bytes), &mut hasher)?;
    let verified = prefix.is_some_and(|snapshot| {
        read_prefix == snapshot.size && ContentId(hasher.clone().finalize().into()) == snapshot.hash
    });
    let size = read_prefix
        + io::copy(
            &mut (&mut file).take(before.size - read_prefix),
            &mut hasher,
        )?;
    let snapshot = Snapshot {
        size,
        hash: ContentId(hasher.finalize().into()),
        executable: executable(before.identity.mode),
    };
    let after = file_version(&file)?;
    ensure!(
        size == before.size
            && (after == before
                || (allow_growth
                    && after.size > before.size
                    && after.identity.same_file_and_mode(before.identity)
                    && verify_prefix(&mut file, after, &snapshot)?)),
        SourceChanged("file changed while being scanned".into())
    );
    Ok((snapshot, verified))
}

pub(crate) fn valid_path(path: &str) -> bool {
    !path.contains(['\0', '\\'])
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && path.len() <= 4096
}

pub(crate) fn compile_ignores(patterns: &[IgnoreRule]) -> Result<Rules> {
    Rules::compile(patterns, DEFAULT_IGNORES)
}

fn ignored_tree(ignores: &Rules, path: &str) -> bool {
    ignores.excludes(path, true)
}

fn read_state(dir: &Dir, name: &str) -> Result<Option<File>> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(Some(open_regular(dir, name)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn receipt_name(generation: u64) -> String {
    format!("receipt-{generation:016x}")
}

pub(crate) fn unpublished_receipt(proof: &Receipt) -> Receipt {
    let mut digest = Sha256::new();
    digest.update(b"fileroach unpublished operation");
    digest.update(proof);
    digest.finalize().into()
}

pub(crate) fn uncertain_receipt(proof: &Receipt) -> Receipt {
    let mut digest = Sha256::new();
    digest.update(b"fileroach uncertain operation");
    digest.update(proof);
    digest.finalize().into()
}

fn inventory_state(state: &Dir) -> Result<(BTreeSet<u64>, Vec<String>)> {
    let mut leftovers = Vec::new();
    let mut groups = BTreeSet::new();
    for entry in state.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(number) = name.strip_prefix("receipt-") else {
            if name.starts_with("stage-") {
                leftovers.push(name.to_owned());
            } else if name.starts_with("recovery-") || name.starts_with("batch-") {
                // Fail closed for older descriptors and future history handoffs.
                // In particular, never sweep a payload owned by an unknown record.
                let payload = name.strip_suffix(".payload").is_some_and(|key| {
                    key.strip_prefix("recovery-").is_some_and(valid_id)
                        || key
                            .strip_prefix("batch-direct-")
                            .and_then(|s| s.split_once('-'))
                            .is_some_and(|(id, n)| valid_id(id) && n.parse::<u8>().is_ok())
                });
                ensure!(
                    payload || name.ends_with(".pending") || name.ends_with(".ready"),
                    "unrecognized recovery state .fileroach/{name}; preserve it and finish recovery with the matching build"
                );
                leftovers.push(name.to_owned());
            }
            continue;
        };
        let generation = u64::from_str_radix(number, 16).context("invalid receipt group name")?;
        ensure!(
            generation != 0 && name == receipt_name(generation).as_str(),
            "invalid receipt group name"
        );
        ensure!(entry.file_type()?.is_file(), "invalid receipt group file");
        groups.insert(generation);
        ensure!(
            groups.len() <= MAX_RECEIPT_GROUPS,
            "too many receipt groups"
        );
    }
    Ok((groups, leftovers))
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn random_id() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("generate workspace ID: {e}"))?;
    Ok(hex::encode(bytes))
}

pub(crate) struct Incoming {
    activity: Option<crate::ActivityObserver>,
    stage: Stage,
    limit: u64,
    pub bytes: u64,
    digest: Sha256,
    next_space_check: u64,
}

/// Check the filesystem backing an open staging directory or file.
pub fn check_staging_space(directory: &impl AsRawFd, bytes: u64) -> Result<()> {
    if bytes == 0 {
        return Ok(());
    }
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the directory descriptor is open and fstatvfs initializes stats on success.
    let result = unsafe { libc::fstatvfs(directory.as_raw_fd(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(io::Error::last_os_error()).context("check staging filesystem space");
    }
    let stats = unsafe { stats.assume_init() };
    let block_size = u128::from(stats.f_frsize);
    let free = u128::from(stats.f_bavail) * block_size;
    let reserve = (u128::from(stats.f_blocks) * block_size / 100).min(64 * 1024 * 1024);
    ensure!(
        u128::from(bytes) <= free.saturating_sub(reserve),
        "insufficient free space for private staging"
    );
    Ok(())
}

impl Incoming {
    #[cfg(target_os = "linux")]
    fn start_writeback(&self) -> io::Result<()> {
        // The stage owns this open descriptor. A zero length covers the
        // whole file. This is only a hint: seal must still verify and fsync
        // every staged file, including the mode set after this call.
        let fd = self.stage.file.as_raw_fd();
        if unsafe { libc::sync_file_range(fd, 0, 0, libc::SYNC_FILE_RANGE_WRITE) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // Unsupported or blocked by the host. Fall back to normal fsync.
            Some(libc::ENOSYS | libc::EOPNOTSUPP | libc::EPERM | libc::EINTR) => Ok(()),
            _ => Err(error),
        }
    }

    pub fn receive_append(
        &mut self,
        basis_size: u64,
        prefix: File,
        suffix: &mut dyn Read,
    ) -> Result<()> {
        ensure!(self.limit > basis_size, "invalid append length");
        let suffix_size = self.limit - basis_size;
        if self.reflink_prefix(&prefix, basis_size)? {
            check_staging_space(&self.stage.dir, suffix_size)?;
            self.next_space_check = self.bytes + STAGING_SPACE_INTERVAL;
        } else {
            check_staging_space(&self.stage.dir, self.limit)?;
            self.receive(basis_size, &mut prefix.take(basis_size))?;
        }
        self.receive(suffix_size, suffix)
    }

    #[cfg(target_os = "linux")]
    fn reflink_prefix(&mut self, prefix: &File, size: u64) -> Result<bool> {
        use std::os::fd::AsRawFd;
        let destination = &mut self.stage.file;
        // The source is a confined regular file. The destination is a private, empty stage.
        let result =
            unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, prefix.as_raw_fd()) };
        if result < 0 {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::EXDEV | libc::ENOSYS)
            ) {
                destination.set_len(0)?;
                return Ok(false);
            }
            return Err(error).context("clone append prefix");
        }
        ensure!(
            destination.metadata()?.len() == size,
            "append basis changed size"
        );
        let bytes = io::copy(&mut (&mut *destination).take(size), &mut self.digest)?;
        ensure!(bytes == size, "incomplete cloned append prefix");
        self.bytes = bytes;
        Ok(true)
    }

    #[cfg(not(target_os = "linux"))]
    fn reflink_prefix(&mut self, _prefix: &File, _size: u64) -> Result<bool> {
        Ok(false)
    }

    fn seal(
        self,
        path: &str,
        expected: &Snapshot,
        recorded: bool,
        sync_file: bool,
    ) -> Result<Stage> {
        let actual = ContentId(self.digest.finalize().into());
        ensure!(
            self.bytes == expected.size && actual == expected.hash,
            "source changed during sync: {path:?}"
        );
        self.stage
            .file
            .set_permissions(Permissions::from_mode(if expected.executable {
                0o700
            } else {
                0o600
            }))?;
        #[cfg(target_os = "macos")]
        if !sync_file || (recorded && apfs::is_apfs(&self.stage.dir)) {
            // A recorded install uses the descriptor's full flush. An APFS
            // create batch without receipts uses sync_seed_data instead.
            // Both must finish before publication.
            apfs::sync_to_device(&self.stage.file)?;
            return Ok(self.stage);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = recorded;
        if sync_file {
            self.stage.file.sync_all()?;
        }
        Ok(self.stage)
    }

    pub fn seal_file(
        self,
        path: String,
        after: Snapshot,
        before: Option<Entry>,
        has_receipt: bool,
        sync_file: bool,
    ) -> Result<StagedFile> {
        let stage = self.seal(&path, &after, before.is_some() || has_receipt, sync_file)?;
        Ok(StagedFile {
            path,
            after,
            before,
            stage,
        })
    }

    pub fn receive(&mut self, mut length: u64, reader: &mut dyn Read) -> Result<()> {
        ensure!(
            self.bytes
                .checked_add(length)
                .is_some_and(|end| end <= self.limit),
            "data exceeds staged file size"
        );
        let mut buffer = [0; 64 * 1024];
        while length > 0 {
            if self.bytes >= self.next_space_check {
                check_staging_space(
                    &self.stage.dir,
                    (self.limit - self.bytes).min(STAGING_SPACE_INTERVAL),
                )?;
                self.next_space_check += STAGING_SPACE_INTERVAL;
            }
            let size = length.min(buffer.len() as u64) as usize;
            reader.read_exact(&mut buffer[..size])?;
            self.stage.file.write_all(&buffer[..size])?;
            self.digest.update(&buffer[..size]);
            self.bytes += size as u64;
            if let Some(observer) = &self.activity {
                observer(
                    "transferring",
                    0,
                    size as u64,
                    Some(self.limit.saturating_sub(self.bytes)),
                );
            }
            length -= size as u64;
            if self.bytes < self.limit {
                crate::crash_at("receiver.during_transfer");
            }
        }
        Ok(())
    }
}

struct Stage {
    dir: Arc<Dir>,
    name: String,
    file: File,
    cleanup: bool,
}

impl Stage {
    fn new(dir: &Arc<Dir>) -> Result<Self> {
        Self::named(dir, format!("stage-{}", random_id()?))
    }

    fn named(dir: &Arc<Dir>, name: String) -> Result<Self> {
        let file = dir.open_with(
            &name,
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600),
        )?;
        Ok(Self {
            dir: Arc::clone(dir),
            name,
            file,
            cleanup: true,
        })
    }

    fn publish(mut self, name: &str) -> io::Result<()> {
        #[cfg(feature = "fault-injection")]
        if name.starts_with("receipt-") {
            crate::crash_at("receiver.before_receipt_rename");
        }
        self.dir.rename(&self.name, &self.dir, name)?;
        self.cleanup = false;
        #[cfg(feature = "fault-injection")]
        if name.starts_with("receipt-") {
            crate::crash_at("receiver.after_receipt_rename");
        }
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

fn ensure_git_ignore(state: &Dir) -> Result<()> {
    const NAME: &str = ".gitignore";
    // Serialize initialization without creating any other files Git could stage.
    let directory = state.open(".")?.into_std();
    directory.lock()?;
    #[cfg(feature = "fault-injection")]
    if state
        .symlink_metadata(NAME)
        .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    {
        crate::pause_at("before_git_ignore_install")?;
    }
    match state.open_with(
        NAME,
        OpenOptions::new().write(true).create_new(true).mode(0o600),
    ) {
        Ok(mut file) => {
            file.write_all(b"*")?;
            file.sync_all()?;
            sync_dir(state)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // An interrupted first write can leave our empty private marker
            // before any other state is created. Preserve custom ignore files.
            if state
                .symlink_metadata("lock")
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
                && let Ok(mut file) = state.open_with(
                    NAME,
                    OpenOptions::new()
                        .append(true)
                        .follow(FollowSymlinks::No)
                        .custom_flags(libc::O_NONBLOCK),
                )
                && file
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == 0 && m.mode() & 0o777 == 0o600)
            {
                file.write_all(b"*")?;
                file.sync_all()?;
                return sync_dir(state);
            }
            let mut bytes = Vec::new();
            let readable = open_regular(state, NAME)
                .and_then(|file| Ok(file.take(4).read_to_end(&mut bytes)?));
            if readable.is_err() || !matches!(bytes.as_slice(), b"*" | b"*\n" | b"*\r\n") {
                eprintln!(
                    "fileroach: preserved custom .fileroach/.gitignore; check Git staging exclusions"
                );
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn atomic_write(
    dir: &Arc<Dir>,
    name: &str,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    let mut stage = Stage::new(dir)?;
    write(&mut stage.file)?;
    #[cfg(target_os = "macos")]
    if apfs::is_apfs(dir) {
        apfs::order_before_rename(&stage.file)?;
        stage.publish(name)?;
        return Ok(apfs::flush_directory(dir)?);
    }
    stage.file.sync_all()?;
    stage.publish(name)?;
    sync_dir(dir)
}

pub(crate) fn sync_dir(dir: &Dir) -> Result<()> {
    #[cfg(target_os = "macos")]
    if apfs::is_apfs(dir) {
        return Ok(apfs::flush_directory(dir)?);
    }
    dir.open(".")?.sync_all()?;
    Ok(())
}

fn sync_install_directories(dir: &Dir, state: &Dir) -> Result<()> {
    #[cfg(target_os = "macos")]
    if apfs::sync_directories(&[dir, state])? {
        return Ok(());
    }
    sync_dir(dir)?;
    sync_dir(state)
}

#[cfg(target_os = "linux")]
enum SeedDataBarrier {
    Files,
    DedicatedVolume,
    Btrfs,
}

#[cfg(target_os = "linux")]
fn seed_data_barrier(path: &Path, root: &Dir, state: &Dir) -> SeedDataBarrier {
    use std::{mem::MaybeUninit, os::fd::AsRawFd};
    let (Some(parent), Ok(root_metadata), Ok(state_metadata)) =
        (path.parent(), root.dir_metadata(), state.dir_metadata())
    else {
        return SeedDataBarrier::Files;
    };
    if root_metadata.dev() != state_metadata.dev() {
        return SeedDataBarrier::Files;
    }
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    // fstatfs initializes info on success.
    if unsafe { libc::fstatfs(root.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return SeedDataBarrier::Files;
    }
    match unsafe { info.assume_init() }.f_type {
        0x9123_683e => SeedDataBarrier::Btrfs,
        // Linux uses the same magic for ext2/3/4. Group their writes only on
        // a dedicated filesystem, which excludes same-device bind mounts.
        0xef53
            if std::fs::metadata(parent)
                .is_ok_and(|parent| root_metadata.dev() != parent.dev()) =>
        {
            SeedDataBarrier::DedicatedVolume
        }
        _ => SeedDataBarrier::Files,
    }
}

fn sync_batch_directories(directories: &BTreeMap<String, Dir>, workers: usize) -> Result<()> {
    if directories.len() < 2 {
        return directories.values().try_for_each(sync_dir);
    }
    let directories: Vec<_> = directories.values().collect();
    #[cfg(target_os = "macos")]
    if apfs::sync_directories(&directories)? {
        return Ok(());
    }
    if workers == 1 {
        return directories.into_iter().try_for_each(sync_dir);
    }
    std::thread::scope(|scope| -> Result<()> {
        let mut barriers = Vec::new();
        for group in directories.chunks(directories.len().div_ceil(workers)) {
            barriers.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                group.iter().try_for_each(|dir| sync_dir(dir))
            })?);
        }
        for barrier in barriers {
            barrier
                .join()
                .map_err(|_| anyhow::anyhow!("directory sync worker panicked"))??;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::DirBuilderExt as _;

    #[cfg(target_os = "macos")]
    #[test]
    fn only_unrecorded_create_batches_use_the_apfs_data_flush() -> Result<()> {
        let root = tempfile::tempdir()?;
        let ws = Workspace::open(root.path(), &[])?;
        let file = Snapshot {
            size: 0,
            hash: ContentId(Sha256::digest([]).into()),
            executable: false,
        };
        let stages = [
            ws.stage_incoming_as(&file, None)?,
            ws.stage_incoming_as(&file, None)?,
        ];
        for replacing in [false, true] {
            for receipts in [false, true] {
                let sync = ws.prepare_batch_sync(stages.iter(), replacing, receipts, false)?;
                assert_eq!(
                    sync.group_seed_data,
                    !replacing && !receipts && apfs::is_apfs(&ws.state)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn scan_limits_include_paths_and_symlink_targets_and_allow_replacement() -> Result<()> {
        let mut limit = ManifestUsage {
            entries: crate::protocol::MAX_MANIFEST_ENTRIES - 1,
            bytes: crate::protocol::MAX_MANIFEST_BYTES
                - crate::protocol::manifest_entry_bytes(1, None),
        };
        limit.add("a", &Entry::Directory)?;
        let current = Manifest::from([("a".into(), Entry::Directory)]);
        let replacement = Patch::from([("a".into(), None), ("b".into(), Some(Entry::Directory))]);
        limit.updated(&current, &replacement)?;
        let link = Patch::from([("a".into(), Some(Entry::Symlink("target".into())))]);
        assert!(limit.updated(&current, &link).is_err());
        limit.bytes = 0;
        assert!(limit.add("b", &Entry::Directory).is_err());
        Ok(())
    }

    #[test]
    fn incremental_scan_cannot_bypass_the_budget_or_lose_an_edit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("old"), b"existing")?;
        let mut ws = Workspace::open(dir.path(), &[])?;
        ws.refresh(true, false)?;
        let usage = ws.usage;
        assert_eq!(usage.entries, 1);
        ws.usage.entries = crate::protocol::MAX_MANIFEST_ENTRIES;
        fs::write(dir.path().join("new"), b"added")?;
        ws.recheck_sources(&BTreeSet::from(["new".into()]));
        assert!(ws.refresh(false, true).is_err());
        assert!(!ws.manifest.contains_key("new"));
        ws.usage = usage;
        assert!(ws.refresh(false, true)?.contains_key("new"));
        fs::remove_file(dir.path().join("old"))?;
        ws.refresh(true, false)?;
        assert_eq!(ws.usage.entries, 1);
        assert_eq!(ws.usage.bytes, usage.bytes);
        Ok(())
    }

    #[test]
    fn a_replaced_root_fails_closed_and_a_restored_root_rescans() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("project");
        let moved = parent.path().join("moved");
        fs::create_dir(&root)?;
        let mut workspace = Workspace::open(&root, &[])?;
        workspace.refresh(true, true)?;
        fs::rename(&root, &moved)?;
        fs::create_dir(&root)?;
        fs::write(root.join("foreign"), b"wrong root")?;
        let error = workspace.refresh(false, true).unwrap_err();
        assert!(error.to_string().contains("workspace root was replaced"));
        assert!(workspace.last_verified.is_none());
        fs::write(moved.join("local"), b"during move")?;
        fs::rename(&root, parent.path().join("other"))?;
        fs::rename(moved, root)?;
        let changes = workspace.refresh(false, true)?;
        assert!(changes.contains_key("local"));
        assert!(!workspace.manifest.contains_key("foreign"));
        Ok(())
    }

    #[test]
    fn rejects_id_only_markers_and_trailing_generation_data() -> Result<()> {
        let root = tempfile::tempdir()?;
        let state = root.path().join(STATE_DIR);
        fs::DirBuilder::new().mode(0o700).create(&state)?;
        fs::write(state.join("replica"), "ab".repeat(16))?;
        assert!(Workspace::open(root.path(), &[]).is_err());
        fs::remove_file(state.join("replica"))?;
        let workspace = Workspace::open(root.path(), &[])?;
        fs::write(state.join("generation"), [0; 40])?;
        assert!(workspace.generation().is_err());
        Ok(())
    }

    #[test]
    fn selected_roots_respect_exclusions() {
        let root = tempfile::tempdir().unwrap();
        let base = root.path();
        for excluded in ["nested/.fileroach/staging", "private/reports"] {
            let target = base.join(excluded);
            fs::create_dir_all(&target).unwrap();
            let error = Workspace::open_beneath(base, Some(excluded), &["private".into()])
                .err()
                .unwrap();
            assert!(error.to_string().contains("root path is excluded"));
            assert!(!target.join(STATE_DIR).exists());
        }
    }

    #[test]
    fn workspace_refuses_state_writable_by_other_users() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join(STATE_DIR);
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o772)).unwrap();
        let error = Workspace::open(root.path(), &[]).err().unwrap();
        assert!(error.to_string().contains("protected from other writers"));
        assert!(!state.join("lock").exists());
    }

    #[test]
    fn full_verification_reports_changes_and_removes_stale_fingerprints() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("removed-dir")).unwrap();
        fs::write(root.path().join("removed-dir/file"), "old child").unwrap();
        fs::write(root.path().join("delete"), "old").unwrap();
        fs::write(root.path().join("keep"), "keep").unwrap();
        let mut workspace = Workspace::open(root.path(), &[]).unwrap();
        workspace.refresh(true, false).unwrap();
        fs::remove_dir_all(root.path().join("removed-dir")).unwrap();
        fs::remove_file(root.path().join("delete")).unwrap();
        fs::write(root.path().join("add"), "new").unwrap();
        fs::write(root.path().join("keep"), "modified").unwrap();
        assert_eq!(
            workspace.refresh(true, true).unwrap(),
            BTreeMap::from([
                ("add".into(), workspace.manifest.get("add").cloned()),
                ("delete".into(), None),
                ("keep".into(), workspace.manifest.get("keep").cloned()),
                ("removed-dir".into(), None),
                ("removed-dir/file".into(), None),
            ])
        );
        assert!(!workspace.cache.files.contains_key("delete"));
        assert!(workspace.refresh(true, true).unwrap().is_empty());
    }

    #[test]
    fn growth_only_relaxes_verified_outgoing_reads() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("log");
        fs::write(&path, b"first")?;
        let mut workspace = Workspace::open(temp.path(), &[])?;
        workspace.refresh(true, false)?;
        let Entry::File(expected) = &workspace.manifest["log"] else {
            panic!("expected a regular file")
        };
        let open = || open_regular(&workspace.root, "log");
        let before = file_version(&open()?)?;
        fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"second")?;
        // Simulate growth between the scanner's first stat and its read.
        assert_eq!(
            snapshot_and_prefix(open()?, before, None, true)?.0,
            *expected
        );
        assert!(snapshot_and_prefix(open()?, before, None, false).is_err());
        assert!(workspace.open_file("log", expected).is_err());
        let source = workspace.open_source("log", expected)?;
        let mut bytes = Vec::new();
        source.take(expected.size).read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"first");

        for changed in [b"other longer data".as_slice(), b"short", b"fir"] {
            fs::write(&path, changed)?;
            assert!(workspace.open_source("log", expected).is_err());
        }
        let replacement = temp.path().join("replacement");
        fs::write(&replacement, b"first on another inode")?;
        fs::rename(replacement, &path)?;
        assert!(workspace.open_source("log", expected).is_err());
        Ok(())
    }

    #[test]
    fn append_proof_matches_the_scanned_file_and_previous_digest() {
        check_append_proof(10 * 1024, Content::Whole);
        check_append_proof(delta::THRESHOLD as usize, Content::Delta);
    }

    fn check_append_proof(basis_bytes: usize, fallback: Content) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("log");
        fs::write(&path, vec![b'a'; basis_bytes]).unwrap();
        let mut workspace = Workspace::open(temp.path(), &[]).unwrap();
        workspace.refresh(true, false).unwrap();
        let Entry::File(before) = workspace.manifest["log"].clone() else {
            panic!("expected file")
        };
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"append")
            .unwrap();
        workspace.refresh(true, false).unwrap();
        let Entry::File(after) = workspace.manifest["log"].clone() else {
            panic!("expected file")
        };
        let mut source = workspace.open_file("log", &after).unwrap();
        assert_eq!(
            workspace
                .choose_content("log", &mut source, &after, Some(&before))
                .unwrap(),
            Content::Append
        );
        let mut suffix = Vec::new();
        source.read_to_end(&mut suffix).unwrap();
        assert_eq!(suffix, b"append");

        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .write_all(b"rewrite")
            .unwrap();
        assert!(workspace.open_file("log", &after).is_err());
        let mut source = open_regular(&workspace.root, "log").unwrap();
        assert_eq!(
            workspace
                .choose_content("log", &mut source, &after, Some(&before))
                .unwrap(),
            fallback
        );
    }

    #[test]
    fn installed_file_survives_recovery_before_old_entry_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("file"), b"before").unwrap();
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        let before = entry_snapshot(&workspace.root, "file", "file").unwrap();
        let key = format!("recovery-{}", random_id().unwrap());
        let payload = payload_name(&key, 0);
        let stage = payload.as_str();
        workspace.state.write(stage, b"after").unwrap();
        let after = entry_snapshot(&workspace.state, stage, "file").unwrap();
        let record = Application {
            path: "file".into(),
            before: Some(before),
            after: Some(after),
        };
        let descriptor = workspace
            .write_install(
                &key,
                &[InstallMember {
                    index: 0,
                    application: record,
                    receipt: None,
                }],
            )
            .unwrap();
        swap(&workspace.state, stage, &workspace.root, "file").unwrap();
        drop(workspace);
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        assert_eq!(fs::read(temp.path().join("file")).unwrap(), b"after");
        assert!(!workspace.state.exists(stage));
        assert!(!workspace.state.exists(descriptor));
    }

    #[test]
    fn a_displaced_edit_is_restored_only_when_the_installed_version_is_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        workspace.root.write("file", b"installed").unwrap();
        let installed = entry_snapshot(&workspace.root, "file", "file").unwrap();
        workspace
            .state
            .write("payload", b"concurrent edit")
            .unwrap();

        workspace.root.write("file", b"newer edit").unwrap();
        assert!(
            restore_displaced(
                &workspace.state,
                "payload",
                &workspace.root,
                "file",
                "file",
                Some(&installed),
            )
            .is_err()
        );
        assert_eq!(workspace.root.read("file").unwrap(), b"newer edit");
        assert_eq!(workspace.state.read("payload").unwrap(), b"concurrent edit");

        workspace.root.write("file", b"installed").unwrap();
        restore_displaced(
            &workspace.state,
            "payload",
            &workspace.root,
            "file",
            "file",
            Some(&installed),
        )
        .unwrap();
        assert_eq!(workspace.root.read("file").unwrap(), b"concurrent edit");
        assert!(!workspace.state.exists("payload"));

        workspace.state.create_dir("payload").unwrap();
        workspace
            .state
            .write("payload/child", b"concurrent creation")
            .unwrap();
        restore_displaced(
            &workspace.state,
            "payload",
            &workspace.root,
            "directory",
            "directory",
            None,
        )
        .unwrap();
        assert_eq!(
            workspace.root.read("directory/child").unwrap(),
            b"concurrent creation"
        );
    }

    #[test]
    fn receipt_compaction_preserves_the_replica_generation() {
        let root = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(root.path(), &[]).unwrap();
        let scope = [7; 32];
        for number in 0..RECEIPT_COMPACT_GROUPS {
            workspace
                .advance_receipts(&scope, &[[number as u8; 32]])
                .unwrap();
        }
        let generation = workspace.generation().unwrap();
        assert_eq!(
            workspace.receipt_page(&scope, 0).unwrap().0.len(),
            RECEIPT_COMPACT_GROUPS
        );
        assert!(workspace.receipt_page(&[8; 32], 0).unwrap().0.is_empty());
        workspace.compact_receipts(generation).unwrap();
        drop(workspace);

        let reopened = Workspace::open(root.path(), &[]).unwrap();
        assert!(reopened.receipt_page(&scope, 0).unwrap().0.is_empty());
        assert_eq!(reopened.generation().unwrap(), generation);
        assert_eq!(
            reopened.advance_receipts(&scope, &[[9; 32]]).unwrap(),
            generation + 1
        );
    }

    #[test]
    fn partially_exchanged_batch_recovers_without_reverting_installed_files() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        let mut records = Vec::new();
        let key = format!("batch-direct-{}", random_id().unwrap());
        for (index, path) in ["first", "second"].into_iter().enumerate() {
            workspace.root.write(path, b"before").unwrap();
            let payload = payload_name(&key, index);
            workspace.state.write(&payload, b"after").unwrap();
            records.push(InstallMember {
                index,
                receipt: None,
                application: Application {
                    path: path.to_owned(),
                    before: Some(entry_snapshot(&workspace.root, path, path).unwrap()),
                    after: Some(entry_snapshot(&workspace.state, &payload, path).unwrap()),
                },
            });
        }
        let descriptor = workspace.write_install(&key, &records).unwrap();
        swap(
            &workspace.state,
            &payload_name(&key, 0),
            &workspace.root,
            "first",
        )
        .unwrap();
        drop(workspace);

        let workspace = Workspace::open(temp.path(), &[]).unwrap();
        assert_eq!(workspace.root.read("first").unwrap(), b"after");
        assert_eq!(workspace.root.read("second").unwrap(), b"before");
        for record in records {
            assert!(!workspace.state.exists(payload_name(&key, record.index)));
        }
        assert!(!workspace.state.exists(descriptor));
    }

    #[test]
    fn copied_replica_marker_does_not_establish_continuity() {
        let old = tempfile::tempdir().unwrap();
        let new = tempfile::tempdir().unwrap();
        let first = Workspace::open(old.path(), &[]).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(new.path().join(STATE_DIR))
            .unwrap();
        fs::copy(
            old.path().join(".fileroach/replica"),
            new.path().join(".fileroach/replica"),
        )
        .unwrap();
        let replacement = Workspace::open(new.path(), &[]).unwrap();
        assert_ne!(first.id, replacement.id);
    }

    #[test]
    fn path_checks_reject_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("outside"), b"private").unwrap();
        std::os::unix::fs::symlink(temp.path(), root.path().join("linked")).unwrap();
        assert!(Workspace::open_beneath(root.path(), Some("linked"), &[]).is_err());
        let workspace = Workspace::open(root.path(), &[]).unwrap();
        assert!(workspace.check_path("../outside").is_err());
        assert!(workspace.check_path("/outside").is_err());
        assert!(workspace.check_path(".fileroach/replica").is_err());
        assert!(
            workspace
                .apply_recorded("linked/outside", None, Some(&Entry::Directory), None)
                .is_err()
        );
        assert_eq!(fs::read(temp.path().join("outside")).unwrap(), b"private");
        assert!(!safe_link("x/link", "../../outside"));
    }
}
