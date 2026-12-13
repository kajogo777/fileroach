use crate::control::{ConflictItem, ConflictKey, Reply};
use crate::{ConflictReason, SyncSession};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{
    io,
    ops::Bound::{Excluded, Unbounded},
};
const PAGE_BYTES: usize = 512 * 1024;
const PAGE_ITEMS: usize = 128;

pub fn rename_version(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        if let Some(remote) = fields.remove("peer") {
            fields.insert("remote".into(), remote);
        }
        if let Some(allowed) = fields.remove("can_keep_peer") {
            fields.insert("can_keep_remote".into(), allowed);
        }
    }
}

#[derive(Default)]
pub struct Conflicts {
    items: Vec<ConflictItem>,
    bytes: usize,
}

impl Conflicts {
    pub fn push(&mut self, item: ConflictItem) -> Result<bool> {
        let size = serde_json::to_vec(&item)?.len();
        ensure!(
            size <= PAGE_BYTES,
            "conflict details exceed the response limit"
        );
        if self.items.len() == PAGE_ITEMS || self.bytes + size > PAGE_BYTES {
            return Ok(false);
        }
        self.bytes += size;
        self.items.push(item);
        Ok(true)
    }

    pub fn finish(self, more: bool, unavailable: Vec<String>) -> Reply {
        let next = more
            .then(|| self.items.last().map(|item| item.key.clone()))
            .flatten();
        Reply::Conflicts {
            items: self.items,
            next,
            unavailable,
        }
    }
}

pub fn page<R: io::BufRead, W: io::Write>(
    name: &str,
    session: &SyncSession<R, W>,
    only: Option<ConflictKey>,
    after: Option<ConflictKey>,
) -> Result<Reply> {
    let mut page = Conflicts::default();
    if let Some(key) = only {
        ensure!(name == key.root, "unknown root {:?}", key.root);
        if session.conflicts().contains_key(&key.path) {
            let info = session.conflict_info(&key.path)?;
            page.push(ConflictItem { key, info })?;
        }
        return Ok(page.finish(false, Vec::new()));
    }
    let bound = match after.as_ref() {
        Some(after) if name == after.root => Excluded(after.path.as_str()),
        _ => Unbounded,
    };
    for (path, _) in session.conflicts().range::<str, _>((bound, Unbounded)) {
        let item = ConflictItem {
            key: ConflictKey {
                root: name.into(),
                path: path.clone(),
            },
            info: session.conflict_info(path)?,
        };
        if !page.push(item)? {
            return Ok(page.finish(true, Vec::new()));
        }
    }
    Ok(page.finish(false, Vec::new()))
}

pub fn reason_text(reason: ConflictReason) -> &'static str {
    match reason {
        ConflictReason::UncertainTransfer => "previous transfer outcome is uncertain",
        ConflictReason::UnsupportedEntry => "unsupported filesystem entry",
        ConflictReason::NoCommonVersion => "no common version recorded",
        ConflictReason::DivergentEdits => "both versions changed",
        ConflictReason::DeleteVersusEdit => "deleted on one side and edited on the other",
        ConflictReason::DirectionBlocked => "workspace direction blocks this change",
        ConflictReason::ParentObstructed => "a parent path is obstructed",
        ConflictReason::DirectoryHasChanges => "the directory contains independent changes",
    }
}
