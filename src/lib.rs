//! Filesystem reconciliation over an authenticated, bidirectional byte stream.
#[cfg(not(unix))]
compile_error!("Bento currently supports Unix filesystems");

mod delta;
mod journal;
mod observer;
mod protocol;
mod workspace;

use anyhow::{Context, Result, ensure};
use journal::{Baseline, Journal, Operation};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    os::fd::{AsFd, BorrowedFd},
    path::Path,
};
use workspace::{Incoming, Manifest, Workspace, random_id};

const BULK_THRESHOLD: u64 = 8 * 1024 * 1024;

pub use protocol::{Peer, serve, serve_stdio};
pub use workspace::{ContentId, DEFAULT_IGNORES, Entry, Snapshot};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Both,
    Send,
    Receive,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Send,
    Receive,
    Conflict,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Change {
    pub path: String,
    pub action: Action,
    pub delete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict: Option<Conflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<Capture>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Capture {
    Available { hex: String },
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Conflict {
    pub common: Option<Entry>,
    pub local: Option<Entry>,
    pub peer: Option<Entry>,
}

pub struct SyncSession<R, W> {
    local: Workspace,
    peer: Peer<R, W>,
    direction: Direction,
    baseline: Baseline,
    journal: Journal,
    usable: bool,
    initial: bool,
    conflicts: BTreeMap<String, Conflict>,
    bulk: Option<Bulk>,
    deferred: BTreeSet<String>,
    capture: bool,
}

impl<R: BufRead, W: Write> SyncSession<R, W> {
    pub fn new(
        root: &Path,
        peer: Peer<R, W>,
        ignore: &[String],
        direction: Direction,
    ) -> Result<Self> {
        Self::new_root(root, peer, None, ignore, direction)
    }

    pub fn new_root(
        root: &Path,
        mut peer: Peer<R, W>,
        remote_root: Option<&str>,
        ignore: &[String],
        direction: Direction,
    ) -> Result<Self> {
        let local = Workspace::open(root, ignore)?;
        let (id, generation) = peer.hello(ignore, remote_root)?;
        ensure!(
            id != local.id,
            "both endpoints identify as the same replica"
        );
        let (journal, baseline) = Journal::open(&local, &id, generation, ignore)?;
        Ok(Self {
            local,
            peer,
            direction,
            baseline,
            journal,
            usable: true,
            initial: true,
            conflicts: BTreeMap::new(),
            bulk: None,
            deferred: BTreeSet::new(),
            capture: false,
        })
    }

    /// Reconcile a scanned revision. A failed round closes this session to further use.
    pub fn sync(&mut self, dry_run: bool) -> Result<Vec<Change>> {
        self.run_round(dry_run, true, true)
    }

    fn run_round(&mut self, dry_run: bool, verify: bool, scan_peer: bool) -> Result<Vec<Change>> {
        ensure!(self.usable, "open a new peer session after a failed sync");
        let result = self.sync_round(dry_run, verify, scan_peer);
        self.usable = result.is_ok();
        result
    }

    fn sync_round(&mut self, dry_run: bool, verify: bool, scan_peer: bool) -> Result<Vec<Change>> {
        let mut completed = Vec::new();
        while verify && self.bulk.is_some() {
            if let Some(change) = self.advance_bulk()? {
                completed.push(change);
            }
        }
        let local_dirty = self.local.refresh(verify)?;
        let remote_dirty = if self.initial || verify || scan_peer {
            self.peer.scan(verify)?
        } else {
            BTreeSet::new()
        };
        let local = &self.local.manifest;
        let remote = &self.peer.manifest;
        let paths: BTreeSet<_> = if self.initial || verify {
            local
                .keys()
                .chain(remote.keys())
                .chain(self.baseline.files.keys())
                .chain(self.baseline.pending.iter())
                .chain(self.baseline.retry.keys())
                .collect()
        } else {
            local_dirty
                .keys()
                .chain(remote_dirty.iter())
                .chain(self.conflicts.keys())
                .chain(self.deferred.iter())
                .collect()
        };
        let mut records = BTreeMap::new();
        let mut changes = Vec::new();
        let mut transfers = Vec::new();

        for path in paths {
            if self
                .bulk
                .as_ref()
                .is_some_and(|bulk| bulk.operation.path == *path)
            {
                continue;
            }
            let l = local.get(path);
            let r = remote.get(path);
            let ancestor = self.baseline.files.get(path);
            if l == r && l != Some(&Entry::Unsupported) {
                if l != ancestor
                    || self.baseline.pending.contains(path)
                    || self.baseline.retry.contains_key(path)
                {
                    records.insert(path.clone(), l.cloned());
                }
                continue;
            }
            let action = if self.baseline.pending.contains(path) {
                // The previous connection ended without recording an outcome.
                Action::Conflict
            } else {
                reconcile(path, local, remote, l, r, ancestor, self.direction)
            };
            let (source, destination) = match action {
                Action::Send => (l, r),
                Action::Receive => (r, l),
                Action::Conflict => (None, None),
            };
            let operation_id = if action != Action::Conflict && !dry_run {
                let id = self
                    .baseline
                    .retry
                    .get(path)
                    .filter(|old| {
                        old.action == action
                            && old.before.as_ref() == destination
                            && old.after.as_ref() == source
                    })
                    .map(|old| Ok(old.id.clone()))
                    .unwrap_or_else(random_id)?;
                transfers.push(Operation {
                    id: id.clone(),
                    streaming: false,
                    root: self.local.id.clone(),
                    path: path.clone(),
                    action,
                    after: source.cloned(),
                    before: destination.cloned(),
                });
                Some(id)
            } else {
                None
            };
            let conflict = (action == Action::Conflict).then(|| Conflict {
                common: ancestor.cloned(),
                local: l.cloned(),
                peer: r.cloned(),
            });
            changes.push(Change {
                path: path.clone(),
                action,
                delete: action != Action::Conflict && source.is_none(),
                conflict,
                operation_id,
                before: destination.cloned(),
                after: source.cloned(),
                capture: None,
            });
        }

        self.deferred.clear();
        let mut bulk = None;
        if !verify && !dry_run {
            transfers.retain(|operation| {
                let large = operation.before.is_none() &&
                    matches!(operation.after, Some(Entry::File(ref file)) if file.size >= BULK_THRESHOLD);
                if large {
                    if self.bulk.is_none() && bulk.is_none() {
                        bulk = Some(operation.clone());
                    } else {
                        self.deferred.insert(operation.path.clone());
                    }
                }
                !large
            });
            changes.retain(|change| {
                !self.deferred.contains(&change.path)
                    && bulk.as_ref().is_none_or(|bulk| bulk.path != change.path)
            });
        }
        // Empty directories are created above their contents and removed after their descendants.
        transfers.sort_by(|left, right| {
            let left_delete = left.after.is_none();
            let right_delete = right.after.is_none();
            left_delete.cmp(&right_delete).then_with(|| {
                if left_delete {
                    right.path.cmp(&left.path)
                } else {
                    left.path.cmp(&right.path)
                }
            })
        });
        if !transfers.is_empty() {
            self.journal.prepare(&self.baseline, &transfers)?;
        }
        let mut index = 0;
        while index < transfers.len() {
            let transfer = &transfers[index];
            let mut end = index + 1;
            let result = if transfer.action == Action::Send
                && matches!(transfer.after, Some(Entry::File(_)))
            {
                end = index + upload_batch(&transfers[index..]);
                self.peer.put(&transfers[index..end], &self.local)
            } else {
                self.transfer(transfer)
            };
            if let Err(error) = result {
                self.journal
                    .finish(&mut self.baseline, records, &transfers[end..], None)?;
                return Err(error);
            }
            for transfer in &transfers[index..end] {
                self.update_after_apply(transfer);
                records.insert(transfer.path.clone(), transfer.after.clone());
            }
            index = end;
        }
        if !dry_run {
            let generation = if records.is_empty() {
                None
            } else {
                self.local.advance()?;
                Some(self.peer.barrier()?)
            };
            self.journal
                .finish(&mut self.baseline, records, &[], generation)?;
        }
        if let Some(operation) = bulk {
            self.begin_bulk(operation)?;
        }
        if let Some(change) = self.advance_bulk()? {
            completed.push(change);
        }
        if self.capture && !dry_run {
            let mut budget = 128 * 1024;
            for change in &mut changes {
                if let Some(Entry::File(file)) = change.after.as_ref() {
                    change.capture = Some(self.capture_file(&change.path, file, &mut budget));
                }
            }
        }
        changes.extend(completed);
        self.initial = false;
        self.conflicts = changes
            .iter()
            .filter_map(|change| {
                change
                    .conflict
                    .clone()
                    .map(|conflict| (change.path.clone(), conflict))
            })
            .collect();
        Ok(changes)
    }

    /// Include bounded, verified captures in successful change events.
    pub fn capture_small_files(&mut self, enabled: bool) {
        self.capture = enabled;
    }

    fn capture_file(&self, path: &str, file: &Snapshot, budget: &mut usize) -> Capture {
        use sha2::{Digest, Sha256};
        if file.size > 4096 || file.size as usize > *budget {
            return Capture::Unavailable;
        }
        let Ok(source) = self.local.open_file(path, file) else {
            return Capture::Unavailable;
        };
        let mut bytes = Vec::with_capacity(file.size as usize);
        if source.take(file.size).read_to_end(&mut bytes).is_err()
            || <[u8; 32]>::from(Sha256::digest(&bytes)) != file.hash.0
        {
            return Capture::Unavailable;
        }
        *budget -= bytes.len();
        Capture::Available {
            hex: hex::encode(bytes),
        }
    }

    pub fn has_pending(&self) -> bool {
        self.bulk.is_some() || !self.deferred.is_empty()
    }

    fn begin_bulk(&mut self, mut operation: Operation) -> Result<()> {
        operation.streaming = true;
        let file = bulk_file(&operation);
        let payload = if operation.action == Action::Send {
            let source = self.local.open_file(&operation.path, file)?;
            self.peer.begin_upload(&operation, file)?;
            BulkPayload::Send(source, 0)
        } else {
            BulkPayload::Receive(self.local.begin_incoming(&operation.path, file)?)
        };
        self.journal
            .prepare(&self.baseline, std::slice::from_ref(&operation))?;
        self.bulk = Some(Bulk { operation, payload });
        Ok(())
    }

    fn advance_bulk(&mut self) -> Result<Option<Change>> {
        let Some(mut bulk) = self.bulk.take() else {
            return Ok(None);
        };
        let operation = &mut bulk.operation;
        let file = bulk_file(operation);
        match &mut bulk.payload {
            BulkPayload::Send(source, offset) => {
                let mut buffer = [0; protocol::STREAM_CHUNK as usize];
                let count = (file.size - *offset).min(protocol::STREAM_CHUNK) as usize;
                source.read_exact(&mut buffer[..count])?;
                self.peer.upload_chunk(&operation.id, &buffer[..count])?;
                *offset += count as u64;
                if *offset != file.size {
                    self.bulk = Some(bulk);
                    return Ok(None);
                }
                operation.streaming = false;
                self.journal
                    .prepare(&self.baseline, std::slice::from_ref(operation))?;
                self.peer.finish_upload(&operation.id)?;
            }
            BulkPayload::Receive(target) => {
                let offset = target.bytes;
                let count = (file.size - offset).min(protocol::STREAM_CHUNK);
                self.peer
                    .read_chunk(&operation.path, file, offset, count, target)?;
                if target.bytes != file.size {
                    self.bulk = Some(bulk);
                    return Ok(None);
                }
                let BulkPayload::Receive(target) = bulk.payload else {
                    unreachable!()
                };
                let file = file.clone();
                operation.streaming = false;
                self.journal
                    .prepare(&self.baseline, std::slice::from_ref(operation))?;
                self.local
                    .finish_incoming(&operation.path, &file, None, target)?;
            }
        }
        self.update_after_apply(operation);
        self.local.advance()?;
        let generation = self.peer.barrier()?;
        self.journal.finish(
            &mut self.baseline,
            BTreeMap::from([(operation.path.clone(), operation.after.clone())]),
            &[],
            Some(generation),
        )?;
        // An observer may have recorded another source edit during streaming.
        self.deferred.insert(operation.path.clone());
        Ok(Some(Change {
            path: operation.path.clone(),
            action: operation.action,
            delete: false,
            conflict: None,
            operation_id: Some(operation.id.clone()),
            before: None,
            after: operation.after.clone(),
            capture: self.capture.then_some(Capture::Unavailable),
        }))
    }

    /// Resolve a reported file conflict after checking that both versions are unchanged.
    pub fn resolve(&mut self, path: &str, keep_local: bool) -> Result<()> {
        self.initial = true;
        let expected = self
            .conflicts
            .get(path)
            .cloned()
            .context("no reported conflict for that path")?;
        self.local.refresh(true)?;
        self.peer.scan(true)?;
        let local = self.local.manifest.get(path);
        let peer = self.peer.manifest.get(path);
        ensure!(
            matches!(local, None | Some(Entry::File(_)))
                && matches!(peer, None | Some(Entry::File(_))),
            "resolve filesystem type conflicts by moving the conflicting entry first"
        );
        ensure!(
            local == expected.local.as_ref() && peer == expected.peer.as_ref(),
            "conflict versions changed; inspect the new conflict before resolving"
        );
        let (action, before, after) = if keep_local {
            ensure!(
                !matches!(self.direction, Direction::Receive),
                "root only permits changes from the peer"
            );
            (Action::Send, expected.peer, expected.local)
        } else {
            ensure!(
                !matches!(self.direction, Direction::Send),
                "root only permits local changes"
            );
            (Action::Receive, expected.local, expected.peer)
        };
        let operation = Operation {
            streaming: false,
            id: random_id()?,
            root: self.local.id.clone(),
            path: path.to_owned(),
            action,
            before,
            after,
        };
        self.journal
            .prepare(&self.baseline, std::slice::from_ref(&operation))?;
        let result = if keep_local && matches!(operation.after, Some(Entry::File(_))) {
            self.peer.put(std::slice::from_ref(&operation), &self.local)
        } else {
            self.transfer(&operation)
        };
        if result.is_err() {
            self.usable = false;
        }
        result?;
        self.update_after_apply(&operation);
        self.local.advance()?;
        let generation = self.peer.barrier()?;
        self.journal.finish(
            &mut self.baseline,
            BTreeMap::from([(path.to_owned(), operation.after)]),
            &[],
            Some(generation),
        )?;
        self.conflicts.remove(path);
        // Verification refreshed both indices, including unrelated edits.
        self.initial = true;
        Ok(())
    }

    fn update_after_apply(&mut self, operation: &Operation) {
        let manifest = if operation.action == Action::Send {
            &mut self.peer.manifest
        } else {
            &mut self.local.manifest
        };
        if let Some(entry) = &operation.after {
            manifest.insert(operation.path.clone(), entry.clone());
        } else {
            manifest.remove(&operation.path);
        }
    }

    fn transfer(&mut self, transfer: &Operation) -> Result<()> {
        let path = &transfer.path;
        match (
            transfer.action,
            transfer.after.as_ref(),
            transfer.before.as_ref(),
        ) {
            (Action::Receive, Some(Entry::File(file)), before) => {
                let before = match before {
                    Some(Entry::File(file)) => Some(file),
                    None => None,
                    _ => unreachable!("download can only replace files"),
                };
                self.peer.get(path, file, before, &self.local)
            }
            (Action::Send, _, _) => self.peer.apply(transfer),
            (Action::Receive, after, before) => self.local.apply(path, before, after),
            _ => unreachable!("reconciliation invariant"),
        }
    }
}

impl<R: Read + AsFd, W: Write> SyncSession<BufReader<R>, W> {
    pub fn sync_live(&mut self) -> Result<Vec<Change>> {
        let (fd, readable) = self.peer.wakeup();
        let activity = readable || observer::wait(&[fd], std::time::Duration::ZERO)?[0];
        self.run_round(false, false, activity)
    }

    /// Wait for changes, verification, or a control request across the entire workspace.
    pub fn wait_any<'a>(
        sessions: impl IntoIterator<Item = &'a Self>,
        control: impl IntoIterator<Item = BorrowedFd<'a>>,
    ) -> Result<()>
    where
        R: 'a,
        W: 'a,
    {
        let mut interval = observer::VERIFY_INTERVAL;
        let mut fds = Vec::new();
        for session in sessions {
            if session.has_pending() {
                return Ok(());
            }
            let (peer, readable) = session.peer.wakeup();
            if readable {
                return Ok(());
            }
            fds.extend([peer, session.local.event_fd()]);
            interval = interval.min(session.local.verification_interval());
        }
        fds.extend(control);
        observer::wait(&fds, interval)?;
        Ok(())
    }
}

struct Bulk {
    operation: Operation,
    payload: BulkPayload,
}

enum BulkPayload {
    Send(cap_std::fs::File, u64),
    Receive(Incoming),
}

fn bulk_file(operation: &Operation) -> &Snapshot {
    let Some(Entry::File(file)) = &operation.after else {
        unreachable!("bulk operations carry a file")
    };
    file
}

fn upload_batch(operations: &[Operation]) -> usize {
    let mut bytes = 0;
    let mut count = 0;
    for operation in operations.iter().take(protocol::MAX_BATCH_FILES) {
        let Some(Entry::File(file)) = operation
            .after
            .as_ref()
            .filter(|_| operation.action == Action::Send)
        else {
            break;
        };
        if file.size > protocol::MAX_SMALL_FILE || bytes + file.size > protocol::MAX_BATCH_BYTES {
            break;
        }
        bytes += file.size;
        count += 1;
    }
    count.max(1)
}

fn reconcile(
    path: &str,
    local: &Manifest,
    remote: &Manifest,
    l: Option<&Entry>,
    r: Option<&Entry>,
    ancestor: Option<&Entry>,
    direction: Direction,
) -> Action {
    if [l, r].contains(&Some(&Entry::Unsupported))
        || matches!((l, r), (Some(left), Some(right)) if std::mem::discriminant(left) != std::mem::discriminant(right))
        || path.match_indices('/').any(|(end, _)| {
            [local, remote].into_iter().any(|tree| {
                matches!(
                    tree.get(&path[..end]),
                    Some(Entry::File(_) | Entry::Symlink(_) | Entry::Unsupported)
                )
            })
        })
    {
        return Action::Conflict;
    }
    match (l == ancestor, r == ancestor, direction) {
        (false, true, Direction::Both | Direction::Send) => Action::Send,
        (true, false, Direction::Both | Direction::Receive) => Action::Receive,
        _ => Action::Conflict,
    }
}

/// Validate custom additive ignore patterns before an endpoint is started.
pub fn validate_ignores(ignore: &[String]) -> Result<()> {
    workspace::compile_ignores(ignore)?;
    Ok(())
}

#[cfg(test)]
mod model_tests {
    use super::*;

    #[test]
    fn reconciliation_matches_independent_edit_model() {
        let states = [
            None,
            Some(Entry::Symlink("a".into())),
            Some(Entry::Symlink("b".into())),
            Some(Entry::Symlink("c".into())),
        ];
        let tree = Manifest::new();
        for (base, common) in states.iter().enumerate() {
            for (left, local) in states.iter().enumerate() {
                for (right, remote) in states.iter().enumerate() {
                    for (direction, permits_send, permits_receive) in [
                        (Direction::Both, true, true),
                        (Direction::Send, true, false),
                        (Direction::Receive, false, true),
                    ] {
                        if left == right {
                            continue;
                        }
                        let mut history = Vec::new();
                        if left != base {
                            history.push(Action::Send);
                        }
                        if right != base {
                            history.push(Action::Receive);
                        }
                        let expected = match history.as_slice() {
                            [Action::Send] if permits_send => Action::Send,
                            [Action::Receive] if permits_receive => Action::Receive,
                            _ => Action::Conflict,
                        };
                        assert_eq!(
                            reconcile(
                                "f",
                                &tree,
                                &tree,
                                local.as_ref(),
                                remote.as_ref(),
                                common.as_ref(),
                                direction
                            ),
                            expected,
                            "{base}/{left}/{right}/{direction:?}"
                        );
                    }
                }
            }
        }
    }
}
