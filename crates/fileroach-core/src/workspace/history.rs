//! Local retention is deliberately independent of the peer-bound sync journal.
use super::*;
use crate::observer;
use crate::record::{decode_entry, encode_entry, get_entry, put_entry};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde_json::{Value, json};
use std::sync::atomic::AtomicU64;
use std::time::{SystemTime, UNIX_EPOCH};

mod restore;

// The two orderings allow both chronological paging and path predecessor seeks.
const SMALL: TableDefinition<&str, &[u8]> = TableDefinition::new("small");
const INLINE: u64 = 64 * 1024;
const SMALL_BATCH: usize = 256;
const EVENTS: TableDefinition<(u64, &str), &[u8]> = TableDefinition::new("changes");
const BY_PATH: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("path_events");
const VERSIONS: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("versions");
const HEAD: TableDefinition<&str, &[u8]> = TableDefinition::new("head");
const TIMES: TableDefinition<u64, u64> = TableDefinition::new("revisions");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
// An indexed install may precede our next observation by a restart.
const UNOBSERVED: TableDefinition<&str, &[u8]> = TableDefinition::new("unobserved");
const INDEXED: TableDefinition<u64, u64> = TableDefinition::new("indexed");
const GUARDS: TableDefinition<&str, &[u8]> = TableDefinition::new("restored");
const DAY: u64 = 86_400_000;
const MAX_READY: usize = 4096;

// Hand the exact small-file bytes verified by a history scan to the archive.
// Bound both bytes and entries. Beyond either limit capture reopens the file
// and checks its digest as usual. Never trust this buffer for install coverage.
#[derive(Default)]
pub(super) struct ScanBuffer {
    files: HashMap<ContentId, Vec<u8>>,
    bytes: usize,
}

impl ScanBuffer {
    pub(super) fn can_fit(&self, size: u64) -> bool {
        size <= INLINE && self.files.len() < 1024 && self.bytes + size as usize <= 8 * 1024 * 1024
    }

    pub(super) fn read(&mut self, mut file: File, version: FileVersion) -> Result<Snapshot> {
        let mut bytes = vec![0; version.size as usize];
        file.read_exact(&mut bytes)?;
        ensure!(
            file_version(&file)? == version,
            "file changed while being scanned"
        );
        let hash = ContentId(Sha256::digest(&bytes).into());
        if let std::collections::hash_map::Entry::Vacant(entry) = self.files.entry(hash) {
            self.bytes += bytes.len();
            entry.insert(bytes);
        }
        Ok(Snapshot {
            size: version.size,
            hash,
            executable: executable(version.identity.mode),
        })
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default)]
struct Pending {
    active: BTreeMap<String, u64>,
    ready: BTreeMap<u64, String>,
    guards: BTreeMap<String, Option<Entry>>,
    editing: bool,
}

pub(super) struct Archive {
    dir: Arc<Dir>,
    db: Database,
    next: AtomicU64,
    pending: Mutex<Pending>,
    publishing: Mutex<bool>,
    small: Mutex<BTreeMap<String, Vec<u8>>>,
}

fn object_name(file: &Snapshot) -> String {
    hex::encode(file.hash.0)
}

