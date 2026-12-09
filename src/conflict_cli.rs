use crate::{
    RootSession,
    control::{self, Choice, ConflictItem, ConflictKey, Reply, Request, Side},
    print_reply,
};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use fileroach::{ConflictReason, Entry, MAX_CONFLICT_CONTENT, StaleConflict};
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    ops::Bound::{Excluded, Unbounded},
    path::{Path, PathBuf},
    process::ExitCode,
};

const PAGE_BYTES: usize = 512 * 1024;
const PAGE_ITEMS: usize = 128;

#[derive(Subcommand)]
pub enum Command {
    /// List unresolved conflicts, available choices, and match tokens.
    List {
        /// List the conflict record for this exact workspace-relative path or named-root:path.
        #[arg(long, value_name = "PATH", conflicts_with = "after")]
        path: Option<String>,
        /// Continue after the path returned as the previous page's cursor.
        #[arg(long, value_name = "PATH")]
        after: Option<String>,
        /// Directory where fileroach sync is running.
        #[arg(long, default_value = ".", value_name = "DIR")]
        workspace: PathBuf,
        /// Write conflict records as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write the selected side's verified file contents to stdout.
    Show(ShowArgs),
    /// Resolve a conflict by keeping one side or supplying a file.
    Resolve(ResolveArgs),
}

#[derive(Args)]
pub struct ShowArgs {
    /// Workspace-relative path or named-root:path.
    path: String,
    /// Choose the local or peer file to display.
    #[arg(long)]
    side: Side,
    /// Read the version identified by the token from conflict list.
    #[arg(long = "match", aliases = ["expect", "if-conflict-revision"], value_name = "TOKEN")]
    match_token: Option<String>,
    /// Directory where fileroach sync is running.
    #[arg(long, default_value = ".", value_name = "DIR")]
    workspace: PathBuf,
    /// Return one side's bytes as hex in JSON. Use conflict list --path for conflict metadata.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct ResolveArgs {
    /// Workspace-relative path or named-root:path.
    path: String,
    /// Use the local or peer version, including a deletion.
    #[arg(
        long,
        conflicts_with = "from_file",
        required_unless_present = "from_file"
    )]
    keep: Option<Side>,
    /// Use this file's complete contents (up to 128 KiB). Use - for stdin. Requires --match.
    #[arg(long, alias = "merged", requires = "match_token", value_name = "FILE")]
    from_file: Option<PathBuf>,
    /// Apply only if both sides still match the token from conflict list.
    #[arg(long = "match", aliases = ["expect", "if-conflict-revision"], value_name = "TOKEN")]
    match_token: Option<String>,
    /// Directory where fileroach sync is running.
    #[arg(long, default_value = ".", value_name = "DIR")]
    workspace: PathBuf,
    /// Return the resolution result as JSON.
    #[arg(long)]
    json: bool,
}

impl Command {
    pub fn run(self) -> Result<ExitCode> {
        let (reply, json) = match self {
            Self::List {
                path,
                after,
                workspace,
                json,
            } => {
                let request = Request::Conflicts {
                    only: path.as_deref().map(ConflictKey::parse),
                    after: after.as_deref().map(ConflictKey::parse),
                };
                (control::request(&workspace, &request), json)
            }
            Self::Show(args) => {
                let request = Request::ShowConflict {
                    key: ConflictKey::parse(&args.path),
                    side: args.side,
                    revision: args.match_token,
                };
                (control::request(&args.workspace, &request), args.json)
            }
            Self::Resolve(args) => {
                let json = args.json;
                (args.resolve(), json)
            }
        };
        print_reply(reply.unwrap_or_else(error_reply), json)
    }
}

impl ResolveArgs {
    fn resolve(self) -> Result<Reply> {
        let key = ConflictKey::parse(&self.path);
        let request = if let Some(revision) = self.match_token {
            let choice = if let Some(file) = self.from_file {
                Choice::Merge {
                    hex: hex::encode(read_resolved_file(&file)?),
                }
            } else {
                Choice::Keep {
                    side: self.keep.context("select --keep or --from-file")?,
                }
            };
            Request::ResolveChecked {
                key,
                revision,
                choice,
            }
        } else {
            Request::Resolve {
                root: key.root,
                path: key.path,
                keep_local: matches!(self.keep, Some(Side::Local)),
            }
        };
        control::request_with_timeout(&self.workspace, &request, None)
    }
}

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

pub fn error_reply(error: anyhow::Error) -> Reply {
    if error.is::<StaleConflict>() {
        Reply::StaleConflict {
            message: "conflict changed. Run fileroach conflict list again.".into(),
        }
    } else {
        Reply::Error {
            message: format!("{error:#}"),
            conflicts: false,
        }
    }
}

pub fn reply_json(reply: &Reply) -> Result<String> {
    if !matches!(
        reply,
        Reply::Conflicts { .. } | Reply::ConflictPreview { .. }
    ) {
        return Ok(serde_json::to_string(reply)?);
    }
    // Keep the revision field available to existing CLI consumers and local daemons.
    let mut json = serde_json::to_value(reply)?;
    if let Some(items) = json["items"].as_array_mut() {
        for item in items {
            item["token"] = item["revision"].clone();
        }
    } else {
        json["token"] = json["revision"].clone();
    }
    Ok(serde_json::to_string(&json)?)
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
        println!("  token  {}", info.revision);
        let choices = [
            ("--keep local", info.can_keep_local),
            ("--keep peer", info.can_keep_peer),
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
