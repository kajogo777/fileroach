//! Durable reader state lives in the same transaction as the checkpoint it describes.
use super::{BASELINE, META, OUTBOX};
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
const NEXT: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_next");
const OFFER: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_offer");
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
    pub fn load(tx: &'txn WriteTransaction, full: bool) -> Result<Option<Self>> {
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
        let known = tx.open_table(KNOWN)?;
        let mut pending = tx.open_table(NEXT)?;
        if full {
            // Paths omitted by the full checkpoint have been deleted. Entries
            // present in the incoming snapshot replace these provisional deletions.
            pending.retain(|_, _| false)?;
            for row in known.iter()? {
                let (key, _) = row?;
                pending.insert(key.value(), &[][..])?;
            }
        }
        Ok(Some(Self {
            filters: rows,
            known,
            pending,
        }))
    }

    pub fn record(&mut self, path: &str, value: &[u8]) -> Result<()> {
        for (id, filter) in &self.filters {
            if !filter.is_empty() && filter != path {
                continue;
            }
            let key = format!("{id}/{path}");
            let previous = self.known.get(key.as_str())?;
            if previous.as_ref().map_or(&[][..], |v| v.value()) == value {
                self.pending.remove(key.as_str())?;
            } else {
                self.pending.insert(key.as_str(), value)?;
            }
        }
        Ok(())
    }
}

impl WatchSource {
    pub fn matches_root(&self, root: &std::path::Path) -> Result<bool> {
        Ok(crate::workspace_replica_id(root)?.as_ref() == Some(&self.replica))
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
    pub fn authorize(mut self, names: (&str, &str), ignores: &[crate::IgnoreRule]) -> Result<Self> {
        self.mapping = Self::mapping(&self.binding, names, ignores)?;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        {
            let mut meta = tx.open_table(META)?;
            if meta
                .get("watch_mapping")?
                .is_some_and(|v| v.value() == self.mapping)
            {
                return Ok(self);
            }
            reset(&tx)?;
            meta.insert("watch_mapping", self.mapping.as_slice())?;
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
    ) -> Result<Option<Self>> {
        use redb::ReadableDatabase;
        let Some(replica) = crate::workspace_replica_id(root)? else {
            return Ok(None);
        };
        let path = super::state_directory()?.join(format!("replica-{replica}.redb"));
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

    pub fn forget(&self, root: &str, path: Option<&str>, consumer: Option<&str>) -> Result<()> {
        let key = Self::lookup_key(root, path, consumer)?;
        let db = super::shared_database(&self.path, false)?;
        let tx = db.begin_write()?;
        ensure!(self.current(&tx)?, "watch root mapping changed");
        if let Some(id) = tx.open_table(LOOKUP)?.remove(key.as_str())? {
            let id = id.value();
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
                    let table = if from_now { KNOWN } else { NEXT };
                    tx.open_table(table)?
                        .insert(format!("{id}/{path}").as_str(), value.value())?;
                }
            } else {
                let mut known = tx.open_table(KNOWN)?;
                for row in baseline.iter()? {
                    let (path, value) = row?;
                    known.insert(format!("{id}/{}", path.value()).as_str(), value.value())?;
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
                let version: Option<Entry> = if value.value().is_empty() {
                    None
                } else {
                    Some(serde_json::from_slice(value.value())?)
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
                if value.value().is_empty() {
                    known.remove(key.as_str())?;
                } else {
                    known.insert(key.as_str(), value.value())?;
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