impl Archive {
    pub(super) fn open(state: &Dir, id: &str, cache_bytes: usize) -> Result<Self> {
        match state.create_dir_with("history", DirBuilder::new().mode(0o700)) {
            Ok(()) => sync_dir(state)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        let dir = Arc::new(state.open_dir_nofollow("history")?);
        let meta = dir.dir_metadata()?;
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "history directory must be private"
        );
        let header = format!("FRH1 {id}");
        match read_state(&dir, "lineage")? {
            Some(mut f) => {
                let mut actual = String::new();
                (&mut f).take(128).read_to_string(&mut actual)?;
                ensure!(
                    actual == header,
                    "history belongs to a different replica or format"
                );
            }
            None => {
                ensure!(dir.entries()?.next().is_none(), "history lineage missing");
                atomic_write(&dir, "lineage", |f| Ok(f.write_all(header.as_bytes())?))?;
            }
        }
        let file = dir.open_with(
            "index",
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o600)
                .follow(FollowSymlinks::No),
        )?;
        ensure!(
            file.metadata()?.is_file() && file.metadata()?.nlink() == 1,
            "invalid history database"
        );
        let db = crate::journal::open_database(file.into_std(), cache_bytes)?;
        if db.begin_read()?.list_tables()?.next().is_none() {
            let tx = db.begin_write()?;
            tx.open_table(SMALL)?;
            tx.open_table(EVENTS)?;
            tx.open_table(BY_PATH)?;
            tx.open_table(VERSIONS)?;
            tx.open_table(HEAD)?;
            tx.open_table(TIMES)?;
            tx.open_table(META)?;
            tx.open_table(GUARDS)?;
            tx.open_table(UNOBSERVED)?;
            tx.open_table(INDEXED)?;
            tx.commit()?;
            sync_dir(&dir)?;
        }
        let tx = db.begin_read()?;
        let last = tx.open_table(META)?.get("last")?.map_or(0, |v| v.value());
        let mut pending = Pending::default();
        for row in tx.open_table(GUARDS)?.iter()? {
            let (path, bytes) = row?;
            pending.guards.insert(
                path.value().to_owned(),
                get_entry(path.value(), &mut bytes.value())?,
            );
        }
        drop(tx);
        Ok(Self {
            db,
            dir,
            next: AtomicU64::new(last + 1),
            publishing: Mutex::new(false),
            small: Mutex::default(),
            pending: Mutex::new(pending),
        })
    }

    pub(super) fn ready_payloads(&self, ws: &Workspace, owned: &mut HashSet<String>) -> Result<()> {
        for name in self.pending.lock().unwrap().ready.values() {
            let record = ws.ready_record(name)?;
            for member in record.members {
                owned.insert(payload_name(name.trim_end_matches(".ready"), member.index));
            }
        }
        Ok(())
    }

    fn sequence(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn available(&self, version: &Snapshot) -> Result<bool> {
        let name = object_name(version);
        if version.size <= INLINE {
            let tx = self.db.begin_read()?;
            if let Some(value) = tx.open_table(SMALL)?.get(name.as_str())? {
                ensure!(
                    value.value().len() as u64 == version.size,
                    "invalid retained object length"
                );
                return Ok(true);
            }
            return Ok(false);
        }
        if let Some(file) = read_state(&self.dir, &name)? {
            ensure!(
                file.metadata()?.len() == version.size,
                "damaged history object"
            );
            return Ok(true);
        }
        Ok(false)
    }

    fn capture(
        &self,
        ws: &Workspace,
        path: &str,
        entry: &Entry,
        scanned: Option<&mut ScanBuffer>,
    ) -> Result<()> {
        let Entry::File(version) = entry else {
            return entry.validate(path);
        };
        let name = object_name(version);
        if self.available(version)? {
            return Ok(());
        }
        if version.size <= INLINE {
            let bytes = if let Some(bytes) = scanned.and_then(|b| b.files.remove(&version.hash)) {
                bytes
            } else {
                let mut bytes = Vec::with_capacity(version.size as usize);
                ws.open_file(path, version)?
                    .take(version.size + 1)
                    .read_to_end(&mut bytes)?;
                ensure!(
                    bytes.len() as u64 == version.size
                        && ContentId(Sha256::digest(&bytes).into()) == version.hash,
                    "changed during capture: {path:?}"
                );
                bytes
            };
            let count = {
                let mut staged = self.small.lock().unwrap();
                staged.insert(name, bytes);
                staged.len()
            };
            if count >= SMALL_BATCH {
                self.seal()?;
            }
            return Ok(());
        }
        let mut source = ws.open_file(path, version)?;
        let mut stage = Stage::new(&self.dir)?;
        if !clone_into(&source, &mut stage)? {
            check_staging_space(&self.dir, version.size)?;
            let mut hash = Sha256::new();
            let mut left = version.size;
            let mut buf = [0; 65536];
            while left > 0 {
                let n = source.read(&mut buf[..left.min(65536) as usize])?;
                ensure!(n > 0, "file shrank during capture");
                hash.update(&buf[..n]);
                stage.file.write_all(&buf[..n])?;
                left -= n as u64;
            }
            ensure!(
                ContentId(hash.finalize().into()) == version.hash,
                "changed during capture: {path:?}"
            );
        } else {
            ensure!(
                snapshot(open_regular(&self.dir, &stage.name)?)?.hash == version.hash,
                "changed during clone: {path:?}"
            );
        }
        stage.file.set_permissions(Permissions::from_mode(0o400))?;
        #[cfg(target_os = "macos")]
        apfs::sync_to_device(&stage.file)?;
        #[cfg(target_os = "linux")]
        stage.file.sync_all()?;
        let mut publishing = self.publishing.lock().unwrap();
        match rename_entry(&self.dir, &stage.name, &self.dir, &name, false) {
            Ok(()) => {
                stage.cleanup = false;
                *publishing = true;
            }
            Err(e)
                if e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::AlreadyExists) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }

    fn seal(&self) -> Result<()> {
        let mut staged = self.small.lock().unwrap();
        if !staged.is_empty() {
            check_staging_space(
                &self.dir,
                staged.values().map(|bytes| bytes.len() as u64).sum::<u64>() + 65536,
            )?;
            let tx = self.db.begin_write()?;
            {
                let mut table = tx.open_table(SMALL)?;
                for (name, bytes) in staged.iter() {
                    table.insert(name.as_str(), bytes.as_slice())?;
                }
            }
            tx.commit()?;
            staged.clear();
            crate::crash_at("history.object_durable");
        }
        drop(staged);
        self.seal_files()
    }

    fn seal_files(&self) -> Result<()> {
        let mut publishing = self.publishing.lock().unwrap();
        if *publishing {
            sync_dir(&self.dir)?;
            *publishing = false;
            crate::crash_at("history.object_durable");
        }
        Ok(())
    }
}

// Clone into a private, fresh inode. An open writer to the source cannot modify it.
fn clone_into(source: &File, stage: &mut Stage) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        // Both descriptors stay open for the duration of the ioctl.
        if unsafe { libc::ioctl(stage.file.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
            return Ok(true);
        }
        stage.file.set_len(0)?;
    }
    #[cfg(target_os = "macos")]
    if apfs::is_apfs(&stage.dir) {
        let name = std::ffi::CString::new(stage.name.as_bytes())?;
        stage.dir.remove_file(&stage.name)?;
        // fclonefileat creates the destination exclusively, relative to our private directory.
        let cloned = unsafe {
            libc::fclonefileat(source.as_raw_fd(), stage.dir.as_raw_fd(), name.as_ptr(), 0)
        } == 0;
        if cloned {
            stage.file = open_regular(&stage.dir, &stage.name)?;
            return Ok(true);
        }
        stage.cleanup = false;
        *stage = Stage::new(&stage.dir)?;
    }
    Ok(false)
}

impl Workspace {
    pub(super) fn protect_install(
        &self,
        key: &str,
        members: &[InstallMember],
    ) -> Result<Option<install::Stamp>> {
        let Some(archive) = &self.history else {
            return Ok(None);
        };
        let sequence;
        let destructive = members.iter().any(|m| m.application.before.is_some());
        {
            let mut pending = archive.pending.lock().unwrap();
            if !self.restoring {
                ensure!(!pending.editing, "local restore in progress; retry sync");
                for member in members {
                    let app = &member.application;
                    ensure!(
                        !pending.guards.contains_key(&app.path),
                        "unconfirmed restore at {:?}; reconcile before replacing",
                        app.path
                    );
                }
            }
            if !destructive {
                return Ok(None);
            }
            ensure!(
                pending.ready.len() + pending.active.len() < MAX_READY,
                "history queue full; retry sync"
            );
            sequence = archive.sequence();
            pending.active.insert(key.to_owned(), sequence);
        }
        self.capture_install(sequence, members)
            .map(Some)
            .inspect_err(|_| {
                archive.pending.lock().unwrap().active.remove(key);
            })
    }

