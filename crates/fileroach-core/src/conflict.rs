use crate::{
    Action, ContentId, Direction, Entry, Snapshot, SyncSession, journal::Operation, operation_file,
    parent_obstructed, random_id,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{BufRead, Read, Write},
};

pub const MAX_CONFLICT_CONTENT: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictReason {
    UncertainTransfer,
    UnsupportedEntry,
    NoCommonVersion,
    DivergentEdits,
    DeleteVersusEdit,
    DirectionBlocked,
    ParentObstructed,
    DirectoryHasChanges,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Conflict {
    pub reason: ConflictReason,
    pub common: Option<Entry>,
    pub local: Option<Entry>,
    pub peer: Option<Entry>,
}

impl Conflict {
    pub(crate) fn is_regular(&self) -> bool {
        [&self.local, &self.peer]
            .into_iter()
            .all(|entry| matches!(entry, None | Some(Entry::File(_))))
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ConflictInfo {
    pub revision: String,
    pub can_keep_local: bool,
    pub can_keep_peer: bool,
    pub can_merge: bool,
    #[serde(flatten)]
    pub versions: Conflict,
}

#[derive(Debug)]
pub struct StaleConflict;

impl std::fmt::Display for StaleConflict {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("conflict changed; inspect it again")
    }
}

impl std::error::Error for StaleConflict {}

pub enum ConflictResolution {
    KeepLocal,
    KeepPeer,
    Merge(Vec<u8>),
}

impl<R: BufRead, W: Write> SyncSession<R, W> {
    pub fn conflicts(&self) -> &BTreeMap<String, Conflict> {
        &self.conflicts
    }

    pub fn conflict_info(&self, path: &str) -> Result<ConflictInfo> {
        let versions = self.reported_conflict(path, None)?;
        let regular = versions.is_regular() && versions.reason != ConflictReason::ParentObstructed;
        let local_clear = !parent_obstructed(&self.local.manifest, path);
        let peer_clear = !parent_obstructed(&self.peer.manifest, path);
        Ok(ConflictInfo {
            revision: self.conflict_revision(path, versions)?,
            can_keep_local: regular && peer_clear && !matches!(self.direction, Direction::Receive),
            can_keep_peer: regular && local_clear && !matches!(self.direction, Direction::Send),
            can_merge: regular
                && local_clear
                && peer_clear
                && matches!(self.direction, Direction::Both),
            versions: versions.clone(),
        })
    }

    fn conflict_revision(&self, path: &str, conflict: &Conflict) -> Result<String> {
        let mut versions = [
            (self.local.id.as_str(), &conflict.local),
            (self.journal.peer_id(), &conflict.peer),
        ];
        versions.sort_unstable_by_key(|(id, _)| *id);
        let identity = serde_json::to_vec(&(path, conflict.reason, &conflict.common, versions))?;
        Ok(hex::encode(Sha256::digest(identity)))
    }

    fn reported_conflict(&self, path: &str, revision: Option<&str>) -> Result<&Conflict> {
        let Some(conflict) = self.conflicts.get(path) else {
            if revision.is_some() {
                return Err(StaleConflict.into());
            }
            anyhow::bail!("no reported conflict for that path");
        };
        if let Some(revision) = revision {
            ensure!(
                self.conflict_revision(path, conflict)? == revision,
                StaleConflict
            );
        }
        Ok(conflict)
    }

    /// Read and verify one reported file revision without publishing anything.
    pub fn preview_conflict(
        &mut self,
        path: &str,
        local: bool,
        revision: Option<&str>,
    ) -> Result<Vec<u8>> {
        let conflict = self.reported_conflict(path, revision)?;
        let entry = if local {
            &conflict.local
        } else {
            &conflict.peer
        };
        let Some(Entry::File(file)) = entry else {
            if entry.is_none() {
                anyhow::bail!("the selected side is missing");
            }
            anyhow::bail!("the selected side is not a regular file");
        };
        ensure!(
            file.size <= MAX_CONFLICT_CONTENT as u64,
            "conflict preview exceeds 128 KiB"
        );
        let file = file.clone();
        let bytes = if local {
            let mut bytes = Vec::new();
            self.local
                .open_file(path, &file)?
                .take(file.size + 1)
                .read_to_end(&mut bytes)?;
            bytes
        } else {
            let bytes = self.peer.preview(path, &file);
            if bytes.is_err() {
                self.usable = false;
            }
            bytes?
        };
        ensure!(
            bytes.len() as u64 == file.size
                && <[u8; 32]>::from(Sha256::digest(&bytes)) == file.hash.0,
            StaleConflict
        );
        Ok(bytes)
    }

    /// Resolve a reported file conflict after checking that both versions are unchanged.
    pub fn resolve(&mut self, path: &str, keep_local: bool) -> Result<()> {
        let resolution = if keep_local {
            ConflictResolution::KeepLocal
        } else {
            ConflictResolution::KeepPeer
        };
        self.resolve_conflict(path, None, resolution)
    }

    pub fn resolve_checked(
        &mut self,
        path: &str,
        revision: &str,
        resolution: ConflictResolution,
    ) -> Result<()> {
        self.resolve_conflict(path, Some(revision), resolution)
    }

    fn resolve_conflict(
        &mut self,
        path: &str,
        revision: Option<&str>,
        resolution: ConflictResolution,
    ) -> Result<()> {
        let expected = self.reported_conflict(path, revision)?.clone();
        ensure!(
            expected.is_regular() && expected.reason != ConflictReason::ParentObstructed,
            "move the obstructing entry or filesystem type conflict out of the way first"
        );
        let (action, before, after, merged) = match resolution {
            ConflictResolution::KeepLocal => {
                ensure!(
                    !matches!(self.direction, Direction::Receive),
                    "root only permits changes from the remote"
                );
                (
                    Action::Send,
                    expected.peer.clone(),
                    expected.local.clone(),
                    None,
                )
            }
            ConflictResolution::KeepPeer => {
                ensure!(
                    !matches!(self.direction, Direction::Send),
                    "root only permits local changes"
                );
                (
                    Action::Receive,
                    expected.local.clone(),
                    expected.peer.clone(),
                    None,
                )
            }
            ConflictResolution::Merge(bytes) => {
                ensure!(
                    matches!(self.direction, Direction::Both),
                    "merged content requires a bidirectional root"
                );
                ensure!(
                    bytes.len() <= MAX_CONFLICT_CONTENT,
                    "merged file exceeds 128 KiB"
                );
                let executable = matches!(expected.local.as_ref().or(expected.peer.as_ref()), Some(Entry::File(file)) if file.executable);
                let file = Snapshot {
                    size: bytes.len() as u64,
                    hash: ContentId(Sha256::digest(&bytes).into()),
                    executable,
                };
                (
                    Action::Send,
                    expected.peer.clone(),
                    Some(Entry::File(file)),
                    Some(bytes),
                )
            }
        };
        self.initial = true;
        self.local.refresh(true, false)?;
        if let Err(error) = self.peer.scan(true, false) {
            self.usable = false;
            return Err(error);
        }
        ensure!(
            self.local.manifest.get(path) == expected.local.as_ref()
                && self.peer.manifest.get(path) == expected.peer.as_ref(),
            StaleConflict
        );
        let destination = if action == Action::Send {
            &self.peer.manifest
        } else {
            &self.local.manifest
        };
        ensure!(
            !parent_obstructed(destination, path),
            "move the obstructing parent entry out of the way first"
        );
        ensure!(
            merged.is_none() || !parent_obstructed(&self.local.manifest, path),
            "move the obstructing local parent entry out of the way first"
        );
        let operation = Operation {
            streaming: false,
            resume_resolution: true,
            install_generation: None,
            id: random_id()?,
            root: self.local.id.clone(),
            path: path.to_owned(),
            action,
            before,
            after,
        };
        self.journal
            .prepare(&self.baseline, std::slice::from_ref(&operation))?;
        let result = self.apply_resolution(&operation, expected.local.as_ref(), merged);
        if result.is_err() {
            self.usable = false;
        }
        result
    }

    fn apply_resolution(
        &mut self,
        operation: &Operation,
        local_before: Option<&Entry>,
        merged: Option<Vec<u8>>,
    ) -> Result<()> {
        let path = &operation.path;
        if let Some(bytes) = merged {
            // The pending record is already durable. If peer publication is interrupted,
            // reconciliation can retry while the reviewed peer version still matches.
            self.local.put(
                path,
                operation_file(operation),
                local_before,
                &mut std::io::Cursor::new(bytes),
            )?;
            self.local.remember(path, operation.after.clone())?;
            crate::crash_at("resolution.after_merge_install");
        }
        if operation.action == Action::Send && matches!(operation.after, Some(Entry::File(_))) {
            self.peer
                .put(std::slice::from_ref(operation), &self.local)?;
        } else {
            self.transfer(operation, || Ok(()))?;
        }
        crate::crash_at("resolution.after_peer_confirmation");
        self.update_after_apply(operation)?;
        self.local.advance()?;
        let generation = if operation.action == Action::Send {
            self.peer.generation
        } else {
            self.peer.barrier()?
        };
        self.journal.finish(
            &mut self.baseline,
            [(path.clone(), operation.after.clone())],
            &[],
            Some(generation),
        )?;
        self.compact_local_receipts()?;
        self.conflicts.remove(path);
        // Verification refreshed both indices, including unrelated edits.
        self.initial = true;
        Ok(())
    }
}
