#[cfg(feature = "service")]
use crate::control::{RootState, RootStatus};
use crate::{
    conflict_page,
    control::{Choice, Reply, Request, Side},
    events::Events,
};
use anyhow::{Context, Result, bail, ensure};
use fileroach_core::{ConflictResolution, MAX_CONFLICT_CONTENT, SyncSession};
#[cfg(feature = "service")]
use std::collections::BTreeMap;
use std::io::{self, Write};

#[cfg(feature = "service")]
pub fn service_status(mut roots: BTreeMap<String, RootStatus>) -> crate::control::ServiceStatus {
    for root in roots.values_mut() {
        root.update_durability();
    }
    crate::control::ServiceStatus {
        active: roots.values().any(|root| root.state != RootState::Inactive),
        connected: roots
            .values()
            .all(|root| root.state == RootState::Connected),
        conflicts: roots.values().map(|root| root.conflicts).sum(),
        pending: roots.values().any(|root| root.pending),
        roots,
    }
}

pub(crate) fn flushed(name: &str, skipped: Option<fileroach_core::SkippedEntries>) -> Reply {
    Reply::Flushed {
        skipped: skipped
            .into_iter()
            .map(|entries| (name.to_owned(), entries))
            .collect(),
    }
}

pub(crate) fn root_request<R: io::BufRead, W: Write>(
    name: &str,
    session: &mut SyncSession<R, W>,
    request: Request,
    events: &Events,
) -> Result<Reply> {
    match request {
        Request::Flush { .. } | Request::Drain { .. } => {
            let changes = session.sync(false)?;
            events.changes(name, changes);
            let count = session.conflicts().len();
            if count != 0 {
                return Ok(Reply::Error {
                    message: format!(
                        "{count} unresolved conflicts. Run fileroach conflict list to review them"
                    ),
                    conflicts: true,
                });
            }
            if events.subscribed() {
                events.emit(crate::Event::Barrier { root: name.into() });
            }
            Ok(flushed(name, session.skipped_entries()))
        }
        Request::Diff { .. } => Ok(Reply::Diff(crate::control::LiveDiff {
            conflicts: session
                .conflicts()
                .keys()
                .take(128)
                .map(|path| (name.to_owned(), path.clone()))
                .collect(),
            truncated: session.conflicts().len() > 128,
            unavailable: Vec::new(),
        })),
        Request::Conflicts { only, after } => conflict_page::page(name, session, only, after),
        Request::ShowConflict {
            key,
            side,
            revision,
        } => {
            let contents = session.preview_conflict(
                &key.path,
                matches!(side, Side::Local),
                revision.as_deref(),
            )?;
            let revision = session.conflict_info(&key.path)?.revision;
            Ok(Reply::ConflictPreview(crate::control::ConflictPreview {
                key,
                side,
                revision,
                hex: hex::encode(contents),
            }))
        }
        Request::ResolveChecked {
            key,
            revision,
            choice,
        } => {
            let resolution = match choice {
                Choice::Keep { side: Side::Local } => ConflictResolution::KeepLocal,
                Choice::Keep { side: Side::Remote } => ConflictResolution::KeepPeer,
                Choice::Merge { hex } => {
                    ensure!(
                        hex.len() <= MAX_CONFLICT_CONTENT * 2,
                        "resolved file exceeds 128 KiB"
                    );
                    ConflictResolution::Merge(hex::decode(hex).context("invalid merged content")?)
                }
            };
            session.resolve_checked(&key.path, &revision, resolution)?;
            Ok(Reply::Resolved)
        }
        _ => bail!("unexpected root request"),
    }
}
