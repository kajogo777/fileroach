use crate::control::{ConflictItem, ConflictKey, Reply};
use crate::{ConflictReason, SyncSession};
#[cfg(feature = "cli")]
use crate::{Entry, MAX_CONFLICT_CONTENT, StaleConflict};
#[cfg(feature = "cli")]
use crate::{
    conflict_review::{ConflictReview, ReviewRecord},
    control::{self, Choice, Request, Side},
    print_reply,
};
#[cfg(feature = "cli")]
use anyhow::Context;
use anyhow::{Result, ensure};
#[cfg(feature = "cli")]
use clap::{Args, Subcommand};
use serde_json::Value;
#[cfg(feature = "cli")]
use std::{
    fs::File,
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};
use std::{
    io,
    ops::Bound::{Excluded, Unbounded},
};

const PAGE_BYTES: usize = 512 * 1024;
const PAGE_ITEMS: usize = 128;

#[cfg(feature = "cli")]
#[derive(Subcommand)]
pub enum Command {
    /// List unresolved conflicts and available choices.
    List {
        /// List the conflict at this root:path.
        #[arg(long, value_name = "ROOT:PATH", conflicts_with = "after")]
        path: Option<String>,
        /// Continue after the root:path cursor returned by the previous page.
        #[arg(long, value_name = "ROOT:PATH")]
        after: Option<String>,
        /// Write conflict records as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write the selected side's verified file contents.
    Show {
        /// Conflict selector in root:path form.
        path: String,
        /// Side to display.
        #[arg(long)]
        side: Side,
        /// Write the file contents as hex in JSON.
        #[arg(long)]
        json: bool,
    },
    /// Save both versions and their review record to a new directory.
    Review {
        /// Conflict selector in root:path form.
        path: String,
        /// New directory outside all synced roots.
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        /// Write the review paths as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Review in a terminal or apply a saved decision.
    Resolve(ResolveArgs),
}

#[cfg(feature = "cli")]
#[derive(Args)]
#[command(
    after_help = "Pass root:path to review both versions and choose a side in the terminal.\nPass --review DIR with --keep or --from-file to apply a saved review."
)]
pub struct ResolveArgs {
    /// Conflict selector in root:path form.
    #[arg(required_unless_present = "review")]
    path: Option<String>,
    /// Apply a decision to the exact versions in this review.
    #[arg(
        long,
        conflicts_with = "path",
        requires = "decision",
        value_name = "DIR"
    )]
    review: Option<PathBuf>,
    /// Use the local or remote version, including a deletion.
    #[arg(long, group = "decision", requires = "review")]
    keep: Option<Side>,
    /// Use a resolved file (up to 128 KiB). Use - for stdin.
    #[arg(long, group = "decision", requires = "review", value_name = "FILE")]
    from_file: Option<PathBuf>,
    /// Write the resolution result as JSON.
    #[arg(long)]
    json: bool,
}

#[cfg(feature = "cli")]
impl Command {
    pub fn json(&self) -> bool {
        match self {
            Self::List { json, .. } | Self::Show { json, .. } | Self::Review { json, .. } => *json,
            Self::Resolve(args) => args.json,
        }
    }

    pub fn run(self, config: &Path) -> Result<ExitCode> {
        let json = self.json();
        if let Self::Review { path, output, .. } = self {
            return match ConflictKey::parse(&path)
                .and_then(|key| ConflictReview::capture(config, key))
                .and_then(|review| review.save(&output, json))
            {
                Ok(()) => Ok(ExitCode::SUCCESS),
                Err(error) => print_reply(error_reply(error), json),
            };
        }
        let result = match self {
            Self::List { path, after, .. } => (|| {
                let only = path.as_deref().map(ConflictKey::parse).transpose()?;
                let after = after.as_deref().map(ConflictKey::parse).transpose()?;
                control::request(config, &Request::Conflicts { only, after })
            })(),
            Self::Show { path, side, .. } => ConflictKey::parse(&path).and_then(|key| {
                control::request(
                    config,
                    &Request::ShowConflict {
                        key,
                        side,
                        revision: None,
                    },
                )
            }),
            Self::Resolve(args) => args.resolve(config),
            _ => unreachable!(),
        };
        print_reply(result.unwrap_or_else(error_reply), json)
    }
}

