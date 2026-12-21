pub mod watch;
use crate::{
    Action,
    record::{decode_entry, encode_entry, get_entry, put_entry, take},
    workspace::{Entry, Workspace, valid_id, valid_path},
};
use crate::{ChangeOrigin, IgnoreRule};
use anyhow::{Context, Result, ensure};
use redb::{
    Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    WriteTransaction,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

const FORMAT: &[u8] = b"2";

fn check_format(meta: &redb::ReadOnlyTable<&str, &[u8]>, replica: &str) -> Result<()> {
    ensure!(
        meta.get("format")?.is_some_and(|v| v.value() == FORMAT),
        "unsupported recovery journal format; settle pending work with the previous build and move the old journal aside before starting fresh"
    );
    ensure!(
        meta.get("replica")?
            .is_some_and(|id| id.value() == replica.as_bytes()),
        "journal belongs to another replica"
    );
    Ok(())
}

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
// One snapshot per journal. Live sync may settle unrelated paths during a
// conflicted handoff. Keep the stream's authenticated ancestor separate.
const INBOX_BASE: TableDefinition<&str, &[u8]> = TableDefinition::new("inbox_base");
const BASELINE: TableDefinition<&str, &[u8]> = TableDefinition::new("baseline");

pub(crate) type CheckpointEntry = (String, Option<Entry>, ChangeOrigin);

const PENDING: TableDefinition<&str, &[u8]> = TableDefinition::new("pending");
const OUTBOX: TableDefinition<&str, &[u8]> = TableDefinition::new("checkpoint_outbox");

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Operation {
    pub id: String,
    pub streaming: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_resolution: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_generation: Option<u64>,
    pub root: String,
    pub path: String,
    pub action: Action,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
struct Binding {
    peer: String,
    peer_keys: Option<String>,
    ignore: Vec<IgnoreRule>,
}

#[derive(Default)]
pub(crate) struct Baseline {
    pub files: BTreeMap<String, Entry>,
    pub pending: BTreeSet<String>,
    pub retry: BTreeMap<String, Operation>,
    pub receipt_candidates: Vec<Operation>,
}

pub(crate) struct Journal {
    db: SharedDatabase,
    path: PathBuf,
    replica: String,
    marker: Option<[u8; 16]>,
    binding: Binding,
    bound: bool,
    replicate: bool,
    checkpoint_pending: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RecoveryWork {
    pub prepared_paths: u64,
    pub checkpoint_paths: u64,
    pub queued_watch_changes: u64,
    pub unacknowledged_batches: u64,
    pub last_checkpoint_unix_ms: Option<u64>,
}

impl RecoveryWork {
    pub fn unconfirmed(&self) -> bool {
        self.prepared_paths != 0 || self.checkpoint_paths != 0
    }

    pub fn watch_pending(&self) -> bool {
        self.queued_watch_changes != 0 || self.unacknowledged_batches != 0
    }

    fn read(tx: &redb::ReadTransaction) -> Result<Self> {
        let count = |table| -> Result<u64> {
            Ok(match optional_table(tx, table)? {
                Some(table) => table.len()?,
                None => 0,
            })
        };
        let last_checkpoint_unix_ms = match optional_table(tx, META)? {
            Some(meta) => meta
                .get("confirmed_at")?
                .map(|time| serde_json::from_slice(time.value()))
                .transpose()?,
            None => None,
        };
        Ok(Self {
            prepared_paths: count(PENDING)?,
            checkpoint_paths: count(OUTBOX)?,
            queued_watch_changes: count(watch::NEXT)?,
            unacknowledged_batches: count(watch::OFFER)?,
            last_checkpoint_unix_ms,
        })
    }
}

pub(crate) fn journal_file(replica: &str) -> Result<PathBuf> {
    ensure!(valid_id(replica), "invalid replica ID");
    Ok(state_directory()?.join(format!("replica-{replica}.redb")))
}

pub(super) fn read_only_journal(replica: &str) -> Result<Option<redb::ReadOnlyDatabase>> {
    let path = journal_file(replica)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => ensure!(meta.is_file(), "journal must be a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match redb::ReadOnlyDatabase::open(path) {
        Ok(db) => Ok(Some(db)),
        Err(redb::DatabaseError::DatabaseAlreadyOpen | redb::DatabaseError::RepairAborted) => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn inspect_replica_work(replica: &str) -> Result<Option<RecoveryWork>> {
    read_only_journal(replica)?
        .map(|db| RecoveryWork::read(&db.begin_read()?))
        .transpose()
}

fn record_confirmation(meta: &mut redb::Table<&str, &[u8]>) -> Result<()> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let time = u64::try_from(time.as_millis()).unwrap_or(u64::MAX);
    meta.insert("confirmed_at", serde_json::to_vec(&time)?.as_slice())?;
    Ok(())
}

pub(crate) fn open_database(
    file: std::fs::File,
    cache_bytes: usize,
) -> Result<Database, redb::DatabaseError> {
    let mut builder = Database::builder();
    builder.set_cache_size(cache_bytes);
    #[cfg(target_os = "macos")]
    return crate::workspace::apfs::open_database(&builder, file);
    #[cfg(target_os = "linux")]
    builder.create_file(file)
}

type JournalSlot = Arc<Mutex<Weak<Database>>>;

struct SharedDatabase {
    slot: JournalSlot,
    db: Option<Arc<Database>>,
}

impl std::ops::Deref for SharedDatabase {
    type Target = Database;

    fn deref(&self) -> &Database {
        self.db.as_deref().unwrap()
    }
}

impl Drop for SharedDatabase {
    fn drop(&mut self) {
        // Weak::upgrade fails before redb finishes closing and releases
        // its file lock. Serialize the last drop with this journal's opens.
        let _guard = self.slot.lock().unwrap();
        drop(self.db.take());
    }
}

fn shared_database(path: &Path, create: bool) -> Result<SharedDatabase> {
    static OPEN: OnceLock<Mutex<BTreeMap<PathBuf, JournalSlot>>> = OnceLock::new();
    // Keep journal aliases (for example /var and /private/var) in one cache
    // entry without following a symlink at the database file itself.
    let path = path
        .parent()
        .context("journal needs a parent")?
        .canonicalize()?
        .join(path.file_name().context("journal needs a filename")?);
    // Serialize aliases of one journal, never different roots' disk I/O.
    let entry = {
        let mut open = OPEN.get_or_init(Default::default).lock().unwrap();
        if let Some(entry) = open.get(&path) {
            entry.clone()
        } else {
            open.retain(|_, entry| Arc::strong_count(entry) > 1);
            open.entry(path.clone()).or_default().clone()
        }
    };
    let mut cached = entry.lock().unwrap();
    let db = if let Some(db) = cached.upgrade() {
        db
    } else {
        let db = Arc::new(open_journal(&path, create)?);
        *cached = Arc::downgrade(&db);
        db
    };
    drop(cached);
    Ok(SharedDatabase {
        slot: entry,
        db: Some(db),
    })
}

fn open_journal(path: &Path, create: bool) -> Result<Database> {
    let mut retries = 0;
    loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("open recovery journal {}", path.display()))?;
        let original = file.metadata()?;
        match open_database(file, 2 * 1024 * 1024) {
            // A different process can still be releasing the file lock.
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if retries < 15 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            result => {
                let db = result?;
                // Pruning can unlink a journal between open and redb locking it.
                let current = fs::symlink_metadata(path)?;
                ensure!(
                    (original.dev(), original.ino()) == (current.dev(), current.ino()),
                    "journal replaced during open"
                );
                return Ok(db);
            }
        }
    }
}

impl Journal {
    pub fn preview_baseline(
        replica: &str,
        remote_key: &str,
    ) -> Result<Option<(crate::workspace::Manifest, Vec<IgnoreRule>)>> {
        Self::preview_matching(replica, None, |keys| {
            keys.split_once(':')
                .is_some_and(|(_, remote)| remote == remote_key)
        })
    }

    pub(super) fn preview_matching(
        replica: &str,
        stream: Option<&str>,
        authorize: impl FnOnce(&str) -> bool,
    ) -> Result<Option<(crate::workspace::Manifest, Vec<IgnoreRule>)>> {
        let path = state_directory()?.join(format!("replica-{replica}.redb"));
        match fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(metadata.is_file(), "journal must be a regular file"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let db = match redb::ReadOnlyDatabase::open(&path) {
            Ok(db) => db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen | redb::DatabaseError::RepairAborted) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let read = db.begin_read()?;
        let meta = match read.open_table(META) {
            Ok(meta) => meta,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        check_format(&meta, replica)?;
        let Some(binding) = meta.get("binding")? else {
            return Ok(None);
        };
        let binding: Binding = serde_json::from_slice(binding.value())?;
        let authorized = binding.peer_keys.as_deref().is_some_and(authorize);
        if !authorized || meta.get("generation")?.is_none() {
            return Ok(None);
        }
        // A crash after adoption may leave just the adopted ancestor waiting
        // to be mirrored. Only the exact stream and unchanged baseline may
        // continue in this case. Never bypass a pending filesystem operation.
        let mut check_adoption = false;
        for (table, outbox) in [(PENDING, false), (OUTBOX, true)] {
            match read.open_table(table) {
                Ok(table) if !table.is_empty()? => {
                    if !outbox
                        || stream.is_none()
                        || meta
                            .get("inbox_prefix")?
                            .is_none_or(|p| Some(p.value()) != stream.map(str::as_bytes))
                    {
                        return Ok(None);
                    }
                    check_adoption = true;
                }
                Ok(_) | Err(redb::TableError::TableDoesNotExist(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut baseline = crate::workspace::Manifest::new();
        for row in read.open_table(BASELINE)?.iter()? {
            let (path, entry) = row?;
            baseline.insert(
                path.value().into(),
                decode_entry(path.value(), split_record(entry.value())?.1)?,
            );
        }
        if check_adoption {
            let digest = crate::delivery::fingerprint(&baseline)?;
            ensure!(
                meta.get("inbox_digest")?
                    .is_some_and(|d| d.value() == digest),
                "live journal changed during inbox handoff"
            );
        }
        if let Some(prefix) = stream
            && meta
                .get("inbox_prefix")?
                .is_some_and(|v| v.value() == prefix.as_bytes())
        {
            baseline.clear();
            for row in read.open_table(INBOX_BASE)?.iter()? {
                let (key, entry) = row?;
                baseline.insert(
                    key.value().into(),
                    decode_entry(key.value(), entry.value())?,
                );
            }
        }
        Ok(Some((baseline, binding.ignore)))
    }

    pub(crate) fn watch_source(&self, replica: &str) -> Result<watch::WatchSource> {
        Ok(watch::WatchSource {
            path: self.path.clone(),
            binding: serde_json::to_vec(&self.binding)?,
            replica: replica.to_owned(),
            mapping: Vec::new(),
        })
    }

    pub fn peer_id(&self) -> &str {
        &self.binding.peer
    }

    pub fn open(
        local: &Workspace,
        peer: &str,
        generation: u64,
        ignore: &[IgnoreRule],
        peer_keys: Option<&str>,
    ) -> Result<(Self, Baseline)> {
        Self::open_inner(local, peer, generation, ignore, peer_keys, true)
    }

    pub fn mirror(
        local: &Workspace,
        peer: &str,
        generation: u64,
        ignore: &[IgnoreRule],
        peer_keys: &str,
    ) -> Result<Self> {
        Self::open_inner(local, peer, generation, ignore, Some(peer_keys), false)
            .map(|(journal, _)| journal)
    }

    fn open_inner(
        local: &Workspace,
        peer: &str,
        generation: u64,
        ignore: &[IgnoreRule],
        peer_keys: Option<&str>,
        load_history: bool,
    ) -> Result<(Self, Baseline)> {
        ensure!(valid_id(peer), "invalid peer replica identity");
        let parent = match &local.journal_directory {
            Some(path) => path.clone(),
            None => state_directory()?,
        };
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&parent)?;
        let parent = parent.canonicalize()?;
        ensure!(
            !parent.starts_with(local.physical_path()),
            "Fileroach application state must be outside the synchronized root"
        );
        let name = format!("replica-{}.redb", local.id);
        let path = parent.join(&name);
        let db = shared_database(&path, true)?;
        let binding = Binding {
            peer: peer.to_owned(),
            peer_keys: peer_keys.map(str::to_owned),
            ignore: ignore.to_vec(),
        };
        let read = db.begin_read()?;
        let mut baseline = Baseline::default();
        let (old, last_generation, previous_marker) = match read.open_table(META) {
            Ok(table) => {
                check_format(&table, &local.id)?;
                let binding = table
                    .get("binding")?
                    .map(|value| serde_json::from_slice::<Binding>(value.value()))
                    .transpose()?;
                let generation = table
                    .get("generation")?
                    .map(|value| serde_json::from_slice::<u64>(value.value()))
                    .transpose()?;
                (binding, generation, marker_identity(&table)?)
            }
            Err(redb::TableError::TableDoesNotExist(_)) => (None, None, None),
            Err(error) => return Err(error.into()),
        };
        let continuity = last_generation.is_none_or(|last| generation >= last);
        if !continuity && old.as_ref().is_some_and(|old| old.peer == peer) {
            eprintln!(
                "fileroach: peer workspace reverted to an older generation; using safe initial reconciliation"
            );
        }
        let bound = continuity && old.as_ref() == Some(&binding);
        let checkpoint_pending = if bound {
            match read.open_table(OUTBOX) {
                Ok(table) => !table.is_empty()?,
                Err(redb::TableError::TableDoesNotExist(_)) => false,
                Err(error) => return Err(error.into()),
            }
        } else {
            false
        };
        if !load_history {
            // The responder updates the disk tables without holding a duplicate manifest.
        } else if let Some(old) = old
            .as_ref()
            .filter(|old| old.peer == peer && old.peer_keys == binding.peer_keys && continuity)
        {
            if old.ignore == ignore {
                for row in read.open_table(BASELINE)?.iter()? {
                    let (path, entry) = row?;
                    baseline.files.insert(
                        path.value().to_owned(),
                        decode_entry(path.value(), split_record(entry.value())?.1)?,
                    );
                }
            }
            for row in read.open_table(PENDING)?.iter()? {
                let (path, entry) = row?;
                let path = path.value();
                ensure!(valid_path(path), "invalid journal path");
                let operation = decode_pending(&local.id, path, entry.value())?;
                if bound && binding.peer_keys.is_some() && local.check_path(path).is_ok() {
                    baseline.receipt_candidates.push(operation.clone());
                }
                if operation.streaming || operation.resume_resolution {
                    if local.check_path(path).is_ok() {
                        baseline.retry.insert(path.to_owned(), operation);
                    }
                    continue;
                }
                if local.check_path(path).is_ok() {
                    baseline.pending.insert(path.to_owned());
                }
            }
        }
        drop(read);
        let marker = local.link_marker(&parent).ok();
        // A replaced marker must invalidate any previous proof, even if a
        // new hard link could not be created. Leave the sync binding intact.
        if old.is_none() || marker != previous_marker {
            let txn = db.begin_write()?;
            // A watch can authorize the new replica before its first binding.
            {
                let mut meta = txn.open_table(META)?;
                meta.insert("format", FORMAT)?;
                meta.insert("replica", local.id.as_bytes())?;
            }
            write_marker(&txn, marker)?;
            txn.commit()?;
        }
        Ok((
            Self {
                db,
                path,
                replica: local.id.clone(),
                marker,
                binding,
                bound,
                replicate: false,
                checkpoint_pending,
            },
            baseline,
        ))
    }

    fn bind(&self, txn: &WriteTransaction, baseline: &Baseline) -> Result<()> {
        if !self.bound {
            write_marker(txn, self.marker)?;
            let bytes = serde_json::to_vec(&self.binding)?;
            let mut meta = txn.open_table(META)?;
            meta.insert("binding", bytes.as_slice())?;
            meta.remove("generation")?;
            meta.remove("peer_checkpoint")?;
            meta.remove("confirmed_at")?;
            meta.remove("inbox_prefix")?;
            meta.remove("inbox_next")?;
            meta.remove("inbox_digest")?;
            txn.delete_table(INBOX_BASE)?;
            watch::reset(txn)?;
            txn.delete_table(BASELINE)?;
            txn.delete_table(OUTBOX)?;
            let mut table = txn.open_table(BASELINE)?;
            for (path, file) in &baseline.files {
                let encoded = with_origin(ChangeOrigin::Unknown, &encode_entry(file)?);
                table.insert(path.as_str(), encoded.as_slice())?;
            }
            // Pending entries from a different peer must not be interpreted as operations
            // against the newly attached replica. Preserve uncertainty for the same peer.
            let mut pending = txn.open_table(PENDING)?;
            pending.retain(|path, _| {
                baseline.pending.contains(path) || baseline.retry.contains_key(path)
            })?;
        }
        Ok(())
    }

    pub fn replicate_checkpoints(&mut self, enabled: bool) {
        self.replicate = enabled;
    }

    pub fn needs_checkpoint(&self) -> bool {
        !self.bound
    }

    pub fn checkpoint_pending(&self) -> bool {
        self.checkpoint_pending
    }

    pub fn has_unconfirmed(&self) -> Result<bool> {
        if !self.bound {
            return Ok(false);
        }
        let txn = self.db.begin_read()?;
        for name in [PENDING, OUTBOX] {
            match txn.open_table(name) {
                Ok(table) if table.len()? != 0 => return Ok(true),
                Ok(_) | Err(redb::TableError::TableDoesNotExist(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    pub fn checkpoint_generation(&self, key: &str) -> Result<Option<u64>> {
        let txn = self.db.begin_read()?;
        let table = match txn.open_table(META) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        table
            .get(key)?
            .map(|entry| serde_json::from_slice(entry.value()).map_err(anyhow::Error::from))
            .transpose()
    }

    pub fn send_checkpoint(
        &mut self,
        full: bool,
        generation: u64,
        transmit: impl FnOnce(u64, &mut dyn Iterator<Item = Result<CheckpointEntry>>) -> Result<()>,
    ) -> Result<bool> {
        if !self.replicate || !self.bound {
            return Ok(false);
        }
        {
            let txn = self.db.begin_read()?;
            let table = match txn.open_table(if full { BASELINE } else { OUTBOX }) {
                Ok(table) => table,
                Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
                Err(error) => return Err(error.into()),
            };
            let count = table.len()?;
            if count == 0 && !full {
                return Ok(false);
            }
            // A dirty path missing from this same snapshot is a deletion.
            let baseline = (!full).then(|| txn.open_table(BASELINE)).transpose()?;
            transmit(
                count,
                &mut table.iter()?.map(|row| {
                    let (path, value) = row?;
                    let path = path.value();
                    ensure!(valid_path(path), "invalid checkpoint path");
                    let (origin, entry) = match &baseline {
                        Some(files) => (
                            queued_origin(value.value())?,
                            files
                                .get(path)?
                                .map(|v| decode_entry(path, split_record(v.value())?.1))
                                .transpose()?,
                        ),
                        None => {
                            let (origin, bytes) = split_record(value.value())?;
                            (origin, Some(decode_entry(path, bytes)?))
                        }
                    };
                    Ok((path.to_owned(), entry, origin))
                }),
            )?;
        }
        let txn = self.db.begin_write()?;
        {
            if let Some(mut readers) = watch::Readers::load(&txn)? {
                let queued = txn.open_table(OUTBOX)?;
                let files = txn.open_table(BASELINE)?;
                if full {
                    for row in files.iter()? {
                        let (path, value) = row?;
                        let (origin, bytes) = split_record(value.value())?;
                        readers.record(path.value(), bytes, origin)?;
                    }
                }
                for row in queued.iter()? {
                    let (path, origin) = row?;
                    let value = files.get(path.value())?;
                    if full && value.is_some() {
                        continue;
                    }
                    let bytes = match &value {
                        Some(v) => split_record(v.value())?.1,
                        None => &[],
                    };
                    readers.record(path.value(), bytes, queued_origin(origin.value())?)?;
                }
                if full {
                    readers.reconcile_missing(&files)?;
                }
            }
        }
        txn.delete_table(OUTBOX)?;
        let encoded = serde_json::to_vec(&generation)?;
        {
            let mut meta = txn.open_table(META)?;
            meta.insert("peer_checkpoint", encoded.as_slice())?;
            record_confirmation(&mut meta)?;
        }
        txn.commit()?;
        self.checkpoint_pending = false;
        Ok(true)
    }

    pub fn receive_checkpoint(
        &mut self,
        full: bool,
        generation: u64,
        entries: impl Iterator<Item = Result<CheckpointEntry>>,
    ) -> Result<()> {
        let txn = self.db.begin_write()?;
        ensure!(full || self.bound, "peer needs a complete checkpoint");
        self.bind(&txn, &Baseline::default())?;
        let mut readers = watch::Readers::load(&txn)?;
        if full {
            txn.delete_table(BASELINE)?;
        }
        {
            let mut files = txn.open_table(BASELINE)?;
            for entry in entries {
                let (path, value, origin) = entry?;
                if let Some(value) = value {
                    let encoded = encode_entry(&value)?;
                    if let Some(readers) = &mut readers {
                        readers.record(&path, &encoded, origin)?;
                    }
                    files.insert(path.as_str(), with_origin(origin, &encoded).as_slice())?;
                } else {
                    if let Some(readers) = &mut readers {
                        readers.record(&path, &[], origin)?;
                    }
                    files.remove(path.as_str())?;
                }
            }
            if full && let Some(readers) = &mut readers {
                readers.reconcile_missing(&files)?;
            }
        }
        let mut meta = txn.open_table(META)?;
        if let Some(previous) = meta.get("generation")? {
            let previous: u64 = serde_json::from_slice(previous.value())?;
            ensure!(
                generation >= previous,
                "checkpoint generation moved backwards"
            );
        }
        let encoded = serde_json::to_vec(&generation)?;
        meta.insert("generation", encoded.as_slice())?;
        record_confirmation(&mut meta)?;
        drop(meta);
        drop(readers);
        crate::crash_at("checkpoint.before_mirror_commit");
        txn.commit()?;
        crate::crash_at("checkpoint.after_mirror_commit");
        self.bound = true;
        Ok(())
    }

    // The installed checkpoint is the last version seen on both replicas.
    // Queue its mirror in the same transaction as the ancestor change. An
    // interrupted reconnect then elects this journal as the coordinator.
    pub(super) fn adopt_delivery(
        &self,
        prefix: &str,
        next: u64,
        applied: &crate::DeliveryState,
        original: Option<&[u8; 32]>,
        mut baseline: crate::workspace::Manifest,
    ) -> Result<()> {
        if next == 0 && !self.bound {
            return Ok(());
        }
        ensure!(self.bound, "inbox peer or journal binding changed");
        let txn = self.db.begin_write()?;
        {
            let mut meta = txn.open_table(META)?;
            let same = meta
                .get("inbox_prefix")?
                .is_some_and(|v| v.value() == prefix.as_bytes());
            if same {
                let sequence = meta
                    .get("inbox_next")?
                    .context("missing adopted sequence")?;
                let last = u64::from_be_bytes(sequence.value().try_into()?);
                if last == next {
                    return Ok(());
                }
                ensure!(last < next, "inbox cursor moved backwards");
            }
            let pending = !txn.open_table(PENDING)?.is_empty()?;
            let mirroring = !txn.open_table(OUTBOX)?.is_empty()?;
            if next == 0 && (pending || mirroring) {
                return Ok(());
            }
            ensure!(
                !pending && (same || !mirroring),
                "cannot adopt inbox over unsettled work"
            );
            if !same {
                if next > 0 {
                    ensure!(
                        Some(&crate::delivery::fingerprint(&baseline)?) == original,
                        "live journal changed since inbox delivery"
                    );
                }
                txn.delete_table(INBOX_BASE)?;
            }
            let mut ancestor = txn.open_table(INBOX_BASE)?;
            if !same {
                for (path, entry) in &baseline {
                    ancestor.insert(path.as_str(), encode_entry(entry)?.as_slice())?;
                }
            }
            let mut files = txn.open_table(BASELINE)?;
            let mut outbox = txn.open_table(OUTBOX)?;
            for (path, entry) in applied {
                let before = ancestor
                    .get(path.as_str())?
                    .map(|v| decode_entry(path, v.value()))
                    .transpose()?;
                if before.as_ref() == entry.as_ref() {
                    continue;
                }
                if let Some(entry) = entry {
                    ancestor.insert(path.as_str(), encode_entry(entry)?.as_slice())?;
                } else {
                    ancestor.remove(path.as_str())?;
                }
                // Never rewind a path advanced by a partial live handoff.
                // The live planner must resolve it against its newer ancestor.
                if baseline.get(path) != before.as_ref() {
                    continue;
                }
                if let Some(entry) = entry {
                    let bytes = with_origin(ChangeOrigin::Peer, &encode_entry(entry)?);
                    files.insert(path.as_str(), bytes.as_slice())?;
                    baseline.insert(path.clone(), entry.clone());
                } else {
                    files.remove(path.as_str())?;
                    baseline.remove(path);
                }
                outbox.insert(path.as_str(), &[ChangeOrigin::Peer as u8][..])?;
            }
            let digest = crate::delivery::fingerprint(&baseline)?;
            meta.insert("inbox_next", next.to_be_bytes().as_slice())?;
            meta.insert("inbox_digest", digest.as_slice())?;
            meta.insert("inbox_prefix", prefix.as_bytes())?;
        }
        txn.commit()?;
        crate::crash_at("inbox.after_adoption");
        Ok(())
    }

    pub fn prepare(&mut self, baseline: &Baseline, operations: &[Operation]) -> Result<()> {
        let txn = self.db.begin_write()?;
        self.bind(&txn, baseline)?;
        write_pending(&txn, &self.replica, operations)?;
        crate::crash_at("journal.before_prepare_commit");
        txn.commit()?;
        crate::crash_at("journal.after_prepare_commit");
        self.bound = true;
        Ok(())
    }

    pub fn finish(
        &mut self,
        baseline: &mut Baseline,
        records: impl IntoIterator<Item = (String, Option<Entry>), IntoIter: ExactSizeIterator>,
        unsent: &[Operation],
        generation: Option<u64>,
    ) -> Result<()> {
        self.finish_and_prepare(baseline, records, unsent, generation, &[])
    }

    pub fn roll_seed(
        &mut self,
        baseline: &mut Baseline,
        records: Vec<(String, Option<Entry>)>,
        generation: u64,
        next: &[Operation],
    ) -> Result<()> {
        self.finish_and_prepare(baseline, records, &[], Some(generation), next)
    }

    fn finish_and_prepare(
        &mut self,
        baseline: &mut Baseline,
        records: impl IntoIterator<Item = (String, Option<Entry>), IntoIter: ExactSizeIterator>,
        unsent: &[Operation],
        generation: Option<u64>,
        next: &[Operation],
    ) -> Result<()> {
        let records = records.into_iter();
        let checkpoint_pending = self.replicate && records.len() != 0;
        if records.len() == 0 && unsent.is_empty() && self.bound && generation.is_none() {
            return Ok(());
        }
        let txn = self.db.begin_write()?;
        self.bind(&txn, baseline)?;
        {
            let mut files = txn.open_table(BASELINE)?;
            let mut pending = txn.open_table(PENDING)?;
            let mut outbox = self.replicate.then(|| txn.open_table(OUTBOX)).transpose()?;
            for (path, file) in records {
                let mut origin = ChangeOrigin::Unknown;
                if let Some(outbox) = &mut outbox {
                    let operation = pending
                        .get(path.as_str())?
                        .map(|entry| decode_pending(&self.replica, &path, entry.value()))
                        .transpose()?;
                    origin = match operation
                        .filter(|op| !op.resume_resolution && op.after == file)
                        .map(|op| op.action)
                    {
                        Some(Action::Send) => ChangeOrigin::Local,
                        Some(Action::Receive) => ChangeOrigin::Peer,
                        _ => ChangeOrigin::Unknown,
                    };
                    if let Some(previous) = outbox.get(path.as_str())? {
                        origin = queued_origin(previous.value())?.merge(origin);
                    }
                    outbox.insert(path.as_str(), &[origin as u8][..])?;
                }
                if let Some(file) = file {
                    let encoded = with_origin(origin, &encode_entry(&file)?);
                    files.insert(path.as_str(), encoded.as_slice())?;
                    baseline.files.insert(path.clone(), file);
                } else {
                    files.remove(path.as_str())?;
                    baseline.files.remove(&path);
                }
                pending.remove(path.as_str())?;
                baseline.pending.remove(&path);
                baseline.retry.remove(&path);
            }
            for operation in unsent {
                pending.remove(operation.path.as_str())?;
            }
        }
        if let Some(generation) = generation {
            let encoded = serde_json::to_vec(&generation)?;
            txn.open_table(META)?
                .insert("generation", encoded.as_slice())?;
        }
        if next.is_empty() {
            crate::crash_at("journal.before_finish_commit");
        } else {
            write_pending(&txn, &self.replica, next)?;
            crate::crash_at("journal.before_seed_roll_commit");
        }
        txn.commit()?;
        self.checkpoint_pending |= checkpoint_pending;
        if next.is_empty() {
            crate::crash_at("journal.after_finish_commit");
        } else {
            crate::crash_at("journal.after_seed_roll_commit");
        }
        self.bound = true;
        Ok(())
    }
}

fn queued_origin(bytes: &[u8]) -> Result<ChangeOrigin> {
    ensure!(matches!(bytes, [0..=3]), "invalid checkpoint origin");
    Ok(ChangeOrigin::from_bits(bytes[0]))
}

// Baselines and queued watch versions share a one-byte origin prefix.
// Only watch records may have an empty payload (a deletion).
fn with_origin(origin: ChangeOrigin, entry: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(1 + entry.len());
    record.push(origin as u8);
    record.extend_from_slice(entry);
    record
}

fn split_record(bytes: &[u8]) -> Result<(ChangeOrigin, &[u8])> {
    let (origin, entry) = bytes.split_at_checked(1).context("missing change origin")?;
    Ok((queued_origin(origin)?, entry))
}

fn optional_table<K: redb::Key + 'static, V: redb::Value + 'static>(
    txn: &redb::ReadTransaction,
    table: TableDefinition<K, V>,
) -> Result<Option<redb::ReadOnlyTable<K, V>>> {
    match txn.open_table(table) {
        Ok(table) => Ok(Some(table)),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn marker_identity(meta: &redb::ReadOnlyTable<&str, &[u8]>) -> Result<Option<[u8; 16]>> {
    Ok(meta
        .get("marker")?
        .map(|v| v.value().try_into())
        .transpose()?)
}

fn write_marker(txn: &WriteTransaction, marker: Option<[u8; 16]>) -> Result<()> {
    let mut meta = txn.open_table(META)?;
    if let Some(marker) = marker {
        meta.insert("marker", marker.as_slice())?;
        meta.remove("marker_lost")?;
    } else if meta.remove("marker")?.is_some() {
        // A failed relink invalidates the old proof. Do not let a later
        // markerless open turn this into an explicitly removable journal.
        meta.insert("marker_lost", b"1".as_slice())?;
    }
    Ok(())
}

// The table key supplies the path. The journal header binds every row to
// one replica. Keep the full Operation representation on the wire.
const RECEIVE: u8 = 1;
const STREAMING: u8 = 2;
const RESUME: u8 = 4;
const HAS_GENERATION: u8 = 8;

fn encode_pending(bytes: &mut Vec<u8>, op: &Operation) -> Result<()> {
    let mut flags = match op.action {
        Action::Send => 0,
        Action::Receive => RECEIVE,
        Action::Conflict => anyhow::bail!("conflicts cannot be pending installs"),
    };
    if op.streaming {
        flags |= STREAMING;
    }
    if op.resume_resolution {
        flags |= RESUME;
    }
    if op.install_generation.is_some() {
        flags |= HAS_GENERATION;
    }
    let mut id = [0; 16];
    hex::decode_to_slice(&op.id, &mut id)?;
    bytes.clear();
    bytes.extend(id);
    bytes.push(flags);
    if let Some(generation) = op.install_generation {
        bytes.extend(generation.to_be_bytes());
    }
    put_entry(bytes, op.before.as_ref())?;
    put_entry(bytes, op.after.as_ref())
}

fn decode_pending(replica: &str, path: &str, mut bytes: &[u8]) -> Result<Operation> {
    let id = hex::encode(take::<16>(&mut bytes)?);
    let [flags] = take(&mut bytes)?;
    ensure!(
        flags & !(RECEIVE | STREAMING | RESUME | HAS_GENERATION) == 0,
        "invalid pending flags"
    );
    let install_generation = if flags & HAS_GENERATION != 0 {
        Some(u64::from_be_bytes(take(&mut bytes)?))
    } else {
        None
    };
    let before = get_entry(path, &mut bytes)?;
    let after = get_entry(path, &mut bytes)?;
    ensure!(bytes.is_empty(), "trailing pending data");
    Ok(Operation {
        id,
        root: replica.into(),
        path: path.into(),
        streaming: flags & STREAMING != 0,
        resume_resolution: flags & RESUME != 0,
        action: if flags & RECEIVE == 0 {
            Action::Send
        } else {
            Action::Receive
        },
        install_generation,
        before,
        after,
    })
}

fn write_pending(txn: &WriteTransaction, replica: &str, operations: &[Operation]) -> Result<()> {
    let mut table = txn.open_table(PENDING)?;
    let mut bytes = Vec::new();
    for operation in operations {
        ensure!(
            operation.root == replica,
            "pending operation belongs to another replica"
        );
        encode_pending(&mut bytes, operation)?;
        table.insert(operation.path.as_str(), bytes.as_slice())?;
    }
    Ok(())
}

// The test harness runs each test on its own thread. Reconnects on that
// thread share a directory, which is dropped even if the test panics.
#[cfg(test)]
pub fn state_directory() -> Result<PathBuf> {
    thread_local! { static STATE: tempfile::TempDir = tempfile::tempdir().unwrap(); }
    Ok(STATE.with(|dir| dir.path().to_owned()))
}

#[cfg(not(test))]
pub fn state_directory() -> Result<PathBuf> {
    let directory = if let Some(path) = std::env::var_os("FILEROACH_STATE_DIR") {
        PathBuf::from(path)
    } else if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
        PathBuf::from(path).join("fileroach")
    } else {
        let home = PathBuf::from(
            std::env::var_os("HOME").context("find Fileroach application state: HOME is unset")?,
        );
        home.join(if cfg!(target_os = "macos") {
            "Library/Application Support/fileroach"
        } else {
            ".local/state/fileroach"
        })
    };
    ensure!(
        directory.is_absolute(),
        "Fileroach application state directory must be absolute"
    );
    Ok(directory)
}

#[derive(Serialize, Debug)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JournalInfo {
    Busy,
    Unreadable,
    Available {
        current_format: bool,
        queued_watch_changes: u64,
        unacknowledged_batches: u64,
        #[serde(skip)]
        marker: Option<[u8; 16]>,
        baseline: u64,
        pending: u64,
        outbox: u64,
    },
}

pub fn journal_info(path: &std::path::Path) -> JournalInfo {
    fn inspect(path: &std::path::Path) -> Result<JournalInfo> {
        ensure!(fs::symlink_metadata(path)?.is_file(), "invalid journal");
        let db = match redb::ReadOnlyDatabase::open(path) {
            Ok(db) => db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => return Ok(JournalInfo::Busy),
            Err(error) => return Err(error.into()),
        };
        let txn = db.begin_read()?;
        let work = RecoveryWork::read(&txn)?;
        let meta = txn.open_table(META)?;
        ensure!(
            meta.get("marker_lost")?.is_none(),
            "journal marker tracking lost"
        );
        // Both v0.5 and current writers create the binding, baseline and
        // pending table together. Missing optional queues alone can mean zero.
        let binding: Binding = serde_json::from_slice(
            meta.get("binding")?
                .context("missing journal binding")?
                .value(),
        )?;
        ensure!(valid_id(&binding.peer), "invalid bound replica ID");
        txn.open_table(PENDING)?;
        let replica = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix("replica-"))
            .context("invalid journal filename")?;
        ensure!(valid_id(replica), "invalid replica ID");
        // Pre-format journals have the same work queues, but no replica header
        // or marker. Never treat an unknown format or a mismatched ID as legacy.
        let current_format = meta.get("format")?.is_some()
            || meta.get("replica")?.is_some()
            || meta.get("marker")?.is_some();
        if current_format {
            check_format(&meta, replica)?;
        }
        Ok(JournalInfo::Available {
            current_format,
            marker: marker_identity(&meta)?,
            baseline: txn.open_table(BASELINE)?.len()?,
            pending: work.prepared_paths,
            outbox: work.checkpoint_paths,
            queued_watch_changes: work.queued_watch_changes,
            unacknowledged_batches: work.unacknowledged_batches,
        })
    }
    inspect(path).unwrap_or(JournalInfo::Unreadable)
}

impl std::fmt::Display for JournalInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(f, "Busy"),
            Self::Unreadable => write!(f, "Unreadable or needs recovery"),
            Self::Available {
                current_format,
                baseline,
                pending,
                outbox,
                queued_watch_changes,
                unacknowledged_batches,
                ..
            } => write!(
                f,
                "{baseline} baseline, {pending} pending, {outbox} outbox, {queued_watch_changes} queued watch changes, {unacknowledged_batches} unacknowledged batches{}",
                if *current_format {
                    ""
                } else {
                    " (unversioned journal)"
                }
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{ContentId, Snapshot};

    fn file() -> Entry {
        Entry::File(Snapshot {
            size: 0x1234,
            hash: ContentId([0x9a; 32]),
            executable: true,
        })
    }

    #[test]
    fn concurrent_openers_share_the_same_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        shared_database(&path, true).unwrap()
                    })
                })
                .collect();
            let handles: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
            assert!(handles.iter().all(|db| std::ptr::eq(&**db, &*handles[0])));
        });
    }

    #[test]
    fn watch_reader_can_reopen_while_the_writer_closes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("journal");
        let start = std::sync::Barrier::new(2);
        for i in 0..8 {
            let writer = shared_database(&path, true)?;
            let tx = writer.begin_write()?;
            tx.open_table(META)?.insert("value", &[i][..])?;
            tx.commit()?;
            std::thread::scope(|scope| -> Result<()> {
                let reader = scope.spawn(|| -> Result<()> {
                    start.wait();
                    let db = shared_database(&path, false)?;
                    let tx = db.begin_read()?;
                    let table = tx.open_table(META)?;
                    assert_eq!(table.get("value")?.unwrap().value(), &[i]);
                    Ok(())
                });
                start.wait();
                drop(writer);
                reader.join().unwrap()
            })?;
        }
        Ok(())
    }

    #[test]
    fn compact_pending_round_trips_and_rejects_malformed_rows() -> Result<()> {
        let mut bytes = Vec::new();
        for action in [Action::Send, Action::Receive] {
            for generation in [None, Some(42)] {
                let op = Operation {
                    id: "ab".repeat(16),
                    root: "cd".repeat(16),
                    path: "src/main.rs".into(),
                    action,
                    install_generation: generation,
                    streaming: generation.is_none(),
                    resume_resolution: generation.is_some(),
                    before: Some(file()),
                    after: Some(file()),
                };
                encode_pending(&mut bytes, &op)?;
                assert_eq!(bytes.len(), if generation.is_some() { 113 } else { 105 });
                let decoded = decode_pending(&op.root, &op.path, &bytes)?;
                assert_eq!(serde_json::to_vec(&op)?, serde_json::to_vec(&decoded)?);
                for n in 0..bytes.len() {
                    assert!(decode_pending(&op.root, &op.path, &bytes[..n]).is_err());
                }
                bytes.push(0);
                assert!(decode_pending(&op.root, &op.path, &bytes).is_err());
                bytes.pop();
                bytes[16] |= 128;
                assert!(decode_pending(&op.root, &op.path, &bytes).is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn journal_cannot_be_reused_under_a_different_replica_id() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let local = Workspace::open(temp.path(), &[])?;
        let peer = "ab".repeat(16);
        let (mut journal, baseline) = Journal::open(&local, &peer, 0, &[], None)?;
        journal.prepare(&baseline, &[])?;
        drop(journal);
        let other = tempfile::tempdir()?;
        let replacement = Workspace::open(other.path(), &[])?;
        let dir = state_directory()?;
        fs::rename(
            dir.join(format!("replica-{}.redb", local.id)),
            dir.join(format!("replica-{}.redb", replacement.id)),
        )?;
        assert!(
            Journal::open(&replacement, &peer, 0, &[], None)
                .err()
                .unwrap()
                .to_string()
                .contains("another replica")
        );
        Ok(())
    }

    #[test]
    fn disk_entries_are_compact_and_strict() -> Result<()> {
        let encoded = encode_entry(&file())?;
        assert_eq!(encoded.len(), 42);
        assert_eq!(&encoded[..10], &[1, 1, 0, 0, 0, 0, 0, 0, 0x12, 0x34]);
        for entry in [file(), Entry::Directory, Entry::Symlink("../café".into())] {
            assert_eq!(decode_entry("dir/test", &encode_entry(&entry)?)?, entry);
        }
        for bytes in [
            &[][..],
            &[0, 0],
            &[1],
            &[2, 255],
            &[3],
            &[1; 41],
            &[1; 43],
            b"\x02../escape",
        ] {
            assert!(decode_entry("test", bytes).is_err());
        }
        let mut bad = encoded;
        bad[1] = 2;
        assert!(decode_entry("test", &bad).is_err());
        assert!(encode_entry(&Entry::Unsupported).is_err());
        Ok(())
    }

    #[test]
    fn origins_survive_reopen_and_full_replay() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let local = Workspace::open(temp.path(), &[])?;
        let peer = "11".repeat(16);
        let open = || Journal::open(&local, &peer, 4, &[], None);
        // A disconnect between watch authorization and first bind is recoverable.
        drop(open()?);
        let (mut journal, mut base) = open()?;
        journal.replicate_checkpoints(true);
        let op = Operation {
            id: "ab".repeat(16),
            root: local.id.clone(),
            path: "x".into(),
            action: Action::Receive,
            install_generation: None,
            streaming: false,
            resume_resolution: false,
            before: None,
            after: Some(file()),
        };
        journal.prepare(&base, &[op])?;
        journal.finish(&mut base, [("x".into(), Some(file()))], &[], Some(4))?;
        drop(journal);
        for full in [false, true] {
            let (mut journal, _) = open()?;
            journal.replicate_checkpoints(true);
            assert!(journal.send_checkpoint(full, 4, |count, rows| {
                assert_eq!(count, 1);
                assert_eq!(
                    rows.collect::<Result<Vec<_>>>()?,
                    [("x".into(), Some(file()), ChangeOrigin::Peer)]
                );
                Ok(())
            })?);
        }
        assert!(split_record(&[]).is_err());
        assert!(split_record(&[4, 0]).is_err());
        assert!(queued_origin(&[1, 0]).is_err());
        Ok(())
    }

    #[test]
    fn dirty_paths_survive_failed_send_and_reopen() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let local = Workspace::open(temp.path(), &[])?;
        let peer = "11".repeat(16);
        let open = || Journal::open(&local, &peer, 4, &[], Some("local:remote"));
        let path = state_directory()?.join(format!("replica-{}.redb", local.id));
        let (mut j, mut base) = open()?;
        j.replicate_checkpoints(true);
        for (key, entry) in [
            ("a", Some(Entry::Directory)),
            ("b", Some(file())),
            ("a", None),
            ("b", None),
            ("a", Some(file())),
        ] {
            j.finish(&mut base, [(key.into(), entry)], &[], Some(4))?;
        }
        for row in j.db.begin_read()?.open_table(OUTBOX)?.iter()? {
            assert_eq!(row?.1.value(), &[ChangeOrigin::Unknown as u8]);
        }
        assert!(
            j.send_checkpoint(false, 4, |_, _| anyhow::bail!("disconnect"))
                .is_err()
        );
        drop(j);
        assert!(matches!(
            journal_info(&path),
            JournalInfo::Available {
                baseline: 1,
                pending: 0,
                outbox: 2,
                current_format: true,
                ..
            }
        ));
        assert!(Journal::preview_baseline(&local.id, "remote")?.is_none());
        let (mut j, _) = open()?;
        j.replicate_checkpoints(true);
        assert!(j.checkpoint_pending());
        assert!(j.send_checkpoint(false, 4, |count, rows| {
            assert_eq!(count, 2);
            assert_eq!(
                rows.collect::<Result<Vec<_>>>()?,
                [
                    ("a".into(), Some(file()), ChangeOrigin::Unknown),
                    ("b".into(), None, ChangeOrigin::Unknown)
                ]
            );
            Ok(())
        })?);
        assert!(!j.has_unconfirmed()?);
        assert!(!j.send_checkpoint(false, 4, |_, _| panic!("already sent"))?);
        assert!(j.send_checkpoint(true, 4, |count, rows| {
            assert_eq!(count, 1);
            assert_eq!(
                rows.collect::<Result<Vec<_>>>()?,
                [("a".into(), Some(file()), ChangeOrigin::Unknown)]
            );
            Ok(())
        })?);
        drop(j);
        assert_eq!(
            Journal::preview_baseline(&local.id, "remote")?.unwrap().0["a"],
            file()
        );
        Ok(())
    }

    #[test]
    fn failed_relink_blocks_retirement_until_tracking_recovers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let local = Workspace::open(temp.path(), &[])?;
        let peer = "11".repeat(16);
        let path = journal_file(&local.id)?;
        let link = path.with_extension("marker");
        let open = || Journal::open(&local, &peer, 0, &[], None);
        let (mut journal, mut baseline) = open()?;
        journal.finish(&mut baseline, [], &[], Some(0))?;
        drop(journal);
        fs::remove_file(&link)?;
        fs::write(&link, b"foreign marker")?;
        drop(open()?);
        drop(open()?);
        fs::remove_file(&link)?;
        assert!(matches!(journal_info(&path), JournalInfo::Unreadable));
        drop(open()?);
        assert!(matches!(
            journal_info(&path),
            JournalInfo::Available {
                marker: Some(_),
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn unversioned_history_requires_explicit_reset() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let local = Workspace::open(temp.path(), &[])?;
        let path = state_directory()?.join(format!("replica-{}.redb", local.id));
        let db = Database::create(&path)?;
        let txn = db.begin_write()?;
        txn.open_table(META)?.insert("binding", b"{}".as_slice())?;
        txn.commit()?;
        drop(db);
        assert!(Journal::preview_baseline(&local.id, "remote").is_err());
        let peer = "22".repeat(16);
        assert!(
            Journal::open(&local, &peer, 0, &[], None)
                .err()
                .unwrap()
                .to_string()
                .contains("unsupported recovery journal")
        );
        assert!(path.exists());
        fs::remove_file(path)?;
        let (journal, base) = Journal::open(&local, &peer, 0, &[], None)?;
        assert!(journal.needs_checkpoint() && base.files.is_empty());
        Ok(())
    }
}
