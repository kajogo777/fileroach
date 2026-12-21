//! Filesystem reconciliation, journal and wire protocol.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("Fileroach currently supports macOS and Linux");

mod conflict;
mod delivery;
mod delta;
pub use delivery::{DeliveryState, deserialize_delivery_state};
mod ignore;
mod journal;
pub use ignore::{IgnoreRule, RuleEffect, RuleMatch, explain_ignores, folded_spelling};
mod observer;
mod protocol;
mod record;
mod seed;
mod workspace;

use anyhow::{Result, ensure};
pub use conflict::{
    Conflict, ConflictInfo, ConflictReason, ConflictResolution, MAX_CONFLICT_CONTENT, StaleConflict,
};
use journal::{Baseline, Journal, Operation};
pub use journal::{
    JournalInfo, RecoveryWork, inspect_replica_work, journal_info, state_directory,
    watch::{
        ChangeOrigin, ObservedPeerPolicy, WatchBatch, WatchRead, WatchSource, delivery_peer_policy,
        last_peer_policy,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufRead, BufReader, Read, Write},
    os::fd::{AsFd, BorrowedFd},
    path::Path,
    sync::{Arc, atomic::AtomicBool},
};
use workspace::{
    Incoming, Manifest, Receipt, RecoveryReceipt, Workspace, random_id, uncertain_receipt,
    unpublished_receipt,
};
pub use workspace::{
    check_staging_space,
    history::{History, HistoryQuery},
    workspace_claims_replica, workspace_replica_id,
};

const BULK_THRESHOLD: u64 = 8 * 1024 * 1024;
const SEED_FOREGROUND_FILES: usize = 16;
#[cfg(target_os = "macos")]
const BURST_SETTLE: std::time::Duration = std::time::Duration::from_millis(8);

#[cfg(feature = "fault-injection")]
#[doc(hidden)]
pub fn crash_at(point: &str) {
    if std::env::var("FILEROACH_TEST_CRASH_AT").as_deref() == Ok(point) {
        let marker =
            std::env::var_os("FILEROACH_TEST_CRASH_MARKER").expect("test crash marker path");
        std::fs::write(marker, point).expect("record the crash point");
        // Simulate an abrupt process loss, including skipped destructors.
        unsafe { libc::raise(libc::SIGKILL) };
        std::process::abort();
    }
}

#[cfg(not(feature = "fault-injection"))]
#[inline]
#[doc(hidden)]
pub fn crash_at(_point: &str) {}

