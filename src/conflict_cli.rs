use crate::{
    RootSession,
    control::{ConflictItem, ConflictKey, Reply},
};
use anyhow::{Context, Result, ensure};
use fileroach::{ConflictReason, Entry, MAX_CONFLICT_CONTENT, StaleConflict};
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    ops::Bound::{Excluded, Unbounded},
    path::Path,
};

const PAGE_BYTES: usize = 512 * 1024;
const PAGE_ITEMS: usize = 128;

pub fn read_merge(path: &Path) -> Result<Vec<u8>> {
    let input: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(path).with_context(|| format!("open merged file {}", path.display()))?)
    };
    let mut bytes = Vec::new();
    input
        .take(MAX_CONFLICT_CONTENT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_CONFLICT_CONTENT,
        "merged file exceeds 128 KiB"
    );
    Ok(bytes)
}

pub fn error_reply(error: anyhow::Error) -> Reply {
    if error.is::<StaleConflict>() {
        Reply::StaleConflict {
            message: error.to_string(),
        }
    } else {
        Reply::Error {
            message: format!("{error:#}"),
            conflicts: false,
        }
    }
}

pub fn page(
    roots: &[RootSession<'_>],
    only: Option<ConflictKey>,
    after: Option<ConflictKey>,
) -> Result<Reply> {
    if let Some(key) = only {
        let root = roots
            .iter()
            .find(|root| root.name == key.root)
            .with_context(|| format!("unknown root {:?}", key.root))?;
        let mut items = Vec::new();
        if root.session.conflicts().contains_key(&key.path) {
            let info = root.session.conflict_info(&key.path)?;
            let item = ConflictItem { key, info };
            ensure!(
                serde_json::to_vec(&item)?.len() <= PAGE_BYTES,
                "conflict details exceed the response limit"
            );
            items.push(item);
        }
        return Ok(Reply::Conflicts { items, next: None });
    }
    let mut items: Vec<ConflictItem> = Vec::new();
    let mut bytes = 0;
    for root in roots {
        let bound = match after.as_ref() {
            Some(after) if root.name < after.root.as_str() => continue,
            Some(after) if root.name == after.root => Excluded(after.path.as_str()),
            _ => Unbounded,
        };
        for (path, _) in root.session.conflicts().range::<str, _>((bound, Unbounded)) {
            let item = ConflictItem {
                key: ConflictKey {
                    root: root.name.to_owned(),
                    path: path.to_owned(),
                },
                info: root.session.conflict_info(path)?,
            };
            let size = serde_json::to_vec(&item)?.len();
            ensure!(
                size <= PAGE_BYTES,
                "conflict details exceed the response limit"
            );
            if items.len() == PAGE_ITEMS || bytes + size > PAGE_BYTES {
                let next = items.last().map(|item| item.key.clone());
                return Ok(Reply::Conflicts { items, next });
            }
            bytes += size;
            items.push(item);
        }
    }
    Ok(Reply::Conflicts { items, next: None })
}

pub fn print_page(items: &[ConflictItem], next: Option<&ConflictKey>) {
    if items.is_empty() {
        println!("No conflicts found.");
    }
    for item in items {
        let info = &item.info;
        let versions = &info.versions;
        let reason = match versions.reason {
            ConflictReason::UncertainTransfer => "previous transfer outcome is uncertain",
            ConflictReason::UnsupportedEntry => "unsupported filesystem entry",
            ConflictReason::NoCommonVersion => "no common version recorded",
            ConflictReason::DivergentEdits => "both versions changed",
            ConflictReason::DeleteVersusEdit => "deleted on one side and edited on the other",
            ConflictReason::DirectionBlocked => "workspace direction blocks this change",
            ConflictReason::ParentObstructed => "a parent path is obstructed",
            ConflictReason::DirectoryHasChanges => "the directory contains independent changes",
        };
        println!("{:?}  {reason}", item.key.selector());
        for (side, entry) in [
            ("common", &versions.common),
            ("local", &versions.local),
            ("peer", &versions.peer),
        ] {
            println!("  {side:>6}  {}", describe(entry));
        }
        println!("  revision  {}", info.revision);
        let choices = [
            ("--keep local", info.can_keep_local),
            ("--keep peer", info.can_keep_peer),
            ("--merged FILE", info.can_merge),
        ]
        .into_iter()
        .filter_map(|(label, available)| available.then_some(label))
        .collect::<Vec<_>>();
        if choices.is_empty() {
            println!("  Move the obstructing entry out of the way before resolving.");
        } else {
            println!("  Choices  {}", choices.join(", "));
        }
    }
    if let Some(next) = next {
        println!("More conflicts. Next cursor  {:?}", next.selector());
    }
}

fn describe(entry: &Option<Entry>) -> String {
    match entry {
        None => "missing".to_owned(),
        Some(Entry::File(file)) => format!(
            "{} bytes{}  SHA-256 {}",
            file.size,
            if file.executable { ", executable" } else { "" },
            hex::encode(file.hash.0)
        ),
        Some(Entry::Directory) => "directory".to_owned(),
        Some(Entry::Symlink(target)) => format!("symlink to {target:?}"),
        Some(Entry::Unsupported) => "unsupported entry".to_owned(),
    }
}

pub fn print_preview(hex_content: &str) -> Result<()> {
    let bytes = hex::decode(hex_content)?;
    let stdout = io::stdout();
    if stdout.is_terminal() {
        let readable = std::str::from_utf8(&bytes).is_ok_and(|text| {
            text.chars()
                .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\t' | '\r'))
        });
        ensure!(readable, "redirect this preview to a file or use --json");
    }
    stdout.lock().write_all(&bytes)?;
    Ok(())
}
