use crate::WatchSource;
#[cfg(feature = "cli")]
use crate::control::{self, Reply, Request};
#[cfg(feature = "cli")]
use crate::{ChangeOrigin, WatchRead};
#[cfg(feature = "cli")]
use anyhow::{Context, Result, bail, ensure};
#[cfg(feature = "cli")]
use clap::Args;
#[cfg(feature = "cli")]
use sha2::{Digest, Sha256};
#[cfg(feature = "cli")]
use std::{io, os::fd::AsRawFd, path::Path, sync::Arc, thread, time::Duration};
use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{Mutex, Weak},
};
#[cfg(feature = "cli")]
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

#[derive(Default)]
pub(crate) struct Hub {
    pub source: Mutex<Option<WatchSource>>,
    waiters: Mutex<Vec<Weak<UnixStream>>>,
}

impl Hub {
    pub fn wake(&self) {
        self.waiters.lock().unwrap().retain(|weak| {
            let Some(socket) = weak.upgrade() else {
                return false;
            };
            let _ = (&*socket).write(&[1]);
            true
        });
    }

    #[cfg(feature = "cli")]
    pub fn inspect_work(&self, status: &mut control::RootStatus) {
        let source = self.source.lock().unwrap().clone();
        status.journal = if let Some(source) = source
            && source.matches_root(&status.local).unwrap_or(false)
        {
            source.recovery_work().ok().flatten()
        } else {
            crate::native::offline_work(&status.local)
        };
    }

    #[cfg(feature = "cli")]
    pub fn read(
        &self,
        query: Query,
        root_dir: &Path,
        client: &UnixStream,
        status: &Mutex<control::RootStatus>,
    ) -> Result<Reply> {
        let (read, write) = UnixStream::pair()?;
        write.set_nonblocking(true)?;
        let write = Arc::new(write);
        {
            let mut waiters = self.waiters.lock().unwrap();
            waiters.retain(|w| w.strong_count() != 0);
            ensure!(waiters.len() < 16, "too many active watches on this root");
            waiters.push(Arc::downgrade(&write));
        }
        loop {
            if query.status {
                let mut snapshot = status.lock().unwrap().clone();
                let token = status_key(&snapshot)?;
                if query.seen.as_ref() != Some(&token) {
                    self.inspect_work(&mut snapshot);
                    return Ok(crate::session::status_reply(
                        std::collections::BTreeMap::from([(query.root, snapshot)]),
                    ));
                }
            }
            let source = if query.status {
                None
            } else {
                self.source.lock().unwrap().clone()
            };
            if query.forget
                && let Some(source) = &source
            {
                ensure!(source.matches_root(root_dir)?, "root replica changed");
                source.forget(
                    &query.root,
                    query.path.as_deref(),
                    query.consumer.as_deref(),
                )?;
                self.wake();
                return Ok(Reply::Acknowledged);
            }
            if let Some(source) = source {
                let matches = source.matches_root(root_dir)?;
                ensure!(
                    matches || query.cursor.is_none(),
                    "watch scope changed; start a new watch for this replica"
                );
                if matches {
                    match source.read(
                        &query.root,
                        query.path.as_deref(),
                        query.consumer.as_deref(),
                        query.from_now,
                        query.cursor.as_deref(),
                    )? {
                        Some(WatchRead::Registered(cursor)) => {
                            return Ok(Reply::WatchReady { cursor });
                        }
                        Some(WatchRead::Batch(batch))
                            if query.seen.as_ref() != Some(&batch.token) =>
                        {
                            return Ok(Reply::WatchBatch { batch });
                        }
                        _ => {}
                    }
                }
            }
            // Subscribe before looking at the journal. A wake between the read
            // and poll stays buffered. Client closure also releases this handler.
            let mut fds = [read.as_raw_fd(), client.as_raw_fd()].map(|fd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
            // SAFETY: poll only updates revents in the two live descriptors.
            if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            ensure!(fds[1].revents == 0, "watch client disconnected");
            use std::io::Read;
            ensure!(
                (&read).read(&mut [0u8; 1024])? > 0,
                "watch wake stream closed"
            );
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Query {
    pub root: String,
    path: Option<String>,
    consumer: Option<String>,
    from_now: bool,
    cursor: Option<String>,
    pub status: bool,
    forget: bool,
    seen: Option<String>,
}

// A checkpoint or last-change clock can advance for every file. Wake a model
// for connectivity, blockers and meaningful state transitions; keep counters in status.
#[cfg(feature = "cli")]
fn status_key(s: &control::RootStatus) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        s.state,
        s.pending,
        s.pending_at_disconnect,
        &s.phase,
        &s.blocker,
        &s.skipped,
        s.conflicts,
        &s.detail,
    ))?)))
}

#[cfg(feature = "cli")]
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
                            crate::print_reply(crate::session::status_reply(roots), self.json)?;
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
