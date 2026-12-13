#[cfg(feature = "cli")]
use crate::control::{RootState, RootStatus};
use crate::{
    conflict_page,
    control::{Choice, Reply, Request, Side},
    events::Events,
};
use anyhow::{Context, Result, bail, ensure};
use fileroach_core::{Action, Change, ConflictResolution, MAX_CONFLICT_CONTENT, SyncSession};
#[cfg(feature = "cli")]
use std::collections::BTreeMap;
use std::io::{self, Write};

#[cfg(feature = "cli")]
pub fn status_reply(mut roots: BTreeMap<String, RootStatus>) -> Reply {
    for root in roots.values_mut() {
        root.update_durability();
    }
    Reply::Status {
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
        Request::Flush { .. } => {
            let changes = session.sync(false)?;
            emit_changes(name, &changes, &[], events)?;
            let count = session.conflicts().len();
            if count != 0 {
                return Ok(Reply::Error {
                    message: format!(
                        "{count} unresolved conflicts. Run fileroach conflict list to review them"
                    ),
                    conflicts: true,
                });
            }
            if events.json {
                let _ = events
                    .write(serde_json::json!({"type":"barrier", "root":name, "durable":true}));
            }
            Ok(flushed(name, session.skipped_entries()))
        }
        Request::Diff { .. } => Ok(Reply::Diff {
            conflicts: session
                .conflicts()
                .keys()
                .take(128)
                .map(|path| (name.to_owned(), path.clone()))
                .collect(),
            truncated: session.conflicts().len() > 128,
            unavailable: Vec::new(),
        }),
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
            Ok(Reply::ConflictPreview {
                key,
                side,
                revision,
                hex: hex::encode(contents),
            })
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

pub(crate) fn emit_changes(
    name: &str,
    changes: &[Change],
    previous: &[Change],
    events: &Events,
) -> Result<()> {
    for change in changes {
        if change.action == Action::Conflict && previous.contains(change) {
            continue;
        }
        if let Some(callback) = &events.callback {
            callback(crate::Event::Change(change));
        } else if events.json {
            let mut event = serde_json::json!({"type":"change", "root":name, "change":change});
            if change.conflict.is_some() {
                conflict_page::rename_version(&mut event["change"]["conflict"]);
            }
            events.write(event)?;
        } else {
            let operation = match (change.action, change.delete) {
                (Action::Send, false) => "send",
                (Action::Receive, false) => "receive",
                (Action::Send, true) => "delete remotely",
                (Action::Receive, true) => "delete locally",
                (Action::Conflict, _) => "conflict",
            };
            println!("{operation} {:?}", format!("{name}:{}", change.path));
        }
    }
    events.flush_human()
}