    fn capture_install(&self, sequence: u64, members: &[InstallMember]) -> Result<install::Stamp> {
        let archive = self.history.as_ref().unwrap();
        let mut inline = BTreeMap::new();
        let mut budget = 1024 * 1024;
        let mut needs_seal = false;
        for member in members {
            let app = &member.application;
            if let Some(Entry::File(file)) = &app.before {
                if file.size <= INLINE && file.size <= budget {
                    if !archive.available(file)? {
                        let mut value = Vec::with_capacity(file.size as usize);
                        self.open_file(&app.path, file)?
                            .take(file.size + 1)
                            .read_to_end(&mut value)?;
                        ensure!(
                            value.len() as u64 == file.size
                                && ContentId(Sha256::digest(&value).into()) == file.hash,
                            "preimage changed"
                        );
                        inline.insert(member.index, value);
                        budget -= file.size;
                    }
                } else {
                    archive
                        .capture(self, &app.path, app.before.as_ref().unwrap(), None)
                        .with_context(|| format!("protect {:?} before install", app.path))?;
                    needs_seal = true;
                }
            }
        }
        if needs_seal {
            archive.seal()?;
        }
        Ok(install::Stamp {
            sequence,
            time: now(),
            restore: self.restoring,
            inline,
        })
    }

    pub(super) fn handoff(&self, name: &str) -> Result<()> {
        let key = name
            .strip_suffix(".pending")
            .context("invalid pending descriptor")?;
        rename_entry(
            &self.state,
            name,
            &self.state,
            &format!("{key}.ready"),
            false,
        )?;
        crate::crash_at("history.after_handoff");
        Ok(())
    }

    fn ready_record(&self, name: &str) -> Result<install::Record> {
        let key = name
            .strip_suffix(".ready")
            .context("bad history descriptor")?;
        let mut data = Vec::new();
        open_regular(&self.state, name)?
            .take(install::LIMIT + 1)
            .read_to_end(&mut data)?;
        install::decode_record(&self.id, key, &data)
    }

