pub mod watch;
use crate::{
    Action,
    workspace::{Entry, Snapshot, Workspace, rename_entry, sync_dir, valid_id, valid_path},
};
use crate::{ChangeOrigin, IgnoreRule};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use redb::{
    Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    WriteTransaction,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const BASELINE: TableDefinition<&str, &[u8]> = TableDefinition::new("baseline");
const ORIGINS: TableDefinition<&str, u8> = TableDefinition::new("baseline_origin");
const OUTBOX_ORIGIN: TableDefinition<&str, u8> = TableDefinition::new("checkpoint_origin");

pub(crate) type CheckpointEntry = (String, Option<Entry>, ChangeOrigin);

const PENDING: TableDefinition<&str, &[u8]> = TableDefinition::new("pending");
const OUTBOX: TableDefinition<&str, &[u8]> = TableDefinition::new("checkpoint_outbox");

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Operation {
    pub id: String,
    #[serde(default)]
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
    #[serde(default)]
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
    db: std::sync::Arc<Database>,
    path: PathBuf,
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

fn shared_database(path: &Path, create: bool) -> Result<std::sync::Arc<Database>> {
    use std::sync::{Arc, Mutex, OnceLock, Weak};
    static OPEN: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Database>>>> = OnceLock::new();
    // Keep journal aliases (for example /var and /private/var) in one cache
    // entry without following a symlink at the database file itself.
    let path = path
        .parent()
        .context("journal needs a parent")?
        .canonicalize()?
        .join(path.file_name().context("journal needs a filename")?);
    let mut open = OPEN.get_or_init(Default::default).lock().unwrap();
    if let Some(db) = open.get(&path).and_then(Weak::upgrade) {
        return Ok(db);
    }
    let mut retries = 0;
    let db = loop {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open recovery journal {}", path.display()))?;
        let mut builder = Database::builder();
        builder.set_cache_size(2 * 1024 * 1024);
        match builder.create_file(file) {
            // The last Arc can be dropping while its weak pointer is expired.
            Err(redb::DatabaseError::DatabaseAlreadyOpen) if retries < 15 => {
                retries += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            result => break Arc::new(result?),
        }
    };
    open.retain(|_, db| db.strong_count() > 0);
    open.insert(path, Arc::downgrade(&db));
    Ok(db)
}

impl Journal {
    pub fn preview_baseline(
        replica: &str,
        remote_key: &str,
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
        let Some(binding) = meta.get("binding")? else {
            return Ok(None);
        };
        let binding: Binding = serde_json::from_slice(binding.value())?;
        let authorized = binding
            .peer_keys
            .as_deref()
            .and_then(|keys| keys.split_once(':'))
            .is_some_and(|(_, remote)| remote == remote_key);
        if !authorized || meta.get("generation")?.is_none() {
            return Ok(None);
        }
        for table in [PENDING, OUTBOX] {
            match read.open_table(table) {
                Ok(table) if !table.is_empty()? => return Ok(None),
                Ok(_) | Err(redb::TableError::TableDoesNotExist(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let mut baseline = crate::workspace::Manifest::new();
        for row in read.open_table(BASELINE)?.iter()? {
            let (path, entry) = row?;
            ensure!(valid_path(path.value()), "invalid journal baseline path");
            baseline.insert(path.value().into(), serde_json::from_slice(entry.value())?);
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
        let (parent, legacy) = state_directories()?;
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
        if let Some(legacy) = legacy
            && missing(&path)?
            && !missing(&legacy.join(&name))?
        {
            let previous = legacy.canonicalize()?;
            ensure!(
                !previous.starts_with(local.physical_path()),
                "legacy application state must be outside the synchronized root"
            );
            let old = Dir::open_ambient_dir(previous, ambient_authority())?;
            let new = Dir::open_ambient_dir(&parent, ambient_authority())?;
            ensure!(
                old.symlink_metadata(&name)?.is_file(),
                "legacy journal must be a regular file"
            );
            rename_entry(&old, &name, &new, &name, false).context("migrate recovery journal")?;
            sync_dir(&new)?;
            sync_dir(&old)?;
        }
        let db = shared_database(&path, true)?;
        let binding = Binding {
            peer: peer.to_owned(),
            peer_keys: peer_keys.map(str::to_owned),
            ignore: ignore.to_vec(),
        };
        let read = db.begin_read()?;
        let mut baseline = Baseline::default();
        let (old, last_generation) = match read.open_table(META) {
            Ok(table) => {
                let binding = table
                    .get("binding")?
                    .map(|value| serde_json::from_slice::<Binding>(value.value()))
                    .transpose()?;
                let generation = table
                    .get("generation")?
                    .map(|value| serde_json::from_slice::<u64>(value.value()))
                    .transpose()?;
                (binding, generation)
            }
            Err(redb::TableError::TableDoesNotExist(_)) => (None, None),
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
                    ensure!(valid_path(path.value()), "invalid journal baseline path");
                    baseline.files.insert(
                        path.value().to_owned(),
                        serde_json::from_slice(entry.value()).or_else(|_| {
                            serde_json::from_slice::<Snapshot>(entry.value()).map(Entry::File)
                        })?,
                    );
                }
            }
            for row in read.open_table(PENDING)?.iter()? {
                let (path, entry) = row?;
                let path = path.value();
                ensure!(valid_path(path), "invalid journal path");
                if !entry.value().is_empty() {
                    let operation: Operation = serde_json::from_slice(entry.value())?;
                    ensure!(
                        operation.path == path
                            && operation.root == local.id
                            && valid_id(&operation.id),
                        "invalid journal operation"
                    );
                    if bound && binding.peer_keys.is_some() && local.check_path(path).is_ok() {
                        baseline.receipt_candidates.push(operation.clone());
                    }
                    if operation.streaming || operation.resume_resolution {
                        if local.check_path(path).is_ok() {
                            baseline.retry.insert(path.to_owned(), operation);
                        }
                        continue;
                    }
                }
                if local.check_path(path).is_ok() {
                    baseline.pending.insert(path.to_owned());
                }
            }
        } else if old.is_none() && peer_keys.is_none() {
            baseline = local.legacy_baseline(peer, ignore)?;
        }
        drop(read);
        Ok((
            Self {
                db,
                path,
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
            let bytes = serde_json::to_vec(&self.binding)?;
            let mut meta = txn.open_table(META)?;
            meta.insert("binding", bytes.as_slice())?;
            meta.remove("generation")?;
            meta.remove("peer_checkpoint")?;
            meta.remove("confirmed_at")?;
            watch::reset(txn)?;
            txn.delete_table(BASELINE)?;
            txn.delete_table(ORIGINS)?;
            txn.delete_table(OUTBOX)?;
            txn.delete_table(OUTBOX_ORIGIN)?;
            let mut table = txn.open_table(BASELINE)?;
            for (path, file) in &baseline.files {
                let encoded = serde_json::to_vec(file)?;
                table.insert(path.as_str(), encoded.as_slice())?;
            }
            // Pending entries from a different peer must not be interpreted as operations
            // against the newly attached replica. Preserve uncertainty for the same peer.
            let mut pending = txn.open_table(PENDING)?;
            pending.retain(|path, _| {
                baseline.pending.contains(path) || baseline.retry.contains_key(path)
            })?;
            for path in &baseline.pending {
                if pending.get(path.as_str())?.is_none() {
                    // Previous versions did not record operation details.
                    pending.insert(path.as_str(), &[][..])?;
                }
            }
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
            let origins = optional_table(&txn, if full { ORIGINS } else { OUTBOX_ORIGIN })?;
            let queued_origins = if full {
                optional_table(&txn, OUTBOX_ORIGIN)?
            } else {
                None
            };
            transmit(
                count,
                &mut table.iter()?.map(|entry| {
                    let (path, value) = entry?;
                    let value = if value.value().is_empty() {
                        None
                    } else {
                        Some(serde_json::from_slice(value.value())?)
                    };
                    let origin = stored_origin(queued_origins.as_ref(), path.value())?
                        .or(stored_origin(origins.as_ref(), path.value())?)
                        .unwrap_or_default();
                    Ok((path.value().to_owned(), value, origin))
                }),
            )?;
        }
        let txn = self.db.begin_write()?;
        {
            let queued = txn.open_table(OUTBOX_ORIGIN)?;
            let mut origins = txn.open_table(ORIGINS)?;
            let files = txn.open_table(BASELINE)?;
            if let Some(mut readers) = watch::Readers::load(&txn)? {
                for row in txn
                    .open_table(if full { BASELINE } else { OUTBOX })?
                    .iter()?
                {
                    let (path, value) = row?;
                    let origin = match queued.get(path.value())? {
                        None if full => origins.get(path.value())?,
                        queued => queued,
                    };
                    readers.record(
                        path.value(),
                        value.value(),
                        ChangeOrigin::from_bits(origin.map_or(0, |origin| origin.value())),
                    )?;
                }
                if full {
                    for row in txn.open_table(OUTBOX)?.iter()? {
                        let (path, value) = row?;
                        if value.value().is_empty() {
                            let origin =
                                queued.get(path.value())?.map_or(0, |origin| origin.value());
                            readers.record(path.value(), &[], ChangeOrigin::from_bits(origin))?;
                        }
                    }
                    readers.reconcile_missing(&files)?;
                }
            }
            for row in queued.iter()? {
                let (path, origin) = row?;
                if files.get(path.value())?.is_some() {
                    origins.insert(path.value(), origin.value())?;
                } else {
                    origins.remove(path.value())?;
                }
            }
        }
        txn.delete_table(OUTBOX)?;
        txn.delete_table(OUTBOX_ORIGIN)?;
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
            txn.delete_table(ORIGINS)?;
        }
        {
            let mut files = txn.open_table(BASELINE)?;
            let mut origins = txn.open_table(ORIGINS)?;
            for entry in entries {
                let (path, value, origin) = entry?;
                if let Some(value) = value {
                    let encoded = serde_json::to_vec(&value)?;
                    if let Some(readers) = &mut readers {
                        readers.record(&path, &encoded, origin)?;
                    }
                    files.insert(path.as_str(), encoded.as_slice())?;
                    origins.insert(path.as_str(), origin as u8)?;
                } else {
                    if let Some(readers) = &mut readers {
                        readers.record(&path, &[], origin)?;
                    }
                    files.remove(path.as_str())?;
                    origins.remove(path.as_str())?;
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

    pub fn prepare(&mut self, baseline: &Baseline, operations: &[Operation]) -> Result<()> {
        let txn = self.db.begin_write()?;
        self.bind(&txn, baseline)?;
        write_pending(&txn, operations)?;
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
            let mut origins = self
                .replicate
                .then(|| txn.open_table(OUTBOX_ORIGIN))
                .transpose()?;
            for (path, file) in records {
                if let Some(origins) = &mut origins {
                    let operation = pending
                        .get(path.as_str())?
                        .filter(|entry| !entry.value().is_empty())
                        .map(|entry| serde_json::from_slice::<Operation>(entry.value()))
                        .transpose()?;
                    let mut origin = match operation
                        .filter(|op| !op.resume_resolution && op.after == file)
                        .map(|op| op.action)
                    {
                        Some(Action::Send) => ChangeOrigin::Local,
                        Some(Action::Receive) => ChangeOrigin::Peer,
                        _ => ChangeOrigin::Unknown,
                    };
                    if let Some(previous) = origins.get(path.as_str())? {
                        origin = ChangeOrigin::from_bits(previous.value()).merge(origin);
                    }
                    origins.insert(path.as_str(), origin as u8)?;
                }
                if let Some(file) = file {
                    let encoded = serde_json::to_vec(&file)?;
                    files.insert(path.as_str(), encoded.as_slice())?;
                    if let Some(outbox) = &mut outbox {
                        outbox.insert(path.as_str(), encoded.as_slice())?;
                    }
                    baseline.files.insert(path.clone(), file);
                } else {
                    files.remove(path.as_str())?;
                    if let Some(outbox) = &mut outbox {
                        outbox.insert(path.as_str(), &[][..])?;
                    }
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
            write_pending(&txn, next)?;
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

fn stored_origin(
    table: Option<&redb::ReadOnlyTable<&str, u8>>,
    path: &str,
) -> Result<Option<ChangeOrigin>> {
    Ok(match table {
        Some(table) => table
            .get(path)?
            .map(|entry| ChangeOrigin::from_bits(entry.value())),
        None => None,
    })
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

fn write_pending(txn: &WriteTransaction, operations: &[Operation]) -> Result<()> {
    let mut table = txn.open_table(PENDING)?;
    for operation in operations {
        let bytes = serde_json::to_vec(operation)?;
        table.insert(operation.path.as_str(), bytes.as_slice())?;
    }
    Ok(())
}

fn missing(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

pub fn state_directory() -> Result<PathBuf> {
    state_directories().map(|(directory, _)| directory)
}

fn state_directories() -> Result<(PathBuf, Option<PathBuf>)> {
    let (directory, legacy) = if let Some(path) = std::env::var_os("FILEROACH_STATE_DIR") {
        (PathBuf::from(path), None)
    } else {
        let (parent, legacy_name) = if let Some(path) = std::env::var_os("XDG_STATE_HOME") {
            (PathBuf::from(path), "bento")
        } else {
            let home = PathBuf::from(
                std::env::var_os("HOME")
                    .context("find Fileroach application state: HOME is unset")?,
            );
            if cfg!(target_os = "macos") {
                (home.join("Library/Application Support"), "Bento")
            } else {
                (home.join(".local/state"), "bento")
            }
        };
        let legacy = std::env::var_os("BENTO_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| parent.join(legacy_name));
        (parent.join("fileroach"), Some(legacy))
    };
    ensure!(
        directory.is_absolute() && legacy.as_ref().is_none_or(|path| path.is_absolute()),
        "Fileroach application state directory must be absolute"
    );
    Ok((directory, legacy))
}