#[cfg(feature = "fault-injection")]
fn pause_at(point: &str) -> Result<()> {
    let Some(root) = std::env::var_os("FILEROACH_TEST_PAUSE_DIR") else {
        return Ok(());
    };
    let gate = std::path::PathBuf::from(root).join(point);
    if gate.with_extension("arm").exists() {
        std::fs::write(gate.with_extension("waiting"), b"")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !gate.with_extension("resume").exists() {
            ensure!(
                std::time::Instant::now() < deadline,
                "test did not release {point}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    Ok(())
}

pub use protocol::{PairedControl, PairedScope, Peer, serve, serve_paired};
pub use workspace::{ContentId, DEFAULT_IGNORES, Entry, Snapshot};

#[derive(Serialize)]
pub struct LocalPreview {
    pub path: String,
    pub change: &'static str,
}

/// Report local changes against a committed workspace checkpoint without opening a session.
pub fn preview_offline(
    root: &Path,
    ignore: &[IgnoreRule],
    remote_key: &[u8; 32],
) -> Result<Option<(Vec<LocalPreview>, usize)>> {
    let Some(replica) = workspace_replica_id(root)? else {
        return Ok(None);
    };
    let Some((baseline, mut applied_ignores)) =
        Journal::preview_baseline(&replica, &hex::encode(remote_key))?
    else {
        return Ok(None);
    };
    applied_ignores.extend_from_slice(ignore);
    applied_ignores.sort_unstable();
    applied_ignores.dedup();
    let (mut changes, mut count) = (Vec::new(), 0);
    Workspace::preview_scan(root, &applied_ignores, baseline, |path, before, after| {
        count += 1;
        if changes.len() < 128 {
            changes.push(LocalPreview {
                path: path.into(),
                change: match (before, after) {
                    (None, _) => "added",
                    (_, None) => "deleted",
                    _ => "modified",
                },
            });
        }
    })?;
    changes.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(Some((changes, count)))
}

/// An authorized, pinned workspace shared by either session role.
pub type ActivityObserver = Arc<dyn Fn(&'static str, usize, u64, Option<u64>) + Send + Sync>;

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Blocker {
    pub path: String,
    pub reason: ConflictReason,
    pub local_unsupported: bool,
    pub remote_unsupported: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SkippedEntries {
    pub count: usize,
    pub first_path: String,
}

pub struct PairedWorkspace {
    workspace: Workspace,
    identity_binding: String,
}

#[derive(Deserialize, Serialize)]
pub struct ReplicaState {
    pub identity: String,
    pub generation: u64,
}

#[derive(Deserialize, Serialize)]
pub struct RecoveryState {
    pub has_history: bool,
    pub unconfirmed: bool,
}

impl PairedWorkspace {
    pub fn open(
        root: &Path,
        ignore: &[IgnoreRule],
        local_key: &[u8; 32],
        remote_key: &[u8; 32],
    ) -> Result<Self> {
        Ok(Self {
            workspace: Workspace::open(root, ignore)?,
            identity_binding: format!("{}:{}", hex::encode(local_key), hex::encode(remote_key)),
        })
    }

    pub fn state(&self) -> Result<ReplicaState> {
        Ok(ReplicaState {
            identity: self.workspace.id.clone(),
            generation: self.workspace.generation()?,
        })
    }

    pub fn set_journal_directory(&mut self, directory: Option<std::path::PathBuf>) {
        self.workspace.journal_directory = directory;
    }

    pub fn observe_activity(&mut self, observer: ActivityObserver) {
        self.workspace.activity = Some(observer);
    }

    pub fn watch_revocation(&mut self, revoked: Arc<AtomicBool>) {
        self.workspace.watch_revocation(revoked);
    }

    pub fn recovery(&self, peer: &ReplicaState, ignore: &[IgnoreRule]) -> Result<RecoveryState> {
        Ok(self.recovery_and_watch(peer, ignore)?.0)
    }

    pub fn recovery_and_watch(
        &self,
        peer: &ReplicaState,
        ignore: &[IgnoreRule],
    ) -> Result<(RecoveryState, WatchSource)> {
        ensure!(
            peer.identity != self.workspace.id,
            "both peers identify as the same replica"
        );
        let journal = Journal::mirror(
            &self.workspace,
            &peer.identity,
            peer.generation,
            ignore,
            &self.identity_binding,
        )?;
        Ok((
            RecoveryState {
                has_history: !journal.needs_checkpoint(),
                unconfirmed: journal.has_unconfirmed()?,
            },
            journal.watch_source(&self.workspace.id)?,
        ))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Both,
    Send,
    Receive,
}

impl Direction {
    pub fn shared(self, remote: Self) -> Option<Self> {
        let send = !matches!(self, Self::Receive) && !matches!(remote, Self::Send);
        let receive = !matches!(self, Self::Send) && !matches!(remote, Self::Receive);
        match (send, receive) {
            (true, true) => Some(Self::Both),
            (true, false) => Some(Self::Send),
            (false, true) => Some(Self::Receive),
            (false, false) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Hash, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Send,
    Receive,
    Conflict,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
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
    skipped: BTreeSet<String>,
    bulk: Option<Bulk>,
    deferred: BTreeSet<String>,
    recheck_peer: bool,
    batch_files: usize,
    checkpoint_deadline: Option<std::time::Instant>,
    checkpoint_observed: bool,
    local_receipt_scope: Option<Receipt>,
    local_receipts_dirty: bool,
    peer_checkpoint_agrees: bool,
}

impl<R: BufRead, W: Write> SyncSession<R, W> {
    pub fn skipped_entries(&self) -> Option<SkippedEntries> {
        self.skipped.first().map(|first| SkippedEntries {
            count: self.skipped.len(),
            first_path: first.clone(),
        })
    }

    pub fn new(
        root: &Path,
        peer: Peer<R, W>,
        ignore: &[IgnoreRule],
        direction: Direction,
    ) -> Result<Self> {
        Self::new_root(root, peer, None, ignore, direction)
    }

    pub fn new_root(
        root: &Path,
        peer: Peer<R, W>,
        remote_root: Option<&str>,
        ignore: &[IgnoreRule],
        direction: Direction,
    ) -> Result<Self> {
        let local = Workspace::open(root, ignore)?;
        Self::from_workspace(local, peer, remote_root, ignore, direction, None)
    }

    pub fn resume_paired(
        local: PairedWorkspace,
        peer: Peer<R, W>,
        ignore: &[IgnoreRule],
        direction: Direction,
    ) -> Result<Self> {
        Self::from_workspace(
            local.workspace,
            peer,
            None,
            ignore,
            direction,
            Some(&local.identity_binding),
        )
    }

    fn from_workspace(
        local: Workspace,
        mut peer: Peer<R, W>,
        remote_root: Option<&str>,
        ignore: &[IgnoreRule],
        direction: Direction,
        peer_key: Option<&str>,
    ) -> Result<Self> {
        let (id, generation) = peer.hello(&local, ignore, remote_root)?;
        ensure!(
            id != local.id,
            "both endpoints identify as the same replica"
        );
        let (mut journal, baseline) = Journal::open(&local, &id, generation, ignore, peer_key)?;
        journal.replicate_checkpoints(peer.durable_receipt);
        let peer_checkpoint_agrees = peer.durable_receipt
            && journal.checkpoint_generation("peer_checkpoint")? == peer.checkpoint_generation;
        if peer.durable_receipt && !peer_checkpoint_agrees {
            peer.needs_checkpoint = true;
        }
        let local_receipt_scope = peer_key
            .filter(|_| peer.durable_receipt)
            .map(|key| serde_json::to_vec(&("local install", key, &id, ignore)))
            .transpose()?
            .map(|scope| Sha256::digest(scope).into());
        Ok(Self {
            local,
            peer,
            direction,
            baseline,
            journal,
            usable: true,
            initial: true,
            conflicts: BTreeMap::new(),
            skipped: BTreeSet::new(),
            bulk: None,
            deferred: BTreeSet::new(),
            recheck_peer: false,
            batch_files: descriptor_batch_limit(),
            checkpoint_deadline: None,
            checkpoint_observed: false,
            local_receipt_scope,
            local_receipts_dirty: false,
            peer_checkpoint_agrees,
        })
    }

    /// Reconcile a scanned revision. A failed round closes this session to further use.
    pub fn sync(&mut self, dry_run: bool) -> Result<Vec<Change>> {
        self.run_round(dry_run, true, true, true)
    }

    fn run_round(
        &mut self,
        dry_run: bool,
        verify: bool,
        scan_peer: bool,
        download_ready: bool,
    ) -> Result<Vec<Change>> {
        ensure!(self.usable, "open a new peer session after a failed sync");
        let initial = self.initial;
        let result = self
            .sync_round(dry_run, verify, scan_peer, download_ready)
            .and_then(|changes| {
                if !dry_run && self.peer.durable_receipt {
                    self.mirror_checkpoint(initial || verify)?;
                }
                Ok(changes)
            });
        self.usable = result.is_ok();
        result
    }

    fn mirror_checkpoint(&mut self, immediate: bool) -> Result<()> {
        use std::time::{Duration, Instant};

        let full = self.peer.needs_checkpoint;
        if !full && !self.journal.checkpoint_pending() {
            self.checkpoint_deadline = None;
            return Ok(());
        }
        let now = Instant::now();
        // The outbox and receiver receipts already survive a restart. Let
        // nearby edits share the checkpoint and its separate journal commit.
        let deadline = *self
            .checkpoint_deadline
            .get_or_insert(now + Duration::from_millis(45));
        if immediate || full || now >= deadline {
            let transfers_pending = self.has_transfer_work();
            let peer = &mut self.peer;
            let generation = self.local.generation()?;
            if !transfers_pending {
                self.local.report_activity("awaiting_checkpoint", 0);
            }
            #[cfg(feature = "fault-injection")]
            crate::pause_at("before_checkpoint_send")?;
            crate::crash_at("checkpoint.before_send");
            self.checkpoint_observed |=
                self.journal
                    .send_checkpoint(full, generation, |count, entries| {
                        peer.checkpoint(generation, count, full, transfers_pending, entries)
                    })?;
            self.checkpoint_deadline = None;
        }
        Ok(())
    }

    fn recover_pending_installs(&mut self) -> Result<()> {
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Outcome {
            Unpublished,
            Uncertain,
            Installed,
        }
        let candidates = std::mem::take(&mut self.baseline.receipt_candidates);
        let (mut remote, mut local) = (BTreeMap::new(), BTreeMap::new());
        for (index, operation) in candidates.iter().enumerate() {
            let proofs = if operation.action == Action::Send {
                &mut remote
            } else {
                &mut local
            };
            let proof = protocol::operation_receipt(
                &operation.id,
                &operation.path,
                &operation.before,
                &operation.after,
            )?;
            proofs.insert(proof, (index, Outcome::Installed));
            proofs.insert(uncertain_receipt(&proof), (index, Outcome::Uncertain));
            if !operation.resume_resolution && !operation.streaming {
                proofs.insert(unpublished_receipt(&proof), (index, Outcome::Unpublished));
            }
        }
        let mut outcomes = BTreeMap::<usize, Outcome>::new();
        let mut record = |proofs: &mut BTreeMap<_, _>, proof| {
            if let Some((index, outcome)) = proofs.remove(&proof) {
                outcomes
                    .entry(index)
                    .and_modify(|seen| *seen = (*seen).max(outcome))
                    .or_insert(outcome);
            }
        };
        if !remote.is_empty() {
            self.peer.receipts(|proof| record(&mut remote, proof))?;
        }
        if let Some(scope) = &self.local_receipt_scope
            && !local.is_empty()
        {
            let mut cursor = Some(0);
            while let Some(after) = cursor {
                let (proofs, next) = self.local.receipt_page(scope, after)?;
                self.local_receipts_dirty |= !proofs.is_empty();
                for proof in proofs {
                    record(&mut local, proof);
                }
                cursor = next;
            }
        }

        // A protected create or deletion writes intent before any mutation.
        // Recovery leaves a receipt even when it cannot prove the outcome.
        // Absence proves no publication only while neither side has retired
        // evidence beyond the checkpoint known to this pending operation.
        let local_base = self.local.base_generation()?;
        for (index, operation) in candidates.iter().enumerate() {
            let complete_history = match operation.action {
                Action::Send => self.peer_checkpoint_agrees,
                Action::Receive => operation.install_generation == Some(local_base),
                Action::Conflict => false,
            };
            if operation.install_generation.is_some()
                && complete_history
                && !operation.streaming
                && !operation.resume_resolution
                && (operation.before.is_none() || operation.after.is_none())
            {
                outcomes.entry(index).or_insert(Outcome::Unpublished);
            }
        }
        if !outcomes.is_empty() {
            let (mut installed, mut unpublished) = (Vec::new(), Vec::new());
            for (index, operation) in candidates.into_iter().enumerate() {
                match outcomes.get(&index) {
                    Some(Outcome::Installed) => installed.push((operation.path, operation.after)),
                    Some(Outcome::Unpublished) => unpublished.push(operation),
                    Some(Outcome::Uncertain) | None => {}
                }
            }
            self.journal.finish(
                &mut self.baseline,
                installed,
                &unpublished,
                Some(self.peer.generation),
            )?;
            for operation in &unpublished {
                self.baseline.pending.remove(&operation.path);
                self.baseline.retry.remove(&operation.path);
            }
        }
        self.compact_local_receipts()
    }

    fn local_receipt(&mut self, operation: &Operation) -> Result<Option<RecoveryReceipt>> {
        let Some(scope) = self.local_receipt_scope else {
            return Ok(None);
        };
        self.local.check_receipt_space(1)?;
        self.local_receipts_dirty = true;
        Ok(Some(RecoveryReceipt {
            scope,
            proof: protocol::operation_receipt(
                &operation.id,
                &operation.path,
                &operation.before,
                &operation.after,
            )?,
        }))
    }

    fn install_generation(&self) -> Result<Option<u64>> {
        self.local_receipt_scope
            .map(|_| self.local.base_generation())
            .transpose()
    }

    fn finish_local_incoming(&mut self, operation: &Operation, target: Incoming) -> Result<()> {
        let receipt = self.local_receipt(operation)?;
        let installed = self.local.finish_incoming_after(
            &operation.path,
            operation_file(operation),
            operation.before.as_ref(),
            target,
            receipt.clone(),
            || Ok(()),
        )?;
        self.local.commit_install(installed, receipt.as_ref())
    }

    fn compact_local_receipts(&mut self) -> Result<()> {
        if self.local_receipts_dirty
            && let Some(scope) = &self.local_receipt_scope
        {
            self.local.compact_local_receipts(scope)?;
            self.local_receipts_dirty = false;
        }
        Ok(())
    }

    fn sync_round(
        &mut self,
        dry_run: bool,
        verify: bool,
        scan_peer: bool,
        download_ready: bool,
    ) -> Result<Vec<Change>> {
        if self.initial && !dry_run && !self.baseline.receipt_candidates.is_empty() {
            self.recover_pending_installs()?;
        }
        let mut completed = Vec::new();
        while verify && self.bulk.is_some() {
            if let Some(change) = self.advance_bulk(true)? {
                completed.push(change);
            }
        }
        let report_paths = !self.initial && !verify;
        let (peer_scanned, seeded) = self.try_seed_empty_peer(dry_run, verify)?;
        // An aborted upload can race an independent edit before its watcher
        // notification arrives. Ask the peer to verify before replanning.
        let recheck_peer = std::mem::take(&mut self.recheck_peer);
        let scan = recheck_peer
            || !seeded.is_empty()
            || (!peer_scanned && (self.initial || verify || scan_peer));
        // Overlap the peer's scan with our filesystem work on established sessions.
        // Read initial manifests immediately to avoid stalling a large first reply.
        if scan && !self.initial {
            self.peer.start_scan(verify || recheck_peer)?;
        }
        #[cfg(target_os = "macos")]
        let scan_started = std::time::Instant::now();
        let local_dirty = self.local.refresh(verify, report_paths)?;
        #[cfg(target_os = "macos")]
        let local_dirty = {
            let mut local_dirty = local_dirty;
            if report_paths
                && self.bulk.is_none()
                && (8..protocol::MAX_BATCH_FILES).contains(&local_dirty.len())
            {
                // FSEvents can split one save across deliveries. Time spent
                // hashing the first delivery already counts toward this window.
                if let Some(remaining) = BURST_SETTLE.checked_sub(scan_started.elapsed()) {
                    std::thread::sleep(remaining);
                }
                // More paths can arrive while hashing the previous delivery.
                // Bound the extra passes so a busy writer cannot starve sync.
                for _ in 0..3 {
                    let more = self.local.refresh(false, true)?;
                    if more.is_empty() {
                        break;
                    }
                    local_dirty.extend(more);
                    if local_dirty.len() >= protocol::MAX_BATCH_FILES {
                        break;
                    }
                }
            }
            local_dirty
        };
        let remote_dirty = if !scan {
            BTreeSet::new()
        } else if self.initial {
            self.peer.scan(verify, report_paths)?
        } else {
            self.peer.finish_scan(report_paths)?
        };
        let local = &self.local.manifest;
        let remote = &self.peer.manifest;
        let cold_receive = self.initial
            && local.is_empty()
            && self.baseline.files.is_empty()
            && self.baseline.pending.is_empty()
            && self.baseline.retry.is_empty();
        let mut dirty = BTreeSet::new();
        let full = if self.initial || verify {
            Some(merge_paths([
                Box::new(local.keys()),
                Box::new(remote.keys()),
                Box::new(self.baseline.files.keys()),
                Box::new(self.baseline.pending.iter()),
                Box::new(self.baseline.retry.keys()),
            ]))
        } else {
            dirty.extend(
                local_dirty
                    .keys()
                    .chain(remote_dirty.iter())
                    .chain(self.conflicts.keys())
                    .chain(self.deferred.iter()),
            );
            None
        };
        let generation_before = self.peer.generation;
        let install_generation = self.install_generation()?;
        let mut records = Vec::new();
        let mut changes = Vec::new();
        let mut transfers = Vec::new();
        let mut transitions = BTreeMap::new();

        let mut skipped = if full.is_some() {
            BTreeSet::new()
        } else {
            std::mem::take(&mut self.skipped)
        };
        for path in full.into_iter().flatten().chain(dirty) {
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
            skipped.remove(path);
            if ancestor.is_none()
                && !self.baseline.pending.contains(path)
                && !self.baseline.retry.contains_key(path)
                && [l, r].contains(&Some(&Entry::Unsupported))
                && [l, r]
                    .into_iter()
                    .all(|entry| matches!(entry, None | Some(Entry::Unsupported)))
            {
                // No shared version or supported copy needs protecting.
                skipped.insert(path.clone());
                continue;
            }
            if l == r && l != Some(&Entry::Unsupported) {
                if l != ancestor
                    || self.baseline.pending.contains(path)
                    || self.baseline.retry.contains_key(path)
                {
                    records.push((path.clone(), l.cloned()));
                }
                continue;
            }
            let authorized = self
                .baseline
                .retry
                .get(path)
                .filter(|op| op.resume_resolution);
            let decision = if let Some(operation) = authorized {
                let can_resume = match operation.action {
                    Action::Send => {
                        !matches!(self.direction, Direction::Receive)
                            && l == operation.after.as_ref()
                            && r == operation.before.as_ref()
                            && !parent_obstructed(remote, path)
                    }
                    Action::Receive => {
                        !matches!(self.direction, Direction::Send)
                            && r == operation.after.as_ref()
                            && l == operation.before.as_ref()
                            && !parent_obstructed(local, path)
                    }
                    Action::Conflict => false,
                };
                can_resume
                    .then_some(operation.action)
                    .ok_or(ConflictReason::UncertainTransfer)
            } else if self.baseline.pending.contains(path) {
                // The previous connection ended without recording an outcome.
                Err(ConflictReason::UncertainTransfer)
            } else {
                reconcile(
                    path,
                    local,
                    remote,
                    l,
                    r,
                    ancestor,
                    self.direction,
                    &transitions,
                    &self.baseline.files,
                )
            };
            let decision = if decision == Ok(Action::Receive) && self.local.protects_restore(path) {
                Err(ConflictReason::UncertainTransfer)
            } else {
                decision
            };
            let action = decision.unwrap_or(Action::Conflict);
            let (source, destination) = match action {
                Action::Send => (l, r),
                Action::Receive => (r, l),
                Action::Conflict => (None, None),
            };
            if action != Action::Conflict
                && l != r
                && [l, r].contains(&Some(&Entry::Directory))
                && l.is_some()
                && r.is_some()
            {
                transitions.insert(path.clone(), action);
            }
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
                    resume_resolution: authorized.is_some(),
                    install_generation,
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
            let conflict = decision.err().map(|reason| Conflict {
                reason,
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
            });
        }

        let reuse = rename_bases(&transfers);
        self.deferred.clear();
        let mut bulk = None;
        if !verify && !dry_run {
            transfers.retain(|operation| {
                let large = !reuse.contains_key(&operation.path) && operation.before.is_none() &&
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
        // Delete descendants before replacing their old directory. Create each new
        // directory before writing any children into it.
        transfers.sort_by(|left, right| {
            transfer_order(left, &reuse)
                .cmp(&transfer_order(right, &reuse))
                .then_with(|| {
                    if left.after.is_none() {
                        right.path.cmp(&left.path)
                    } else {
                        left.path.cmp(&right.path)
                    }
                })
        });
        let file_limit = self.peer.batch_file_limit;
        let batch_files = self.batch_files;
        let batch = |ops: &[Operation], action, initial| {
            file_batch(ops, &reuse, action, initial, batch_files, file_limit)
        };
        let stage_replacements = self.bulk.is_none()
            && transfers.len() > 1
            && transfers
                .iter()
                .all(|op| matches!(op.before, Some(Entry::File(_))))
            && batch(&transfers, Action::Send, false) == transfers.len();
        let stage_large_replacement = self.bulk.is_none()
            && self.peer.staged_replacement
            && matches!(transfers.as_slice(), [Operation {
                action: Action::Send, before: Some(Entry::File(_)), after: Some(Entry::File(file)), ..
            }] if file.size > protocol::MAX_SMALL_FILE);
        if !transfers.is_empty() {
            self.local.report_activity("transferring", 0);
        }
        if !transfers.is_empty() && !stage_replacements && !stage_large_replacement {
            self.journal.prepare(&self.baseline, &transfers)?;
        }
        let mut during_seed = Vec::new();
        let mut index = 0;
        while index < transfers.len() {
            let transfer = &transfers[index];
            let mut end = index + 1;
            let mut sent_end = None;
            let result = if stage_large_replacement {
                // Before the receiver confirms private staging there is no
                // possible publication and no pending journal entry to replay.
                self.peer
                    .stage_replacement(transfer, &self.local)
                    .and_then(|()| self.journal.prepare(&self.baseline, &transfers))
                    .and_then(|()| self.peer.install_put())
            } else if let Some(basis) = reuse.get(&transfer.path) {
                let file = operation_file(transfer);
                if transfer.action == Action::Send {
                    self.peer.reuse(transfer, file, basis)
                } else {
                    let mut source = self.local.open_file(basis, file)?;
                    let mut target = self.local.begin_incoming(&transfer.path, file)?;
                    target.receive(file.size, &mut source)?;
                    self.finish_local_incoming(transfer, target)
                }
            } else if transfer.action == Action::Send
                && matches!(transfer.after, Some(Entry::File(_)))
            {
                end = index + batch(&transfers[index..], Action::Send, self.initial);
                let can_pipeline = transfers.get(end).is_some_and(|next| {
                    self.initial
                        && transfer.before.is_none()
                        && operation_file(transfer).size <= protocol::MAX_SMALL_FILE
                        && next.action == Action::Send
                        && next.before.is_none()
                        && !reuse.contains_key(&next.path)
                        && matches!(&next.after, Some(Entry::File(file)) if file.size <= protocol::MAX_SMALL_FILE)
                });
                if stage_replacements {
                    match self.prepare_staged_replacements(&transfers[index..end]) {
                        Ok(()) => {
                            crate::crash_at("sender.before_batch_install");
                            self.peer.install_put()
                        }
                        Err(error) => {
                            // Private stages cannot install until we send the footer.
                            sent_end = Some(index);
                            Err(error)
                        }
                    }
                } else if can_pipeline {
                    let next_end = end + batch(&transfers[end..], Action::Send, true);
                    // Failure can leave either batch installed. Keep both in the journal
                    // unless their individual durable acknowledgments have been recorded.
                    sent_end = Some(next_end);
                    let first = self
                        .peer
                        .send_seed_pair(
                            &transfers[index..end],
                            &transfers[end..next_end],
                            &self.local,
                        )
                        .and_then(|()| self.peer.upload_ack());
                    if first.is_ok() {
                        for transfer in &transfers[index..end] {
                            self.update_after_apply(transfer)?;
                            records.push((transfer.path.clone(), transfer.after.clone()));
                        }
                        index = end;
                        end = next_end;
                        self.peer.upload_ack()
                    } else {
                        first
                    }
                } else {
                    let result = self.peer.put(&transfers[index..end], &self.local);
                    if result
                        .as_ref()
                        .is_err_and(|err| err.is::<protocol::UploadNotStarted>())
                    {
                        sent_end = Some(index);
                    }
                    result
                }
            } else if transfer.action == Action::Send {
                end = index
                    + transfers[index..]
                        .iter()
                        .take(protocol::MAX_METADATA_BATCH)
                        .take_while(|item| {
                            item.action == Action::Send
                                && !matches!(item.after, Some(Entry::File(_)))
                        })
                        .count();
                self.peer.apply(&transfers[index..end])
            } else if matches!(transfer.after, Some(Entry::File(_))) {
                end = index + batch(&transfers[index..], Action::Receive, self.initial);
                #[cfg(feature = "fault-injection")]
                crate::pause_at(if end > index + 1 {
                    "before_batch_download"
                } else {
                    "before_download"
                })?;
                // Before authorization, a failed download has only touched private
                // staging files. Once authorized even a partial install needs recovery.
                let mut install_started = false;
                let authorize = || {
                    install_started = true;
                    Ok(())
                };
                let result = if end > index + 1 {
                    if self.local_receipt_scope.is_some() {
                        self.local.check_receipt_space(1)?;
                        self.local_receipts_dirty = true;
                    }
                    self.peer.get_batch(
                        &transfers[index..end],
                        &self.local,
                        self.local_receipt_scope.as_ref(),
                        cold_receive,
                        authorize,
                    )
                } else {
                    self.transfer(transfer, authorize)
                };
                if result.is_err()
                    && !install_started
                    && transfers[index..end].iter().all(|op| {
                        !op.resume_resolution
                            && !op.streaming
                            && !self.baseline.retry.contains_key(&op.path)
                    })
                {
                    // Clear only known-unpublished work. A fresh scan on reconnect
                    // must still reconcile independent destination edits.
                    sent_end = Some(index);
                }
                result
            } else {
                end = index
                    + transfers[index..]
                        .iter()
                        .take(protocol::MAX_METADATA_BATCH)
                        .take_while(|item| {
                            item.action == Action::Receive
                                && !matches!(item.after, Some(Entry::File(_)))
                        })
                        .count();
                self.apply_local_metadata(&transfers[index..end])
            };
            if let Err(error) = result {
                if !self.initial
                    && !verify
                    && error.is::<protocol::UploadNotStarted>()
                    && workspace::source_changed(&error)
                {
                    // No frame was sent. Finish any acknowledged prefix normally
                    // and replan the entire unsent suffix from fresh observations.
                    self.deferred
                        .extend(transfers[index..].iter().map(|op| op.path.clone()));
                    self.local.recheck_sources(&self.deferred);
                    self.recheck_peer = true;
                    changes.retain(|change| !self.deferred.contains(&change.path));
                    break;
                }
                self.journal.finish(
                    &mut self.baseline,
                    records,
                    &transfers[sent_end.unwrap_or(end)..],
                    None,
                )?;
                return Err(error);
            }
            for transfer in &transfers[index..end] {
                self.update_after_apply(transfer)?;
                records.push((transfer.path.clone(), transfer.after.clone()));
            }
            index = end;
            if sent_end.is_some() && !verify && index < transfers.len() {
                let foreground = self.apply_seed_foreground(&changes);
                match foreground {
                    Ok(operations) => {
                        for operation in operations {
                            records.push((operation.path.clone(), operation.after.clone()));
                            during_seed.push(Change {
                                path: operation.path,
                                action: Action::Send,
                                delete: false,
                                conflict: None,
                                operation_id: Some(operation.id),
                                before: operation.before,
                                after: operation.after,
                            });
                        }
                    }
                    Err(error) => {
                        self.journal.finish(
                            &mut self.baseline,
                            records,
                            &transfers[index..],
                            None,
                        )?;
                        return Err(error);
                    }
                }
            }
        }
        if !dry_run {
            let generation = if records.is_empty() {
                // A fresh pair of empty roots has no changed rows to commit.
                // Persist the authenticated peer generation anyway so the
                // coordinator can validate the first offline additions.
                (self.initial
                    && self.peer.durable_receipt
                    && self.local.manifest.is_empty()
                    && self.peer.manifest.is_empty()
                    && (self.journal.needs_checkpoint()
                        || self.journal.checkpoint_generation("generation")?.is_none()))
                .then_some(self.peer.generation)
            } else {
                self.local.advance()?;
                if self.peer.generation > generation_before
                    && transfers.iter().all(|item| item.action == Action::Send)
                {
                    Some(self.peer.generation)
                } else {
                    Some(self.peer.barrier()?)
                }
            };
            self.journal
                .finish(&mut self.baseline, records, &transfers[index..], generation)?;
            self.compact_local_receipts()?;
            self.local.confirm_restored(&self.peer.manifest, None)?;
        }
        if let Some(operation) = bulk {
            self.begin_bulk(operation)?;
        }
        if !verify && !transfers.is_empty() {
            self.peer.prefer_foreground();
        }
        let read_bulk = verify || (download_ready && !scan_peer && transfers.is_empty());
        if let Some(change) = self.advance_bulk(read_bulk)? {
            completed.push(change);
        }
        changes.extend(during_seed);
        changes.extend(completed);
        self.initial = false;
        self.skipped = skipped;
        self.conflicts = changes
            .iter()
            .filter_map(|change| {
                change
                    .conflict
                    .clone()
                    .map(|conflict| (change.path.clone(), conflict))
            })
            .collect();
        if !seeded.is_empty() {
            let mut streamed = seeded
                .into_iter()
                .map(seed::SeedChange::into_change)
                .collect::<Vec<_>>();
            streamed.extend(changes);
            return Ok(streamed);
        }
        Ok(changes)
    }

    fn prepare_staged_replacements(&mut self, operations: &[Operation]) -> Result<()> {
        let journal = &mut self.journal;
        let baseline = &self.baseline;
        let peer = &mut self.peer;
        let local = &self.local;
        std::thread::scope(|scope| -> Result<()> {
            let prepared = std::thread::Builder::new()
                .spawn_scoped(scope, move || journal.prepare(baseline, operations))?;
            #[cfg(feature = "fault-injection")]
            pause_at("before_batch_stage")?;
            let staged = peer.stage_put(operations, local);
            let prepared = prepared
                .join()
                .map_err(|_| anyhow::anyhow!("journal worker panicked"))?;
            prepared?;
            staged
        })
    }

    fn apply_seed_foreground(&mut self, planned: &[Change]) -> Result<Vec<Operation>> {
        let fds: Vec<_> = self.local.event_fds().collect();
        if !observer::wait(&fds, std::time::Duration::ZERO)?
            .into_iter()
            .any(|ready| ready)
        {
            return Ok(Vec::new());
        }
        let dirty = self.local.refresh(false, true)?;
        let install_generation = self.install_generation()?;
        let mut uploads = Vec::new();
        for (path, after) in dirty {
            // An entry absent from the initial plan agreed on both sides. Existing
            // file-to-file updates can run without changing the seed's dependencies.
            let before = self.peer.manifest.get(&path);
            if uploads.len() < SEED_FOREGROUND_FILES
                && planned
                    .binary_search_by(|change| change.path.cmp(&path))
                    .is_err()
                && matches!(before, Some(Entry::File(file)) if file.size <= protocol::MAX_SMALL_FILE)
                && matches!(&after, Some(Entry::File(file)) if file.size <= protocol::MAX_SMALL_FILE)
                && before != after.as_ref()
            {
                uploads.push(Operation {
                    id: random_id()?,
                    streaming: false,
                    resume_resolution: false,
                    install_generation,
                    root: self.local.id.clone(),
                    path,
                    action: Action::Send,
                    after,
                    before: before.cloned(),
                });
            } else {
                self.deferred.insert(path);
            }
        }
        if !uploads.is_empty() {
            self.local.report_activity("transferring", 0);
            self.journal.prepare(&self.baseline, &uploads)?;
            if let Err(error) = self.peer.put(&uploads, &self.local) {
                if error.is::<protocol::UploadNotStarted>() {
                    self.journal
                        .finish(&mut self.baseline, std::iter::empty(), &uploads, None)?;
                }
                return Err(error);
            }
            for operation in &uploads {
                self.update_after_apply(operation)?;
            }
        }
        Ok(uploads)
    }

    /// Take the acknowledgment of a durable checkpoint received during sync.
    pub fn take_checkpoint_observed(&mut self) -> bool {
        std::mem::take(&mut self.checkpoint_observed)
    }

    pub fn has_pending(&self) -> bool {
        self.has_transfer_work() || self.checkpoint_deadline.is_some()
    }

    fn has_transfer_work(&self) -> bool {
        self.bulk.is_some() || !self.deferred.is_empty()
    }

    fn begin_bulk(&mut self, mut operation: Operation) -> Result<()> {
        self.local.report_activity("transferring", 0);
        operation.streaming = true;
        let file = operation_file(&operation);
        let payload = if operation.action == Action::Send {
            let source = self.local.open_source(&operation.path, file)?;
            self.peer.begin_upload(&operation, file)?;
            BulkPayload::Send(source, 0)
        } else {
            self.peer.begin_download(
                &operation.path,
                file,
                self.local.begin_incoming(&operation.path, file)?,
            )?;
            BulkPayload::Receive
        };
        self.journal
            .prepare(&self.baseline, std::slice::from_ref(&operation))?;
        self.bulk = Some(Bulk { operation, payload });
        Ok(())
    }

    fn advance_bulk(&mut self, read_download: bool) -> Result<Option<Change>> {
        let Some(mut bulk) = self.bulk.take() else {
            return Ok(None);
        };
        let operation = &mut bulk.operation;
        let file = operation_file(operation);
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
            BulkPayload::Receive => {
                let Some(target) = self.peer.advance_download(read_download)? else {
                    self.bulk = Some(bulk);
                    return Ok(None);
                };
                operation.streaming = false;
                self.journal
                    .prepare(&self.baseline, std::slice::from_ref(operation))?;
                self.finish_local_incoming(operation, target)?;
                crate::crash_at("client.after_bulk_download_install");
            }
        }
        self.update_after_apply(operation)?;
        self.local.advance()?;
        let generation = if operation.action == Action::Send {
            self.peer.generation
        } else {
            self.peer.barrier()?
        };
        self.journal.finish(
            &mut self.baseline,
            [(operation.path.clone(), operation.after.clone())],
            &[],
            Some(generation),
        )?;
        self.compact_local_receipts()?;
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
        }))
    }

    fn update_after_apply(&mut self, operation: &Operation) -> Result<()> {
        self.local.report_activity("transferring", 1);
        if operation.action == Action::Receive {
            self.local
                .remember(&operation.path, operation.after.clone())?;
        } else {
            self.peer
                .remember(operation.path.clone(), operation.after.clone());
        }
        Ok(())
    }

    fn transfer(
        &mut self,
        transfer: &Operation,
        authorize: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let path = &transfer.path;
        match (
            transfer.action,
            transfer.after.as_ref(),
            transfer.before.as_ref(),
        ) {
            (Action::Receive, Some(Entry::File(file)), before) => {
                let receipt = self.local_receipt(transfer)?;
                self.peer
                    .get(path, file, before, &self.local, receipt, authorize)
            }
            (Action::Send, _, _) => self.peer.apply(std::slice::from_ref(transfer)),
            (Action::Receive, _, _) => self.apply_local_metadata(std::slice::from_ref(transfer)),
            _ => unreachable!("reconciliation invariant"),
        }
    }

    fn apply_local_metadata(&mut self, operations: &[Operation]) -> Result<()> {
        let mut installed = Vec::new();
        let mut proofs = Vec::new();
        for operation in operations {
            let receipt = self.local_receipt(operation)?;
            proofs.extend(receipt.as_ref().map(|receipt| receipt.proof));
            installed.extend(self.local.apply_recorded(
                &operation.path,
                operation.before.as_ref(),
                operation.after.as_ref(),
                receipt,
            )?);
        }
        if let Some(scope) = &self.local_receipt_scope {
            self.local.advance_receipts(scope, &proofs)?;
        }
        self.local.cleanup_installs(installed)
    }
}

impl<R: Read + AsFd, W: Write> SyncSession<BufReader<R>, W> {
    pub fn report_peer_changes(&mut self, changes: &[Change]) -> Result<()> {
        self.peer.report_changes(changes)
    }

    pub fn finish_paired(&mut self) -> Result<()> {
        self.peer.finish_paired(!self.conflicts.is_empty())
    }

    pub fn take_peer_flush(&mut self) -> bool {
        self.peer.take_flush()
    }

    pub fn take_peer_conflict_request(&mut self) -> Option<serde_json::Value> {
        self.peer.take_conflict_request()
    }

    pub fn deliver_peer_conflict_result(&mut self, result: serde_json::Value) -> Result<()> {
        self.peer.deliver_conflict_result(result)
    }

    pub fn first_blocker(&self) -> Option<Blocker> {
        let (path, conflict) = self.conflicts.first_key_value()?;
        Some(Blocker {
            path: path.clone(),
            reason: conflict.reason,
            local_unsupported: conflict.local == Some(Entry::Unsupported),
            remote_unsupported: conflict.peer == Some(Entry::Unsupported),
        })
    }

    pub fn report_peer_progress(&mut self, flushed: bool) -> Result<()> {
        ensure!(
            self.report_with_inbox(flushed, None)?.is_none(),
            "unexpected inbox grant"
        );
        Ok(())
    }

    /// Confirm that the peer is still using this stream after journal
    /// settlement and before either receiver replaces its previous cursor.
    pub fn confirm_inbox_handoff(&mut self, stream: String) -> Result<()> {
        ensure!(
            !self.has_pending() && self.conflicts.is_empty(),
            "unsettled inbox handoff"
        );
        self.peer.confirm_inbox_handoff(stream)
    }

    pub fn report_with_inbox(
        &mut self,
        flushed: bool,
        grant: Option<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        self.peer.report_progress(
            self.has_pending(),
            self.conflicts.len(),
            flushed,
            self.first_blocker(),
            self.skipped_entries(),
            grant,
        )
    }

    pub fn sync_live(&mut self) -> Result<Vec<Change>> {
        let (fd, buffered) = self.peer.wakeup();
        let ready = buffered || observer::wait(&[fd], std::time::Duration::ZERO)?[0];
        self.run_round(false, false, self.peer.should_scan(ready), ready)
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
            let paused = session.peer.download_pause();
            if session.has_transfer_work() && !session.peer.download_waiting() && paused.is_none() {
                return Ok(());
            }
            if let Some(deadline) = session.checkpoint_deadline {
                interval =
                    interval.min(deadline.saturating_duration_since(std::time::Instant::now()));
            }
            if let Some(pause) = paused {
                interval = interval.min(pause);
            }
            let (peer, readable) = session.peer.wakeup();
            if readable {
                return Ok(());
            }
            fds.push(peer);
            fds.extend(session.local.event_fds());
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
    Receive,
}

fn merge_paths<'a, const N: usize>(
    sources: [Box<dyn Iterator<Item = &'a String> + 'a>; N],
) -> impl Iterator<Item = &'a String> {
    let mut sources = sources.map(Iterator::peekable);
    std::iter::from_fn(move || {
        let first = sources.iter_mut().filter_map(|s| s.peek().copied()).min()?;
        for source in &mut sources {
            source.next_if_eq(&first);
        }
        Some(first)
    })
}

fn operation_file(operation: &Operation) -> &Snapshot {
    let Some(Entry::File(file)) = &operation.after else {
        unreachable!("file operation has no file")
    };
    file
}

pub(crate) fn descriptor_limit() -> usize {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `getrlimit` writes the result to `limit` on success.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
        return 0;
    }
    usize::try_from(unsafe { limit.assume_init() }.rlim_cur).unwrap_or(usize::MAX)
}

fn descriptor_batch_limit() -> usize {
    // A batch can hold one file and one parent per path. Leave room for the
    // transport, journal, watcher, and directories open during traversal.
    (descriptor_limit().saturating_sub(32) / 2).clamp(1, protocol::MAX_SEED_FILES)
}

fn file_batch(
    operations: &[Operation],
    reuse: &BTreeMap<String, String>,
    action: Action,
    initial: bool,
    batch_files: usize,
    file_limit: u64,
) -> usize {
    let mut bytes = 0;
    let mut count = 0;
    let fresh = initial
        && operations
            .first()
            .is_some_and(|operation| operation.before.is_none());
    let limit = if fresh {
        protocol::MAX_SEED_FILES
    } else {
        protocol::MAX_BATCH_FILES
    };
    for operation in operations.iter().take(limit.min(batch_files)) {
        let Some(Entry::File(file)) = operation
            .after
            .as_ref()
            .filter(|_| operation.action == action)
        else {
            break;
        };
        if reuse.contains_key(&operation.path)
            || file.size > file_limit
            || bytes + file.size > protocol::MAX_BATCH_BYTES
            || (fresh && operation.before.is_some())
        {
            break;
        }
        bytes += file.size;
        count += 1;
    }
    count.max(1)
}

fn rename_bases(operations: &[Operation]) -> BTreeMap<String, String> {
    let mut removed = HashMap::new();
    for op in operations {
        if let (Some(Entry::File(file)), None) = (&op.before, &op.after) {
            removed.insert((op.action, file), op.path.as_str());
        }
    }
    operations
        .iter()
        .filter_map(|op| {
            let (None, Some(Entry::File(file))) = (&op.before, &op.after) else {
                return None;
            };
            let basis = *removed.get(&(op.action, file))?;
            // Copy only when the destination could be installed ahead of removals.
            if op.path.eq_ignore_ascii_case(basis) || op.path.contains('/') {
                return None;
            }
            Some((op.path.clone(), basis.to_owned()))
        })
        .collect()
}

fn transfer_order(operation: &Operation, reuse: &BTreeMap<String, String>) -> u8 {
    if reuse.contains_key(&operation.path) {
        return 0;
    }
    match &operation.after {
        None => 1,
        Some(Entry::Directory) => 2,
        _ => 3,
    }
}

fn parent_obstructed(tree: &Manifest, path: &str) -> bool {
    path.match_indices('/').any(|(end, _)| {
        matches!(
            tree.get(&path[..end]),
            Some(Entry::File(_) | Entry::Symlink(_) | Entry::Unsupported)
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn reconcile(
    path: &str,
    local: &Manifest,
    remote: &Manifest,
    l: Option<&Entry>,
    r: Option<&Entry>,
    ancestor: Option<&Entry>,
    direction: Direction,
    transitions: &BTreeMap<String, Action>,
    baseline: &Manifest,
) -> std::result::Result<Action, ConflictReason> {
    if [l, r].contains(&Some(&Entry::Unsupported)) {
        return Err(ConflictReason::UnsupportedEntry);
    }
    let action = match (l == ancestor, r == ancestor, direction) {
        (false, true, Direction::Both | Direction::Send) => Action::Send,
        (true, false, Direction::Both | Direction::Receive) => Action::Receive,
        (false, true, Direction::Receive) | (true, false, Direction::Send) => {
            return Err(ConflictReason::DirectionBlocked);
        }
        _ if ancestor.is_none() => return Err(ConflictReason::NoCommonVersion),
        _ if l.is_none() || r.is_none() => return Err(ConflictReason::DeleteVersusEdit),
        _ => return Err(ConflictReason::DivergentEdits),
    };
    if path.match_indices('/').any(|(end, _)| {
        let parent = &path[..end];
        transitions.get(parent) != Some(&action)
            && [local, remote].into_iter().any(|tree| {
                matches!(
                    tree.get(parent),
                    Some(Entry::File(_) | Entry::Symlink(_) | Entry::Unsupported)
                )
            })
    }) {
        return Err(ConflictReason::ParentObstructed);
    }
    let (source, destination, existing) = if action == Action::Send {
        (l, r, remote)
    } else {
        (r, l, local)
    };
    if destination == Some(&Entry::Directory) && source != Some(&Entry::Directory) {
        let prefix = format!("{path}/");
        if existing
            .range(prefix.clone()..)
            .take_while(|(p, _)| p.starts_with(&prefix))
            .any(|(p, entry)| baseline.get(p) != Some(entry))
        {
            return Err(ConflictReason::DirectoryHasChanges);
        }
    }
    Ok(action)
}

/// Validate custom additive ignore patterns before an endpoint is started.
/// Match only the specified policy rules, including matches on ancestor directories.
pub fn policy_matcher(patterns: &[IgnoreRule]) -> Result<impl Fn(&str) -> bool + use<>> {
    let rules = ignore::Rules::compile(patterns, &[])?;
    Ok(move |path: &str| rules.excludes(path, false))
}

pub fn validate_ignores(ignore: &[IgnoreRule]) -> Result<()> {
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
                                direction,
                                &BTreeMap::new(),
                                &tree
                            )
                            .unwrap_or(Action::Conflict),
                            expected,
                            "{base}/{left}/{right}/{direction:?}"
                        );
                    }
                }
            }
        }
    }
}