#[cfg(feature = "cli")]
impl ResolveArgs {
    fn resolve(self, config: &Path) -> Result<Reply> {
        let (record, choice) = if let Some(directory) = self.review {
            let review = ReviewRecord::open(&directory, config)?;
            let choice = if let Some(file) = self.from_file {
                Choice::Merge {
                    hex: hex::encode(read_resolved_file(&file)?),
                }
            } else {
                Choice::Keep {
                    side: self.keep.context("select --keep or --from-file")?,
                }
            };
            (review, choice)
        } else {
            ensure!(
                !self.json && io::stdin().is_terminal() && io::stdout().is_terminal(),
                "use conflict review followed by resolve --review for non-interactive resolution"
            );
            let key = ConflictKey::parse(
                self.path
                    .as_deref()
                    .context("choose a conflict root:path")?,
            )?;
            let review = ConflictReview::capture(config, key)?;
            let side = review.prompt()?;
            (review.record, Choice::Keep { side })
        };
        control::request_with_timeout(
            config,
            &Request::ResolveChecked {
                key: record.key,
                revision: record.revision,
                choice,
            },
            None,
        )
    }
}

#[cfg(feature = "cli")]
fn read_resolved_file(path: &Path) -> Result<Vec<u8>> {
    let input: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(
            File::open(path).with_context(|| format!("open resolved file {}", path.display()))?,
        )
    };
    let mut bytes = Vec::new();
    input
        .take(MAX_CONFLICT_CONTENT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_CONFLICT_CONTENT,
        "resolved file exceeds 128 KiB"
    );
    Ok(bytes)
}

#[cfg(feature = "cli")]
pub fn error_reply(error: anyhow::Error) -> Reply {
    if error.is::<StaleConflict>() {
        Reply::StaleConflict {
            message: "conflict changed. Review the updated versions before resolving.".into(),
        }
    } else {
        Reply::Error {
            message: format!("{error:#}"),
            conflicts: false,
        }
    }
}

#[cfg(feature = "cli")]
pub fn reply_json(reply: &Reply) -> Result<Value> {
    let mut json = serde_json::to_value(reply)?;
    match reply {
        Reply::Conflicts { .. } => {
            if let Some(items) = json["items"].as_array_mut() {
                for item in items {
                    rename_version(item);
                }
            }
        }
        Reply::Diff { .. } => json["scope"] = "live_conflicts".into(),
        _ => {}
    }
    Ok(json)
}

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

#[cfg(feature = "cli")]
pub fn print_page(items: &[ConflictItem], next: Option<&ConflictKey>) {
    if items.is_empty() {
        println!("No conflicts found.");
    }
    for item in items {
        let info = &item.info;
        let versions = &info.versions;
        let reason = reason_text(versions.reason);
        println!("{:?}  {reason}", item.key.selector());
        for (side, entry) in [
            ("common", &versions.common),
            ("local", &versions.local),
            ("remote", &versions.peer),
        ] {
            println!("  {side:>6}  {}", describe(entry));
        }
        let choices = [
            ("--keep local", info.can_keep_local),
            ("--keep remote", info.can_keep_peer),
            ("--from-file FILE", info.can_merge),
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

#[cfg(feature = "cli")]
pub(super) fn describe(entry: &Option<Entry>) -> String {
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

#[cfg(feature = "cli")]
pub fn print_preview(hex_content: &str) -> Result<()> {
    let bytes = hex::decode(hex_content)?;
    let stdout = io::stdout();
    if stdout.is_terminal() {
        ensure!(
            readable_text(&bytes).is_some(),
            "redirect this preview to a file or use --json"
        );
    }
    stdout.lock().write_all(&bytes)?;
    Ok(())
}

#[cfg(feature = "cli")]
pub(super) fn readable_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_control()
            && !matches!(ch, '\n' | '\t')
            && !(ch == '\r' && chars.peek() == Some(&'\n'))
        {
            return None;
        }
    }
    Some(text)
}