    pub(super) fn queue_ready(&self, name: &str) -> Result<()> {
        let archive = self
            .history
            .as_ref()
            .context("reopen with history enabled to finish recovery")?;
        // The live installer already owns the sequence. Only restart needs
        // to read the descriptor here. The indexer always verifies its checksum.
        let key = name.strip_suffix(".ready").context("invalid ready name")?;
        let active = archive.pending.lock().unwrap().active.get(key).copied();
        let id = match active {
            Some(id) => id,
            None => {
                self.ready_record(name)?
                    .stamp
                    .context("missing history ownership")?
                    .sequence
            }
        };
        archive.next.fetch_max(
            id.checked_add(1).context("invalid history sequence")?,
            Ordering::Relaxed,
        );
        let mut pending = archive.pending.lock().unwrap();
        pending.active.remove(key);
        if let Some(previous) = pending.ready.insert(id, name.into()) {
            ensure!(previous == name, "duplicate history sequence");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HistoryQuery {
    Log {
        path: String,
        after: Option<String>,
    },
    Undo {
        path: String,
        change: Option<String>,
    },
    Restore {
        path: String,
        revision: Option<String>,
        at: Option<String>,
        deleted: bool,
        to: Option<PathBuf>,
    },
    Review {
        plan: String,
        offset: usize,
    },
    Apply {
        plan: String,
    },
    Purge {
        path: String,
        apply: Option<String>,
    },
    Status,
}

pub struct History {
    workspace: Workspace,
    head: Manifest,
    initialized: bool,
    loaded: bool,
    observed: BTreeMap<String, Option<Entry>>,
    last_gc: Option<Instant>,
    idle_until: Option<Instant>,
    error: Option<String>,
}

fn encode_event(
    time: u64,
    origin: u8,
    before: Option<&Entry>,
    after: Option<&Entry>,
) -> Result<Vec<u8>> {
    let mut bytes = time.to_be_bytes().to_vec();
    bytes.push(origin);
    put_entry(&mut bytes, before)?;
    put_entry(&mut bytes, after)?;
    Ok(bytes)
}

struct Event {
    time: u64,
    origin: u8,
    before: Option<Entry>,
    after: Option<Entry>,
}
fn event(path: &str, mut bytes: &[u8]) -> Result<Event> {
    let time = u64::from_be_bytes(crate::record::take(&mut bytes)?);
    let [origin] = crate::record::take(&mut bytes)?;
    let before = get_entry(path, &mut bytes)?;
    let after = get_entry(path, &mut bytes)?;
    ensure!(bytes.is_empty(), "invalid history event");
    Ok(Event {
        time,
        origin,
        before,
        after,
    })
}

// Keep the full cache for small services. Larger configurations share a
// target of 16 MiB, subject to a minimum per open history index.
fn history_cache_bytes(roots: usize) -> usize {
    (16 * 1024 * 1024 / roots.max(1)).clamp(256 * 1024, 2 * 1024 * 1024)
}

impl History {
    pub fn open(root: &Path, ignore: &[IgnoreRule]) -> Result<Self> {
        Self::open_for_roots(root, ignore, 1)
    }

    #[doc(hidden)]
    pub fn open_for_roots(root: &Path, ignore: &[IgnoreRule], roots: usize) -> Result<Self> {
        let bytes = history_cache_bytes(roots);
        let mut workspace = Workspace::open_inner(root, None, ignore, None, Some(bytes))?;
        workspace.cache.history = Some(ScanBuffer::default());
        let mut observed = Patch::new();
        let tx = workspace.history.as_ref().unwrap().db.begin_read()?;
        for row in tx.open_table(UNOBSERVED)?.iter()? {
            let (path, data) = row?;
            observed.insert(
                path.value().into(),
                get_entry(path.value(), &mut data.value())?,
            );
        }
        Ok(Self {
            workspace,
            head: Manifest::new(),
            observed,
            loaded: false,
            initialized: false,
            last_gc: None,
            idle_until: None,
            error: None,
        })
    }

    fn load_head(&mut self, one: Option<&str>) -> Result<()> {
        if self.loaded {
            return Ok(());
        }
        let tx = self.archive().db.begin_read()?;
        let table = tx.open_table(HEAD)?;
        if let Some(path) = one {
            if let Some(value) = table.get(path)? {
                self.head
                    .insert(path.to_owned(), decode_entry(path, value.value())?);
            }
        } else {
            for item in table.iter()? {
                let (path, value) = item?;
                self.head.insert(
                    path.value().into(),
                    decode_entry(path.value(), value.value())?,
                );
            }
            self.loaded = true;
        }
        Ok(())
    }

    pub fn paired(
        &self,
        ignore: &[IgnoreRule],
        local_key: &[u8; 32],
        remote_key: &[u8; 32],
    ) -> Result<crate::PairedWorkspace> {
        let ws = &self.workspace;
        let workspace = Workspace::open_inner(&ws.path, None, ignore, Some(ws), None)?;
        self.archive().pending.lock().unwrap().active.clear();
        Ok(crate::PairedWorkspace {
            workspace,
            identity_binding: format!("{}:{}", hex::encode(local_key), hex::encode(remote_key)),
        })
    }

    fn archive(&self) -> &Archive {
        self.workspace.history.as_ref().unwrap()
    }

    fn drain(&mut self) -> Result<()> {
        let ready = self.archive().pending.lock().unwrap().ready.clone();
        if ready.is_empty() {
            return Ok(());
        }
        let archive = self.archive();
        let tx = archive.db.begin_write()?;
        let mut high = tx.open_table(META)?.get("last")?.map_or(0, |v| v.value());
        let mut dirty = Patch::new();
        let mut payloads = Vec::new();
        {
            let mut events = tx.open_table(EVENTS)?;
            let mut by_path = tx.open_table(BY_PATH)?;
            let mut indexed = tx.open_table(INDEXED)?;
            let mut blobs = tx.open_table(SMALL)?;
            let mut unobserved = tx.open_table(UNOBSERVED)?;
            for (&seq, name) in &ready {
                let record = self.workspace.ready_record(name)?;
                let already_indexed = indexed.get(seq)?.is_some();
                if !already_indexed {
                    indexed.insert(seq, now())?;
                }
                let install::Stamp {
                    time,
                    restore,
                    inline,
                    ..
                } = record.stamp.context("missing history stamp")?;
                for member in record.members {
                    let app = member.application;
                    let Some(before) = app.before else { continue };
                    if let Entry::File(file) = &before {
                        if let Some(value) = inline.get(&member.index) {
                            ensure!(
                                value.len() as u64 == file.size
                                    && ContentId(Sha256::digest(value).into()) == file.hash,
                                "corrupt retained preimage"
                            );
                            blobs.insert(object_name(file).as_str(), value.as_slice())?;
                        } else {
                            ensure!(archive.available(file)?, "missing protected file");
                        }
                    }
                    let key = name.trim_end_matches(".ready");
                    payloads.push((
                        payload_name(key, member.index),
                        app.path.clone(),
                        before.clone(),
                    ));
                    let data = encode_event(
                        time,
                        if restore { 2 } else { 1 },
                        Some(&before),
                        app.after.as_ref(),
                    )?;
                    events.insert((seq, app.path.as_str()), data.as_slice())?;
                    by_path.insert((app.path.as_str(), seq), data.as_slice())?;
                    if !already_indexed {
                        let mut bytes = Vec::new();
                        put_entry(&mut bytes, app.after.as_ref())?;
                        unobserved.insert(app.path.as_str(), bytes.as_slice())?;
                        dirty.insert(app.path, app.after);
                    }
                }
                high = high.max(seq);
            }
        }
        tx.open_table(META)?.insert("last", high)?;
        tx.commit()?;
        crate::crash_at("history.after_index");
        for (payload, path, before) in payloads {
            if let Some(displaced) = optional_entry(&self.workspace.state, &payload, &path)? {
                ensure!(displaced == before, "changed displaced payload {payload}");
                remove_entry(&self.workspace.state, &payload)?;
            }
        }
        // Reappearing ready records are idempotent after this transaction.
        // GC syncs these unlinks before it can retire the referenced objects.
        for name in ready.values() {
            match self.workspace.state.remove_file(name) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let mut pending = archive.pending.lock().unwrap();
        for seq in ready.keys() {
            pending.ready.remove(seq);
        }
        drop(pending);
        crate::crash_at("history.after_cleanup");
        self.observed.extend(dirty);
        Ok(())
    }

    fn observe(&mut self, force: bool) -> Result<()> {
        self.drain()?;
        self.load_head(None)?;
        let mut patch = self.workspace.refresh(force, true)?;
        if !self.initialized {
            patch.extend(
                self.head
                    .keys()
                    .filter(|p| {
                        !self.workspace.manifest.contains_key(*p)
                            && self.workspace.check_path(p).is_ok()
                    })
                    .map(|p| (p.clone(), None)),
            );
            patch.extend(
                self.workspace
                    .manifest
                    .iter()
                    .map(|(p, e)| (p.clone(), Some(e.clone()))),
            );
        }
        for path in self.observed.keys() {
            patch.insert(path.clone(), self.workspace.manifest.get(path).cloned());
        }
        patch.retain(|path, after| {
            self.head.get(path) != after.as_ref() && !matches!(after, Some(Entry::Unsupported))
        });
        self.commit_patch(patch, true)
    }

    // A point read must not enumerate the root or promote a partial view to a tree revision.
    fn observe_path(&mut self, path: &str) -> Result<()> {
        self.drain()?;
        self.workspace.check_path(path)?;
        self.load_head(Some(path))?;
        let entries = self.workspace.scan_candidate(path)?;
        if self.head.get(path) == Some(&Entry::Directory)
            || entries.get(path) == Some(&Entry::Directory)
        {
            return self.observe(true);
        }
        let current = entries.get(path).cloned();
        ensure!(
            current != Some(Entry::Unsupported),
            "unsupported entry at {path:?}"
        );
        self.workspace.remember(path, current.clone());
        if self.head.get(path) == current.as_ref() && !self.observed.contains_key(path) {
            return Ok(());
        }
        self.commit_patch(Patch::from([(path.into(), current)]), false)
    }

    fn install_pending(&self) -> bool {
        let pending = self.archive().pending.lock().unwrap();
        !pending.active.is_empty() || !pending.ready.is_empty()
    }

    fn check_observation(&mut self) -> Result<()> {
        if !self.workspace.restoring && self.install_pending() {
            // A foreground query can consume notifications too. Reconcile
            // against the committed head on retry even without a new event.
            self.initialized = false;
            bail!("installation in progress; retrying history observation");
        }
        Ok(())
    }

    fn commit_patch(&mut self, mut patch: Patch, complete: bool) -> Result<()> {
        let mut scanned = self.workspace.cache.history.replace(ScanBuffer::default());
        let needs_revision = self
            .archive()
            .db
            .begin_read()?
            .open_table(META)?
            .get("partial")?
            .is_some();
        if !needs_revision
            && self.observed.is_empty()
            && patch.is_empty()
            && (self.initialized
                || self
                    .archive()
                    .db
                    .begin_read()?
                    .open_table(TIMES)?
                    .last()?
                    .is_some())
        {
            self.initialized = true;
            self.observed.clear();
            return Ok(());
        }
        let mut missing = Vec::new();
        // An install owns its before-state until drain indexes it. Check every
        // half batch of small blobs to limit wasted work on a superseded scan.
        for (i, (path, entry)) in patch.iter().enumerate() {
            if i % (SMALL_BATCH / 2) == 0 {
                self.check_observation()?;
            }
            if let Some(e) = entry
                && let Err(error) =
                    self.archive()
                        .capture(&self.workspace, path, e, scanned.as_mut())
            {
                missing.push((path.clone(), format!("{error:#}")));
            }
        }
        self.archive().seal_files()?;
        for (path, _) in &missing {
            patch.remove(path);
        }
        let seq = self.archive().sequence();
        let time = now();
        // An install can also start during capture or while sealing files.
        self.check_observation()?;
        let archive = self.archive();
        let mut staged = archive.small.lock().unwrap();
        if !staged.is_empty() {
            check_staging_space(
                &archive.dir,
                staged.values().map(|bytes| bytes.len() as u64).sum::<u64>() + 65536,
            )?;
        }
        let tx = archive.db.begin_write()?;
        {
            let mut blobs = tx.open_table(SMALL)?;
            for (key, bytes) in staged.iter() {
                blobs.insert(key.as_str(), bytes.as_slice())?;
            }
            let mut unobserved = tx.open_table(UNOBSERVED)?;
            if complete {
                for path in self.observed.keys() {
                    unobserved.remove(path.as_str())?;
                }
            } else {
                for path in patch.keys() {
                    unobserved.remove(path.as_str())?;
                }
            }
            let mut head = tx.open_table(HEAD)?;
            let mut versions = tx.open_table(VERSIONS)?;
            let mut events = tx.open_table(EVENTS)?;
            let mut by_path = tx.open_table(BY_PATH)?;
            for (path, after) in &patch {
                let path = path.as_str();
                let data = after
                    .as_ref()
                    .map(encode_entry)
                    .transpose()?
                    .unwrap_or_default();
                if after.is_some() {
                    head.insert(path, data.as_slice())?;
                } else {
                    head.remove(path)?;
                }
                versions.insert((path, seq), data.as_slice())?;
                if self.observed.get(path) != Some(after) && self.head.get(path) != after.as_ref() {
                    let previous = self
                        .observed
                        .get(path)
                        .map_or_else(|| self.head.get(path), Option::as_ref);
                    let origin = if self.workspace.restoring {
                        2
                    } else if self.initialized {
                        0
                    } else {
                        3
                    };
                    let change = encode_event(time, origin, previous, after.as_ref())?;
                    events.insert((seq, path), change.as_slice())?;
                    by_path.insert((path, seq), change.as_slice())?;
                }
            }
        }
        tx.open_table(META)?.insert("last", seq)?;
        if complete && missing.is_empty() {
            tx.open_table(TIMES)?.insert(seq, time)?;
            tx.open_table(META)?.remove("partial")?;
        } else {
            tx.open_table(META)?.insert("partial", seq)?;
            if !missing.is_empty() {
                tx.open_table(META)?.insert("gap", time)?;
            }
        }
        tx.commit()?;
        staged.clear();
        drop(staged);
        if complete {
            self.observed.clear();
            self.initialized = missing.is_empty();
        } else {
            for path in patch.keys() {
                self.observed.remove(path);
            }
        }
        apply_patch(&mut self.head, patch, false);
        if let Some((path, error)) = missing.first() {
            bail!("history capture pending for {path:?}: {error}")
        }
        Ok(())
    }

    fn idle(&self) -> bool {
        self.idle_until.is_some_and(|until| Instant::now() < until)
            && self.initialized
            && self.observed.is_empty()
            && !self.install_pending()
            && observer::wait(
                &self.workspace.event_fds().collect::<Vec<_>>(),
                Duration::ZERO,
            )
            .is_ok_and(|ready| !ready.contains(&true))
    }

    pub fn poll(&mut self, force: bool) -> bool {
        // Keep checking notifications on every tick. Skip at most one second
        // of idle identity checks, never past the next tree verification.
        if !force && self.idle() {
            return false;
        }
        let before = self.archive().next.load(Ordering::Relaxed);
        let result = self.observe(force).and_then(|()| {
            if self
                .last_gc
                .is_none_or(|t| t.elapsed() > Duration::from_secs(600))
            {
                self.last_gc = Some(Instant::now());
                self.collect(None)?;
            }
            Ok(())
        });
        self.idle_until = self.workspace.last_verified.map(|scan| {
            (scan + self.workspace.verification_interval())
                .min(Instant::now() + Duration::from_secs(1))
        });
        self.error = result.err().map(|e| format!("{e:#}"));
        if self.error.is_some() {
            self.initialized = false;
        }
        // An early retry uses no sequence number, but the worker is still busy.
        self.archive().next.load(Ordering::Relaxed) != before
            || (self.error.is_some() && self.install_pending())
    }

    pub fn status(&self) -> Result<Value> {
        let archive = self.archive();
        let tx = archive.db.begin_read()?;
        let times = tx.open_table(TIMES)?;
        Ok(json!({
            "state": if self.error.is_some(){"degraded"}else if self.initialized{"protected"}else{"capturing"},
            "entries":self.head.len(),
            "pending":archive.pending.lock().unwrap().ready.len(),
            "last_revision":times.last()?.map(|(k,_)|format!("r{}",k.value())),
            "oldest_unix_ms":times.first()?.map(|(_,v)|v.value()),
            "gap_unix_ms":tx.open_table(META)?.get("gap")?.map(|v|v.value()),
            "detail":self.error
        }))
    }

    pub fn request(&mut self, query: HistoryQuery) -> Result<Value> {
        // A point query can leave a partial revision for the next full observation.
        self.idle_until = None;
        self.workspace.verify_root()?;
        match &query {
            HistoryQuery::Restore {
                path,
                deleted,
                revision,
                ..
            } if path != "."
                && (*deleted || revision.as_ref().is_some_and(|r| r.starts_with('v'))) =>
            {
                self.observe_path(path)?
            }
            HistoryQuery::Undo { path, .. } if path != "." => self.observe_path(path)?,
            _ => self.observe(true)?,
        }
        if matches!(query, HistoryQuery::Status) {
            return self.status();
        }
        if let HistoryQuery::Log { path, after } = query {
            return self.log(&path, after);
        }
        {
            let mut pending = self.archive().pending.lock().unwrap();
            ensure!(
                pending.active.is_empty() && pending.ready.is_empty(),
                "sync is installing changes; retry"
            );
            pending.editing = true;
        }
        self.workspace.restoring = true;
        let result = self.execute(query);
        self.workspace.restoring = false;
        self.archive().pending.lock().unwrap().editing = false;
        result
    }
}

fn selected(path: &str, scope: &str) -> bool {
    scope == "."
        || path == scope
        || path
            .strip_prefix(scope)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

impl Workspace {
    pub(crate) fn protects_restore(&self, path: &str) -> bool {
        self.history
            .as_ref()
            .is_some_and(|a| a.pending.lock().unwrap().guards.contains_key(path))
    }

    pub(crate) fn has_restore_guards(&self) -> bool {
        self.history
            .as_ref()
            .is_some_and(|a| !a.pending.lock().unwrap().guards.is_empty())
    }
    pub(crate) fn confirm_restored(
        &self,
        common: &Manifest,
        deletions: Option<&BTreeSet<String>>,
    ) -> Result<()> {
        let Some(archive) = &self.history else {
            return Ok(());
        };
        if !self.has_restore_guards() {
            return Ok(());
        }
        let tx = archive.db.begin_write()?;
        let mut pending = archive.pending.lock().unwrap();
        if pending.guards.is_empty() || pending.editing {
            return Ok(());
        }
        let settled: Vec<_> = pending
            .guards
            .iter()
            .filter(|(path, _)| {
                let known =
                    common.contains_key(*path) || deletions.is_none_or(|d| d.contains(*path));
                known && common.get(*path) == self.manifest.get(*path)
            })
            .map(|(path, _)| path.clone())
            .collect();
        if !settled.is_empty() {
            for path in &settled {
                tx.open_table(GUARDS)?.remove(path.as_str())?;
            }
            tx.commit()?;
            for path in settled {
                pending.guards.remove(&path);
            }
        }
        Ok(())
    }
}

impl History {
    fn purge(&mut self, path: &str, apply: Option<String>) -> Result<Value> {
        if path != "." {
            self.workspace.check_path(path)?;
        }
        let tx = self.archive().db.begin_read()?;
        let seq = tx.open_table(META)?.get("last")?.map_or(0, |v| v.value());
        let fingerprint = hex::encode(Sha256::digest(format!(
            "purge:{}:{seq}:{path}",
            self.workspace.id
        )));
        let token = &fingerprint[..24];
        if let Some(id) = apply {
            ensure!(id == token, "history changed; review purge again");
            ensure!(
                self.archive().pending.lock().unwrap().guards.is_empty(),
                "wait for pending restores to settle"
            );
            drop(tx);
            self.collect(Some(path))?;
            return Ok(json!({"purged":path}));
        }
        Ok(
            json!({"scope":path,"apply":token,"effect":"Erase retained changes in scope and expire older tree revisions and restore plans. Current protected files stay covered."}),
        )
    }

    fn collect(&self, purge: Option<&str>) -> Result<()> {
        let archive = self.archive();
        let read = archive.db.begin_read()?;
        let times = read.open_table(TIMES)?;
        let Some((newest, _)) = times.last()? else {
            return Ok(());
        };
        let newest = newest.value();
        let pressure = check_staging_space(&archive.dir, 512 * 1024 * 1024).is_err();
        let horizon = now().saturating_sub(if pressure { DAY } else { 30 * DAY });
        let mut keep = BTreeSet::from([newest]);
        let mut previous = None;
        for row in times.iter()?.rev() {
            let (id, at) = row?;
            if purge.is_some() || at.value() < horizon {
                break;
            }
            let age = now().saturating_sub(at.value());
            let period = if age < DAY {
                1
            } else if age < 7 * DAY {
                3600000
            } else {
                DAY
            };
            let bucket = (period, at.value() / period);
            if period == 1 || previous != Some(bucket) {
                keep.insert(id.value());
            }
            previous = Some(bucket);
        }
        if purge.is_none()
            && times
                .first()?
                .is_some_and(|(_, v)| v.value() >= now().saturating_sub(DAY))
            && read.open_table(EVENTS)?.first()?.is_none_or(|(_, v)| {
                v.value()
                    .get(..8)
                    .is_some_and(|stamp| stamp >= horizon.to_be_bytes().as_slice())
            })
        {
            return Ok(());
        }
        let mut pins = HashSet::new();
        let mut pin = |entry: Option<Entry>| {
            if let Some(Entry::File(file)) = entry {
                pins.insert(object_name(&file));
            }
        };
        let tx = archive.db.begin_write()?;
        {
            let mut revisions = tx.open_table(TIMES)?;
            for row in times.iter()? {
                let (id, _) = row?;
                if !keep.contains(&id.value()) {
                    revisions.remove(id.value())?;
                }
            }
            let mut versions = tx.open_table(VERSIONS)?;
            let mut upper = None;
            for row in read.open_table(VERSIONS)?.iter()?.rev() {
                let (k, data) = row?;
                let (path, seq) = k.value();
                let end = upper
                    .as_ref()
                    .filter(|(p, _): &&(String, u64)| p == path)
                    .map_or(u64::MAX, |(_, id)| *id);
                if keep.range(seq..end).next().is_none() {
                    versions.remove((path, seq))?;
                } else if !data.value().is_empty() {
                    pin(Some(decode_entry(path, data.value())?));
                }
                upper = Some((path.to_owned(), seq));
            }
            let mut events = tx.open_table(EVENTS)?;
            let mut index = tx.open_table(BY_PATH)?;
            let mut indexed = tx.open_table(INDEXED)?;
            let indexed_at = read.open_table(INDEXED)?;
            for row in read.open_table(EVENTS)?.iter()? {
                let (key, data) = row?;
                let (id, path) = key.value();
                let e = event(path, data.value())?;
                let expired = e.time < horizon
                    && indexed_at
                        .get(id)?
                        .is_none_or(|time| time.value() < horizon);
                if expired || purge.is_some_and(|scope| selected(path, scope)) {
                    if expired || purge == Some(".") {
                        indexed.remove(id)?;
                    }
                    events.remove((id, path))?;
                    index.remove((path, id))?;
                } else {
                    pin(e.before);
                    pin(e.after);
                }
            }
        }
        for entry in self.head.values() {
            pin(Some(entry.clone()));
        }
        let mut expired = Vec::new();
        for file in archive.dir.entries()? {
            let Ok(name) = file?.file_name().into_string() else {
                continue;
            };
            if name.starts_with("plan-") {
                let mut f = open_regular(&archive.dir, &name)?;
                if purge.is_some()
                    || f.metadata()?
                        .modified()?
                        .into_std()
                        .elapsed()
                        .unwrap_or_default()
                        > Duration::from_secs(86400)
                {
                    expired.push(name);
                } else {
                    let plan: Value = serde_json::from_reader(&mut f)?;
                    for item in plan["items"].as_array().context("invalid restore plan")? {
                        for field in ["before", "after"] {
                            pin(serde_json::from_value(item[field].clone())?);
                        }
                    }
                }
            }
        }
        for name in expired {
            archive.dir.remove_file(name)?;
        }
        // New admissions are serialized against the final reachability check.
        let pending = archive.pending.lock().unwrap();
        if !pending.active.is_empty() || !pending.ready.is_empty() {
            ensure!(purge.is_none(), "sync active; retry purge");
            return Ok(());
        }
        sync_dir(&self.workspace.state)?;
        tx.open_table(SMALL)?
            .retain(|name, _| pins.contains(name))?;
        tx.commit()?;
        for file in archive.dir.entries()? {
            let Ok(name) = file?.file_name().into_string() else {
                continue;
            };
            if name.len() == 64
                && name.bytes().all(|c| c.is_ascii_hexdigit())
                && !pins.contains(&name)
            {
                archive.dir.remove_file(name)?;
            }
        }
        sync_dir(&archive.dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn history_cache_scales_with_configured_archives() {
        for (roots, kib) in [(1, 2048), (8, 2048), (32, 512), (64, 256), (128, 256)] {
            assert_eq!(history_cache_bytes(roots), kib * 1024);
        }
    }

    #[test]
    fn idle_history_honors_notifications_and_forced_checks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut history = History::open(root.path(), &[])?;
        history.poll(true);
        assert!(history.initialized);
        let file = root.path().join("entry");
        fs::write(&file, b"save")?;
        if history.workspace.verification_interval() == observer::VERIFY_INTERVAL {
            let fds = history.workspace.event_fds().collect::<Vec<_>>();
            assert!(observer::wait(&fds, Duration::from_secs(3))?.contains(&true));
            assert!(!history.idle());
            history.poll(false);
            assert!(history.head.contains_key("entry"));
        }
        fs::write(&file, b"replacement")?;
        history.poll(true);
        let Some(Entry::File(version)) = history.head.get("entry") else {
            panic!("forced observation missed an edit");
        };
        assert_eq!(version.size, 11);
        history.request(HistoryQuery::Status)?;
        assert!(history.idle_until.is_none());
        Ok(())
    }

    #[test]
    fn history_retries_after_an_install_without_staging_a_superseded_scan() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut history = History::open(root.path(), &[])?;
        history.observe(true)?;
        fs::write(root.path().join("entry"), b"local edit")?;
        let mut pending = history.archive().pending.lock().unwrap();
        pending.active.insert("install".into(), 2);
        drop(pending);
        assert!(history.request(HistoryQuery::Status).is_err());
        assert!(!history.initialized);
        assert!(history.poll(true));
        assert!(history.archive().small.lock().unwrap().is_empty());
        assert!(history.head.is_empty());

        // The first scan consumed the notification. A retry must still record
        // the edit even if there are no further filesystem changes.
        history.archive().pending.lock().unwrap().active.clear();
        assert!(history.poll(false));
        let Entry::File(file) = &history.head["entry"] else {
            unreachable!()
        };
        assert!(history.archive().available(file)?);
        assert!(history.error.is_none());
        Ok(())
    }

    #[test]
    fn scan_can_archive_verified_bytes_after_an_external_unlink() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("entry");
        let original = vec![0x5a; INLINE as usize];
        fs::write(&path, &original)?;
        let mut history = History::open(root.path(), &[])?;
        let patch = history.workspace.refresh(true, true)?;
        let Some(Entry::File(file)) = &patch["entry"] else {
            unreachable!()
        };
        // Admission may only trust durable objects, never the scan buffer.
        assert!(!history.archive().available(file)?);
        fs::remove_file(&path)?;
        history.commit_patch(patch, true)?;
        drop(history);
        History::open(root.path(), &[])?.request(HistoryQuery::Restore {
            path: "entry".into(),
            revision: None,
            at: None,
            deleted: true,
            to: None,
        })?;
        assert_eq!(fs::read(path)?, original);
        Ok(())
    }

    #[test]
    fn full_scan_buffer_falls_back_to_verified_capture() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("entry");
        fs::write(&path, b"original")?;
        let mut history = History::open(root.path(), &[])?;
        let buffer = history.workspace.cache.history.as_mut().unwrap();
        assert!(!buffer.can_fit(INLINE + 1));
        buffer.bytes = 8 * 1024 * 1024;
        let patch = history.workspace.refresh(true, true)?;
        fs::write(path, b"modified")?;
        assert!(history.commit_patch(patch, true).is_err());
        assert!(history.head.is_empty());
        assert!(history.status()?["last_revision"].is_null());
        Ok(())
    }

    #[test]
    fn delayed_handoff_gets_a_full_retention_window() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("entry"), "before")?;
        let mut history = History::open(root.path(), &[])?;
        history.observe(true)?;
        let entry = history.head.get("entry").unwrap();
        let tx = history.archive().db.begin_write()?;
        // Force a full collection, then expire the indexing time as a control.
        tx.open_table(TIMES)?.insert(1, 0)?;
        let value = encode_event(0, 1, Some(entry), None)?;
        tx.open_table(EVENTS)?
            .insert((2, "entry"), value.as_slice())?;
        tx.open_table(BY_PATH)?
            .insert(("entry", 2), value.as_slice())?;
        tx.open_table(INDEXED)?.insert(2, now())?;
        tx.commit()?;
        history.collect(None)?;
        let read = history.archive().db.begin_read()?;
        assert!(read.open_table(BY_PATH)?.get(("entry", 2))?.is_some());
        let tx = history.archive().db.begin_write()?;
        tx.open_table(INDEXED)?.insert(2, 0)?;
        tx.commit()?;
        history.collect(None)?;
        let read = history.archive().db.begin_read()?;
        assert!(read.open_table(BY_PATH)?.get(("entry", 2))?.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "release timing probe, run on an idle local volume"]
    fn measure_undelete_overhead() -> Result<()> {
        let data = [42u8; 4096];
        for offline in [false, true] {
            let direct_root = tempfile::tempdir()?;
            let retained_root = tempfile::tempdir()?;
            let retained = retained_root.path().join("edit");
            let direct = direct_root.path().join("edit");
            fs::write(&retained, data)?;
            let mut history = History::open(retained_root.path(), &[])?;
            history.observe(true)?;
            let Entry::File(file) = history.head["edit"].clone() else {
                unreachable!()
            };
            let mut owner = Some(history);
            let mut workspace = Some(Workspace::open(direct_root.path(), &[])?);
            let mut samples = [Vec::new(), Vec::new()];
            for iteration in 0..40 {
                fs::remove_file(&retained)?;
                if offline {
                    owner = None;
                    workspace = None;
                }
                for index in [iteration % 2, 1 - iteration % 2] {
                    let start = Instant::now();
                    if index == 0 {
                        if workspace.is_none() {
                            workspace = Some(Workspace::open(direct_root.path(), &[])?);
                        }
                        workspace.as_ref().unwrap().put(
                            "edit",
                            &file,
                            None,
                            &mut data.as_slice(),
                        )?;
                    } else {
                        if owner.is_none() {
                            owner = Some(History::open(retained_root.path(), &[])?);
                        }
                        owner.as_mut().unwrap().request(HistoryQuery::Restore {
                            path: "edit".into(),
                            revision: None,
                            at: None,
                            deleted: true,
                            to: None,
                        })?;
                    }
                    samples[index].push(start.elapsed());
                }
                assert_eq!(fs::read(&direct)?, data);
                assert_eq!(fs::read(&retained)?, data);
                fs::remove_file(&direct)?;
            }
            for row in &mut samples {
                row.sort_unstable();
            }
            println!(
                "offline={offline} direct p95 {:?}, undelete p95 {:?}",
                samples[0][38], samples[1][38]
            );
        }
        Ok(())
    }
}
