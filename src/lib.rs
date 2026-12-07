//! Filesystem reconciliation over an authenticated, bidirectional byte stream.
#[cfg(not(unix))]
compile_error!("Bento currently supports Unix filesystems");

mod protocol;
mod workspace;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{BufRead, Write},
    path::Path,
};
use workspace::{Baseline, Entry, Manifest, Snapshot, Workspace};

pub use protocol::{Peer, serve};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Both,
    Send,
    Receive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Send,
    Receive,
    Conflict,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub action: Action,
    pub delete: bool,
}

pub struct SyncSession<R, W> {
    local: Workspace,
    peer: Peer<R, W>,
    direction: Direction,
    baseline: Baseline,
    usable: bool,
}

impl<R: BufRead, W: Write> SyncSession<R, W> {
    pub fn new(
        root: &Path,
        mut peer: Peer<R, W>,
        ignore: &[String],
        direction: Direction,
    ) -> Result<Self> {
        let local = Workspace::open(root, ignore)?;
        let id = peer.hello(ignore)?;
        ensure!(
            id != local.id,
            "both endpoints identify as the same replica"
        );
        let baseline = local.load_baseline(&id, ignore)?;
        Ok(Self {
            local,
            peer,
            direction,
            baseline,
            usable: true,
        })
    }

    /// Reconcile a scanned revision. A failed round closes this session to further use.
    pub fn sync(&mut self, dry_run: bool) -> Result<Vec<Change>> {
        ensure!(self.usable, "open a new peer session after a failed sync");
        let result = self.sync_round(dry_run);
        self.usable = result.is_ok();
        result
    }

    fn sync_round(&mut self, dry_run: bool) -> Result<Vec<Change>> {
        let local = self.local.scan()?;
        let remote = self.peer.scan()?;
        let paths: BTreeSet<_> = local
            .keys()
            .chain(remote.keys())
            .chain(self.baseline.files.keys())
            .chain(self.baseline.pending.iter())
            .collect();
        let mut next = self.baseline.clone();
        let mut changes = Vec::new();
        let mut transfers = Vec::new();

        for path in paths {
            let l = local.get(path);
            let r = remote.get(path);
            let ancestor = self.baseline.files.get(path);
            if l == r {
                next.record(path, file(l));
                continue;
            }
            let action = if self.baseline.pending.contains(path) {
                // The previous connection ended without recording an outcome.
                Action::Conflict
            } else {
                if ancestor.is_none()
                    && matches!(
                        (l, r),
                        (Some(Entry::Directory), None) | (None, Some(Entry::Directory))
                    )
                {
                    continue;
                }
                reconcile(path, &local, remote, l, r, ancestor, self.direction)
            };
            let (source, destination) = match action {
                Action::Send => (file(l), file(r)),
                Action::Receive => (file(r), file(l)),
                Action::Conflict => (None, None),
            };
            changes.push(Change {
                path: path.clone(),
                action,
                delete: action != Action::Conflict && source.is_none(),
            });
            if action != Action::Conflict && !dry_run {
                transfers.push(Transfer {
                    path: path.clone(),
                    action,
                    source: source.cloned(),
                    destination: destination.cloned(),
                });
            }
        }

        if !transfers.is_empty() {
            next.pending
                .extend(transfers.iter().map(|item| item.path.clone()));
            self.local.save_baseline(&next)?;
        }
        for (index, transfer) in transfers.iter().enumerate() {
            if let Err(error) = self.transfer(transfer) {
                // The failed transfer may have crossed the wire before the connection
                // failed. Operations after it have definitely not started.
                for untouched in &transfers[index + 1..] {
                    next.pending.remove(&untouched.path);
                }
                self.local.save_baseline(&next)?;
                return Err(error);
            }
            next.record(&transfer.path, transfer.source.as_ref());
        }
        if !dry_run && (!transfers.is_empty() || next != self.baseline) {
            self.local.save_baseline(&next)?;
            self.baseline = next;
        }
        Ok(changes)
    }

    fn transfer(&mut self, transfer: &Transfer) -> Result<()> {
        let path = &transfer.path;
        match (
            transfer.action,
            transfer.source.as_ref(),
            transfer.destination.as_ref(),
        ) {
            (Action::Send, Some(file), before) => {
                self.peer
                    .put(path, file, before, self.local.open_file(path, file)?)
            }
            (Action::Receive, Some(file), before) => self
                .peer
                .get(path, file, |body| self.local.put(path, file, before, body)),
            (Action::Send, None, Some(before)) => self.peer.delete(path, before),
            (Action::Receive, None, Some(before)) => self.local.delete(path, before),
            _ => unreachable!("reconciliation invariant"),
        }
    }
}

struct Transfer {
    path: String,
    action: Action,
    source: Option<Snapshot>,
    destination: Option<Snapshot>,
}

fn file(entry: Option<&Entry>) -> Option<&Snapshot> {
    match entry {
        Some(Entry::File(file)) => Some(file),
        _ => None,
    }
}

fn reconcile(
    path: &str,
    local: &Manifest,
    remote: &Manifest,
    l: Option<&Entry>,
    r: Option<&Entry>,
    ancestor: Option<&Snapshot>,
    direction: Direction,
) -> Action {
    if [l, r]
        .into_iter()
        .flatten()
        .any(|entry| !matches!(entry, Entry::File(_)))
        || path.match_indices('/').any(|(end, _)| {
            [local, remote].into_iter().any(|tree| {
                matches!(
                    tree.get(&path[..end]),
                    Some(Entry::File(_) | Entry::Unsupported)
                )
            })
        })
    {
        return Action::Conflict;
    }
    match (file(l) == ancestor, file(r) == ancestor, direction) {
        (false, true, Direction::Both | Direction::Send) => Action::Send,
        (true, false, Direction::Both | Direction::Receive) => Action::Receive,
        _ => Action::Conflict,
    }
}
