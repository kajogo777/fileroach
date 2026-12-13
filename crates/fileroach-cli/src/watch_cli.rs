use crate::control::{self, Reply, Request};
use anyhow::{Context, Result, bail};
use clap::Args;
use fileroach::{
    ChangeOrigin,
    cli_support::{WatchQuery as Query, status_key, status_reply},
};
use std::{
    io::{self, Write},
    path::Path,
    thread,
    time::Duration,
};
#[derive(Args)]
pub(crate) struct Options {
    #[arg(long)]
    pub root: String,
    /// Watch this exact root-relative path. Initially return its confirmed version if present.
    #[arg(long)]
    path: Option<String>,
    /// Use an independent cursor for another consumer of this filter.
    #[arg(long)]
    consumer: Option<String>,
    /// On first registration start at the current checkpoint, even for an existing path.
    #[arg(long)]
    from_now: bool,
    /// Exit after one delivery, leaving it available until acknowledged.
    #[arg(long)]
    once: bool,
    /// Follow live root status transitions. This latest-state view needs no ack.
    #[arg(long, conflicts_with_all=["path","consumer","from_now","forget","ready"])]
    status: bool,
    /// Discard this reader cursor and its pending deliveries.
    #[arg(long, conflicts_with_all=["from_now","once","ready"])]
    forget: bool,
    /// Print a registration receipt before waiting.
    #[arg(long)]
    ready: bool,
    #[arg(long)]
    pub json: bool,
}

impl Options {
    pub fn run(self, config: &Path, inactive: impl Fn(&str) -> Result<Reply>) -> Result<()> {
        let mut q = Query {
            root: self.root,
            path: self.path,
            consumer: self.consumer,
            from_now: self.from_now,
            cursor: None,
            status: self.status,
            forget: self.forget,
            seen: None,
        };
        let mut delay = Duration::from_millis(100);
        let mut offline = false;
        let mut was_unconfirmed = false;
        loop {
            let req = Request::Watch(q);
            let result = control::request_with_timeout(config, &req, None);
            let Request::Watch(query) = req else {
                unreachable!()
            };
            q = query;
            let reply = match result {
                Ok(r) => {
                    delay = Duration::from_millis(100);
                    offline = false;
                    r
                }
                Err(e)
                    if e.is::<control::NoSession>()
                        || e.downcast_ref::<io::Error>().is_some_and(|e| {
                            matches!(
                                e.kind(),
                                io::ErrorKind::ConnectionReset
                                    | io::ErrorKind::UnexpectedEof
                                    | io::ErrorKind::BrokenPipe
                            )
                        }) =>
                {
                    if self.status
                        && !offline
                        && let Reply::Status { mut roots, .. } = inactive(&q.root)?
                    {
                        offline = true;
                        let root = roots
                            .get_mut(&q.root)
                            .context("missing watch root status")?;
                        root.pending_at_disconnect |= was_unconfirmed;
                        let key = status_key(root)?;
                        if q.seen.as_ref() != Some(&key) {
                            q.seen = Some(key);
                            crate::print_reply(status_reply(roots), self.json)?;
                            io::stdout().flush()?;
                            if self.once {
                                return Ok(());
                            }
                        }
                    }
                    thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(2));
                    continue;
                }
                Err(e) => return Err(e),
            };
            match reply {
                Reply::Acknowledged if self.forget => return Ok(()),
                reply @ Reply::Status { .. } if self.status => {
                    if let Reply::Status { roots, .. } = &reply {
                        let root = &roots[&q.root];
                        q.seen = Some(status_key(root)?);
                        was_unconfirmed = root.durability == control::Durability::Unconfirmed;
                    }
                    crate::print_reply(reply, self.json)?;
                    if self.once {
                        return Ok(());
                    }
                }
                Reply::WatchReady { cursor } => {
                    q.cursor = Some(cursor);
                    if !self.ready {
                        continue;
                    }
                    if self.json {
                        println!("{}", serde_json::json!({"type":"ready","root":q.root}));
                    } else {
                        println!("ready  {}", q.root);
                    }
                }
                Reply::WatchBatch { batch } => {
                    if self.json {
                        println!(
                            "{}",
                            serde_json::json!({"type":"changes","root":q.root,"token":batch.token,"changes":batch.changes})
                        );
                    } else {
                        let first = batch.changes.first().context("empty watch delivery")?;
                        let origin = match first.origin {
                            ChangeOrigin::Local => "local",
                            ChangeOrigin::Peer => "peer",
                            ChangeOrigin::Both => "both",
                            ChangeOrigin::Unknown => "unknown",
                        };
                        print!(
                            "{}  {}  {} {:?} · {}",
                            batch.token, q.root, first.action, first.path, origin
                        );
                        if batch.changes.len() > 1 {
                            print!("  +{} more", batch.changes.len() - 1);
                        }
                        println!();
                    }
                    if self.once {
                        return Ok(());
                    }
                    q.seen = Some(batch.token);
                }
                Reply::Error { message, .. } => bail!("{message}"),
                _ => bail!("unexpected watch reply"),
            }
            io::stdout().flush()?;
        }
    }
}
