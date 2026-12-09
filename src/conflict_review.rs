use crate::{
    conflict_cli::{describe, readable_text},
    control::{self, ConflictItem, ConflictKey, Reply, Request, Side},
};
use anyhow::{Context, Result, bail, ensure};
use fileroach::{Entry, MAX_CONFLICT_CONTENT, StaleConflict};
use serde::{Deserialize, Serialize};
use std::{
    fs::{DirBuilder, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const REVIEW_FILE: &str = "review.json";
const MAX_REVIEW_BYTES: u64 = 512 * 1024;
const TERMINAL_PREVIEW_BYTES: usize = 4096;

#[derive(Deserialize, Serialize)]
pub struct ReviewRecord {
    config: PathBuf,
    pub key: ConflictKey,
    pub revision: String,
}

pub struct ConflictReview {
    pub record: ReviewRecord,
    conflict: ConflictItem,
    local: Option<Vec<u8>>,
    remote: Option<Vec<u8>>,
    local_roots: Vec<PathBuf>,
}

impl ReviewRecord {
    pub fn open(directory: &Path, config: &Path) -> Result<Self> {
        let path = directory.join(REVIEW_FILE);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .with_context(|| format!("open review {}", path.display()))?;
        ensure!(
            file.metadata()?.is_file(),
            "review record must be a regular file"
        );
        let mut bytes = Vec::new();
        file.take(MAX_REVIEW_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_REVIEW_BYTES,
            "review record exceeds the size limit"
        );
        let review: Self = serde_json::from_slice(&bytes).context("read saved conflict review")?;
        ensure!(
            review.config == config,
            "review belongs to config {}. Use --config to select it",
            review.config.display()
        );
        Ok(review)
    }
}

impl ConflictReview {
    pub fn capture(config: &Path, key: ConflictKey) -> Result<Self> {
        let Reply::Status { roots, .. } =
            checked_reply(control::request(config, &Request::Status { root: None })?)?
        else {
            bail!("expected root status from the sync session");
        };
        let local_roots = roots.into_values().map(|root| root.local).collect();
        let request = Request::Conflicts {
            only: Some(key.clone()),
            after: None,
        };
        let Reply::Conflicts { mut items, .. } =
            checked_reply(control::request(config, &request)?)?
        else {
            bail!("expected a conflict record from the sync session");
        };
        let conflict = items
            .pop()
            .with_context(|| format!("no conflict for {:?}", key.selector()))?;
        let versions = &conflict.info.versions;
        let local = read_version(config, &conflict, Side::Local, versions.local.as_ref())?;
        let remote = read_version(config, &conflict, Side::Remote, versions.peer.as_ref())?;
        Ok(Self {
            record: ReviewRecord {
                config: config.to_owned(),
                key: conflict.key.clone(),
                revision: conflict.info.revision.clone(),
            },
            conflict,
            local,
            remote,
            local_roots,
        })
    }

    pub fn save(&self, output: &Path, json: bool) -> Result<()> {
        let name = output
            .file_name()
            .context("choose a new review directory")?;
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let directory = parent
            .canonicalize()
            .context("open parent of review directory")?
            .join(name);
        ensure!(
            !self
                .local_roots
                .iter()
                .any(|root| directory.starts_with(root)),
            "put the review directory outside the synced roots"
        );
        DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .with_context(|| format!("create new review directory {}", directory.display()))?;
        let local = write_version(&directory, "local", self.local.as_deref())?;
        let remote = write_version(&directory, "remote", self.remote.as_deref())?;
        write_file(
            &directory.join(REVIEW_FILE),
            &serde_json::to_vec_pretty(&self.record)?,
        )?;
        if json {
            println!(
                "{}",
                serde_json::json!({"type":"review", "directory":directory, "local":local, "remote":remote})
            );
        } else {
            println!("Review saved to {}", directory.display());
            for (name, path, entry) in [
                ("local", local, &self.conflict.info.versions.local),
                ("remote", remote, &self.conflict.info.versions.peer),
            ] {
                if let Some(path) = path {
                    println!("  {name:<5}  {}", path.display());
                } else {
                    println!("  {name:<5}  {}", describe(entry));
                }
            }
        }
        Ok(())
    }

    pub fn prompt(&self) -> Result<Side> {
        let conflict = &self.conflict;
        let info = &conflict.info;
        ensure!(
            info.can_keep_local || info.can_keep_peer,
            "no side can be kept for this conflict. Run fileroach conflict list for details"
        );
        println!("Reviewing {:?}", conflict.key.selector());
        for (label, metadata, contents) in [
            ("Local", &info.versions.local, self.local.as_deref()),
            ("Remote", &info.versions.peer, self.remote.as_deref()),
        ] {
            println!("\n{label}  {}", describe(metadata));
            match contents {
                Some(bytes) => match readable_text(bytes) {
                    Some("") => println!("  (empty file)"),
                    Some(text) => {
                        let end = text.floor_char_boundary(text.len().min(TERMINAL_PREVIEW_BYTES));
                        for line in text[..end].lines() {
                            println!("  {line}");
                        }
                        if end < text.len() {
                            println!(
                                "  (preview shortened. Use conflict review to save the full file.)"
                            );
                        }
                    }
                    None => println!("  (binary preview available through conflict review)"),
                },
                None if matches!(metadata, Some(Entry::File(_))) => {
                    println!("  (file exceeds the preview limit)")
                }
                None => {}
            }
        }
        let mut choices = Vec::new();
        if info.can_keep_local {
            choices.push(if info.versions.local.is_none() {
                "local (delete the file)"
            } else {
                "local"
            });
        }
        if info.can_keep_peer {
            choices.push(if info.versions.peer.is_none() {
                "remote (delete the file)"
            } else {
                "remote"
            });
        }
        println!("\nChoose {}. Press Enter to cancel.", choices.join(" or "));
        let mut input = io::stdin().lock();
        loop {
            print!("Keep: ");
            io::stdout().flush()?;
            let mut answer = String::new();
            input.read_line(&mut answer)?;
            match answer.trim() {
                "local" | "l" if info.can_keep_local => return Ok(Side::Local),
                "remote" | "r" if info.can_keep_peer => return Ok(Side::Remote),
                "" | "q" | "cancel" => bail!("resolution cancelled"),
                _ => eprintln!("Choose {} or press Enter to cancel.", choices.join(" or ")),
            }
        }
    }
}

fn read_version(
    config: &Path,
    item: &ConflictItem,
    side: Side,
    entry: Option<&Entry>,
) -> Result<Option<Vec<u8>>> {
    let Some(Entry::File(file)) = entry else {
        return Ok(None);
    };
    if file.size > MAX_CONFLICT_CONTENT as u64 {
        return Ok(None);
    }
    let request = Request::ShowConflict {
        key: item.key.clone(),
        side,
        revision: Some(item.info.revision.clone()),
    };
    let Reply::ConflictPreview { revision, hex, .. } =
        checked_reply(control::request(config, &request)?)?
    else {
        bail!("expected a conflict preview from the sync session");
    };
    ensure!(revision == item.info.revision, StaleConflict);
    Ok(Some(hex::decode(hex).context("decode conflict preview")?))
}

fn checked_reply(reply: Reply) -> Result<Reply> {
    match reply {
        Reply::StaleConflict { .. } => Err(StaleConflict.into()),
        Reply::Error { message, .. } => bail!("{message}"),
        reply => Ok(reply),
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(bytes)
        .with_context(|| format!("write review file {}", path.display()))
}

fn write_version(directory: &Path, label: &str, content: Option<&[u8]>) -> Result<Option<PathBuf>> {
    let Some(bytes) = content else {
        return Ok(None);
    };
    let path = directory.join(label);
    write_file(&path, bytes)?;
    Ok(Some(path))
}
