//! Durable reader state lives in the same transaction as the checkpoint it describes.
use super::{BASELINE, META, OUTBOX, split_record, with_origin};
use crate::{
    Entry,
    workspace::{random_id, valid_path},
};
use anyhow::{Context, Result, ensure};
use redb::{ReadableTable, ReadableTableMetadata, Table, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;

// KNOWN holds the version at the end of the last offered batch. NEXT holds only
// the net differences from KNOWN. An outstanding offer remains immutable until ack.
const FILTER: TableDefinition<&str, &str> = TableDefinition::new("watch_filter");
const KNOWN: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_known");
pub(super) const NEXT: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_next");
pub(super) const OFFER: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_offer");
const LOOKUP: TableDefinition<&str, &str> = TableDefinition::new("watch_cursor");
const ACK: TableDefinition<&str, u64> = TableDefinition::new("watch_ack");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchBatch {
    pub token: String,
    pub changes: Vec<WatchChange>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatchChange {
    pub path: String,
    pub action: String,
    pub version: Option<Entry>,
    #[serde(default)]
    pub origin: ChangeOrigin,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeOrigin {
    #[default]
    Unknown = 0,
    Local = 1,
    Peer = 2,
    Both = 3,
}

impl ChangeOrigin {
    pub(super) fn from_bits(value: u8) -> Self {
        match value {
            1 => Self::Local,
            2 => Self::Peer,
            3 => Self::Both,
            _ => Self::Unknown,
        }
    }

    pub(super) fn merge(self, other: Self) -> Self {
        if self == Self::Both || other == Self::Both {
            Self::Both
        } else if self == Self::Unknown || other == Self::Unknown {
            Self::Unknown
        } else {
            Self::from_bits(self as u8 | other as u8)
        }
    }

    pub(crate) fn reversed(self) -> Self {
        match self {
            Self::Local => Self::Peer,
            Self::Peer => Self::Local,
            other => other,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ObservedPeerPolicy {
    pub direction: crate::Direction,
    pub ignore: Vec<crate::IgnoreRule>,
}

#[derive(Deserialize, Serialize)]
struct PolicyRecord {
    names: (String, String),
    peer_key: [u8; 32],
    policy: ObservedPeerPolicy,
}

pub fn last_peer_policy(
    root: &std::path::Path,
    names: (&str, &str),
    peer_key: [u8; 32],
) -> Result<Option<ObservedPeerPolicy>> {
    use redb::ReadableDatabase;
    let Some(replica) = crate::workspace_replica_id(root)? else {
        return Ok(None);
    };
    let Some(db) = super::read_only_journal(&replica)? else {
        return Ok(None);
    };
    read_policy(&db.begin_read()?, &replica, names, peer_key)
}

/// Offline recovery may follow a crash in the journal transaction. Unlike a
/// status query it can take the writer lock to let redb repair an existing
/// journal. Recheck the saved authorization before reading or installing data.
pub fn delivery_peer_policy(
    root: &std::path::Path,
    names: (&str, &str),
    peer_key: [u8; 32],
) -> Result<Option<ObservedPeerPolicy>> {
    use redb::ReadableDatabase;
    let Some(replica) = crate::workspace_replica_id(root)? else {
        return Ok(None);
    };
    if let Some(db) = super::read_only_journal(&replica)? {
        return read_policy(&db.begin_read()?, &replica, names, peer_key);
    }
    let db = super::shared_database(&super::journal_file(&replica)?, false)?;
    read_policy(&db.begin_read()?, &replica, names, peer_key)
}

fn read_policy(
    tx: &redb::ReadTransaction,
    replica: &str,
    names: (&str, &str),
    peer_key: [u8; 32],
) -> Result<Option<ObservedPeerPolicy>> {
    let Some(meta) = super::optional_table(tx, META)? else {
        return Ok(None);
    };
    super::check_format(&meta, replica)?;
    let Some(value) = meta.get("observed_policy")? else {
        return Ok(None);
    };
    let saved: PolicyRecord = serde_json::from_slice(value.value())?;
    Ok(
        (saved.peer_key == peer_key && (saved.names.0.as_str(), saved.names.1.as_str()) == names)
            .then_some(saved.policy),
    )
}

pub enum WatchRead {
    Registered(String),
    Batch(WatchBatch),
}

#[derive(Clone)]
pub struct WatchSource {
    pub(super) path: PathBuf,
    pub(super) binding: Vec<u8>,
    pub(super) replica: String,
    pub(super) mapping: Vec<u8>,
}

pub(super) fn reset(tx: &WriteTransaction) -> Result<()> {
    tx.delete_table(FILTER)?;
    tx.delete_table(KNOWN)?;
    tx.delete_table(NEXT)?;
    tx.delete_table(OFFER)?;
    tx.delete_table(ACK)?;
    Ok(())
}

fn keys(id: &str) -> std::ops::Range<String> {
    format!("{id}/")..format!("{id}0")
}

pub(super) struct Readers<'txn> {
    filters: Vec<(String, String)>,
    known: Table<'txn, &'static str, &'static [u8]>,
    pending: Table<'txn, &'static str, &'static [u8]>,
}

impl<'txn> Readers<'txn> {
    pub fn load(tx: &'txn WriteTransaction) -> Result<Option<Self>> {
        let rows = tx
            .open_table(FILTER)?
            .iter()?
            .map(|r| {
                let (id, filter) = r?;
                Ok((id.value().to_owned(), filter.value().to_owned()))
            })
            .collect::<Result<Vec<_>>>()?;
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            filters: rows,
            known: tx.open_table(KNOWN)?,
            pending: tx.open_table(NEXT)?,
        }))
    }

    pub fn reconcile_missing(
        &mut self,
        files: &impl ReadableTable<&'static str, &'static [u8]>,
    ) -> Result<()> {
        let mut missing = std::collections::BTreeSet::new();
        for table in [&self.known, &self.pending] {
            for row in table.iter()? {
                let (key, _) = row?;
                let path = key.value().split_once('/').context("invalid watch key")?.1;
                if files.get(path)?.is_none() {
                    missing.insert(path.to_owned());
                }
            }
        }
        for path in missing {
            self.record(&path, &[], ChangeOrigin::Unknown)?;
        }
        Ok(())
    }

    pub fn record(&mut self, path: &str, value: &[u8], origin: ChangeOrigin) -> Result<()> {
        for (id, filter) in &self.filters {
            if !filter.is_empty() && filter != path {
                continue;
            }
            let key = format!("{id}/{path}");
            let previous = self.known.get(key.as_str())?;
            if previous.as_ref().map_or(&[][..], |v| v.value()) == value {
                self.pending.remove(key.as_str())?;
            } else {
                let origin = if let Some(previous) = self.pending.get(key.as_str())? {
                    let (saved, bytes) = split_record(previous.value())?;
                    if bytes == value {
                        continue;
                    }
                    saved.merge(origin)
                } else {
                    origin
                };
                self.pending
                    .insert(key.as_str(), with_origin(origin, value).as_slice())?;
            }
        }
        Ok(())
    }
}

impl WatchSource {
    pub fn matches_root(&self, root: &std::path::Path) -> Result<bool> {
        Ok(crate::workspace_replica_id(root)?.as_ref() == Some(&self.replica))
    }
    pub fn recovery_work(&self) -> Result<Option<super::RecoveryWork>> {
        use redb::ReadableDatabase;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_read()?;
        let Some(meta) = super::optional_table(&tx, META)? else {
            return Ok(None);
        };
        if meta
            .get("binding")?
            .is_none_or(|binding| binding.value() != self.binding)
        {
            return Ok(None);
        }
        Ok(Some(super::RecoveryWork::read(&tx)?))
    }

    pub fn same_scope(&self, other: &Self) -> bool {
        self.replica == other.replica && self.mapping == other.mapping
    }

    fn mapping(
        binding: &[u8],
        names: (&str, &str),
        ignores: &[crate::IgnoreRule],
    ) -> Result<Vec<u8>> {
        let mut rules: Vec<_> = ignores.iter().collect();
        rules.sort_unstable();
        rules.dedup();
        Ok(Sha256::digest(serde_json::to_vec(&(binding, names, rules))?).to_vec())
    }

    /// Record the root names authorized during this handshake before serving offline readers.
    pub fn authorize(
        mut self,
        names: (&str, &str),
        ignores: &[crate::IgnoreRule],
        peer_key: [u8; 32],
        policy: &ObservedPeerPolicy,
    ) -> Result<Self> {
        self.mapping = Self::mapping(&self.binding, names, ignores)?;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        {
            let mut meta = tx.open_table(META)?;
            let mapping_changed = meta
                .get("watch_mapping")?
                .is_none_or(|v| v.value() != self.mapping);
            if mapping_changed {
                reset(&tx)?;
                meta.insert("watch_mapping", self.mapping.as_slice())?;
            }
            let policy = serde_json::to_vec(&PolicyRecord {
                names: (names.0.into(), names.1.into()),
                peer_key,
                policy: policy.clone(),
            })?;
            if !mapping_changed
                && meta
                    .get("observed_policy")?
                    .is_some_and(|v| v.value() == policy)
            {
                return Ok(self);
            }
            meta.insert("observed_policy", policy.as_slice())?;
        }
        tx.commit()?;
        Ok(self)
    }

    fn current(&self, tx: &WriteTransaction) -> Result<bool> {
        let meta = tx.open_table(META)?;
        Ok(meta
            .get("binding")?
            .is_some_and(|b| b.value() == self.binding)
            && meta
                .get("watch_mapping")?
                .is_some_and(|m| m.value() == self.mapping))
    }

    pub fn restore(
        root: &std::path::Path,
        local_key: &[u8; 32],
        remote_key: &[u8; 32],
        names: (&str, &str),
        ignores: &[crate::IgnoreRule],
        journal_directory: Option<&std::path::Path>,
    ) -> Result<Option<Self>> {
        use redb::ReadableDatabase;
        let Some(replica) = crate::workspace_replica_id(root)? else {
            return Ok(None);
        };
        let parent = match journal_directory {
            Some(path) => path.to_owned(),
            None => super::state_directory()?,
        };
        let path = parent.join(format!("replica-{replica}.redb"));
        if !path.try_exists()? {
            return Ok(None);
        }
        let db = super::shared_database(&path, false)?;
        let tx = db.begin_read()?;
        let meta = match tx.open_table(META) {
            Ok(meta) => meta,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        super::check_format(&meta, &replica)?;
        let Some(record) = meta.get("binding")? else {
            return Ok(None);
        };
        let binding: super::Binding = serde_json::from_slice(record.value())?;
        let expected = format!("{}:{}", hex::encode(local_key), hex::encode(remote_key));
        let mapping = Self::mapping(record.value(), names, ignores)?;
        if binding.peer_keys.as_ref() != Some(&expected)
            || meta
                .get("watch_mapping")?
                .is_none_or(|v| v.value() != mapping)
        {
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            replica,
            binding: record.value().to_vec(),
            mapping,
        }))
    }

    fn lookup_key(root: &str, path: Option<&str>, consumer: Option<&str>) -> Result<String> {
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
            root, path, consumer,
        ))?)))
    }

    pub fn forget(
        &self,
        root: &str,
        path: Option<&str>,
        consumer: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<()> {
        let key = Self::lookup_key(root, path, consumer)?;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        ensure!(self.current(&tx)?, "watch root mapping changed");
        if let Some(id) = tx.open_table(LOOKUP)?.remove(key.as_str())? {
            let id = id.value();
            ensure!(
                cursor.is_none_or(|expected| id == expected),
                "watch cursor was replaced"
            );
            let range = keys(id);
            for table in [KNOWN, NEXT] {
                tx.open_table(table)?
                    .retain_in::<&str, _>(range.start.as_str()..range.end.as_str(), |_, _| false)?;
            }
            tx.open_table(FILTER)?.remove(id)?;
            tx.open_table(OFFER)?.remove(id)?;
            tx.open_table(ACK)?.remove(id)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return the durable cursor on registration, or its next delivery when resuming.
    pub fn read(
        &self,
        root: &str,
        path: Option<&str>,
        consumer: Option<&str>,
        from_now: bool,
        cursor: Option<&str>,
    ) -> Result<Option<WatchRead>> {
        ensure!(path.is_none_or(valid_path), "invalid watch path");
        ensure!(
            consumer.is_none_or(|s| !s.is_empty() && s.len() <= 128),
            "invalid consumer name"
        );
        let key = Self::lookup_key(root, path, consumer)?;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        if !self.current(&tx)? {
            return Ok(None);
        }
        let saved = tx
            .open_table(LOOKUP)?
            .get(key.as_str())?
            .map(|v| v.value().to_owned());
        ensure!(
            cursor.is_none() || cursor == saved.as_deref(),
            "watch scope changed; start a new watch for this replica"
        );
        let new = saved.is_none();
        let id = match saved {
            Some(id) => {
                ensure!(
                    tx.open_table(FILTER)?.get(id.as_str())?.is_some(),
                    "watch scope changed; inspect current status and use watch --forget before starting a new cursor"
                );
                id
            }
            None => random_id()?,
        };
        if new {
            // BASELINE can already contain coordinator work waiting for the other peer.
            let pending = {
                let outbox = tx.open_table(OUTBOX)?;
                match path {
                    Some(path) => outbox.get(path)?.is_some(),
                    None => !outbox.is_empty()?,
                }
            };
            if pending {
                return Ok(None);
            }
            let mut filters = tx.open_table(FILTER)?;
            ensure!(
                filters.len()? < 64,
                "replica already has 64 watch subscriptions"
            );
            tx.open_table(LOOKUP)?.insert(key.as_str(), id.as_str())?;
            filters.insert(id.as_str(), path.unwrap_or(""))?;
            let baseline = tx.open_table(BASELINE)?;
            if let Some(path) = path {
                if let Some(value) = baseline.get(path)? {
                    let key = format!("{id}/{path}");
                    if from_now {
                        tx.open_table(KNOWN)?
                            .insert(key.as_str(), split_record(value.value())?.1)?;
                    } else {
                        tx.open_table(NEXT)?.insert(key.as_str(), value.value())?;
                    }
                }
            } else {
                let mut known = tx.open_table(KNOWN)?;
                for row in baseline.iter()? {
                    let (path, value) = row?;
                    known.insert(
                        format!("{id}/{}", path.value()).as_str(),
                        split_record(value.value())?.1,
                    )?;
                }
            }
        }
        if cursor.is_none() {
            if new {
                tx.commit()?;
            }
            return Ok(Some(WatchRead::Registered(id)));
        }
        if let Some(offer) = tx.open_table(OFFER)?.get(id.as_str())? {
            return Ok(Some(WatchRead::Batch(serde_json::from_slice(
                offer.value(),
            )?)));
        }
        let mut changes = Vec::new();
        {
            let mut next = tx.open_table(NEXT)?;
            let mut known = tx.open_table(KNOWN)?;
            let mut size = 0;
            for row in next
                .range::<&str>(keys(&id).start.as_str()..keys(&id).end.as_str())?
                .take(64)
            {
                let (key, value) = row?;
                let path = key
                    .value()
                    .split_once('/')
                    .context("invalid watch key")?
                    .1
                    .to_owned();
                let (origin, bytes) = split_record(value.value())?;
                let version: Option<Entry> = if bytes.is_empty() {
                    None
                } else {
                    Some(super::decode_entry(&path, bytes)?)
                };
                let action = if version.is_none() {
                    "deleted"
                } else if known.get(key.value())?.is_some() {
                    "modified"
                } else {
                    "added"
                };
                size += path.len() + value.value().len();
                changes.push(WatchChange {
                    path,
                    action: action.into(),
                    version,
                    origin,
                });
                if size >= 64 * 1024 {
                    break;
                }
            }
            for change in &changes {
                let key = format!("{id}/{}", change.path);
                let value = next
                    .remove(key.as_str())?
                    .context("missing pending watch entry")?;
                let (_, bytes) = split_record(value.value())?;
                if bytes.is_empty() {
                    known.remove(key.as_str())?;
                } else {
                    known.insert(key.as_str(), bytes)?;
                }
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let sequence = tx
            .open_table(ACK)?
            .get(id.as_str())?
            .map_or(0, |v| v.value())
            .checked_add(1)
            .context("watch cursor exhausted")?;
        let batch = WatchBatch {
            token: format!("{id}.{sequence}"),
            changes,
        };
        tx.open_table(OFFER)?
            .insert(id.as_str(), serde_json::to_vec(&batch)?.as_slice())?;
        tx.commit()?;
        Ok(Some(WatchRead::Batch(batch)))
    }

    pub fn ack(&self, token: &str) -> Result<bool> {
        let (id, sequence) = token.split_once('.').context("invalid watch token")?;
        let sequence = sequence.parse::<u64>()?;
        ensure!(
            crate::workspace::valid_id(id) && sequence > 0,
            "invalid watch token"
        );
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        if !self.current(&tx)? {
            return Ok(false);
        }
        if tx
            .open_table(ACK)?
            .get(id)?
            .is_some_and(|last| last.value() >= sequence)
        {
            return Ok(true);
        }
        let mut offers = tx.open_table(OFFER)?;
        let Some(offer) = offers.get(id)? else {
            return Ok(false);
        };
        let batch: WatchBatch = serde_json::from_slice(offer.value())?;
        drop(offer);
        ensure!(batch.token == token, "stale watch token");
        offers.remove(id)?;
        drop(offers);
        tx.open_table(ACK)?.insert(id, sequence)?;
        tx.commit()?;
        Ok(true)
    }
}
