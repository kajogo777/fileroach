use crate::control::{self, Reply, Request};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use fileroach::WatchSource;
use std::{
    io::{self, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::Path,
    sync::{Arc, Mutex, Weak},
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

    pub fn read(&self, query: Query, root_dir: &Path, client: &UnixStream) -> Result<Reply> {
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
            let source = self.source.lock().unwrap().clone();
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
            if let Some(source) = source
                && source.matches_root(root_dir)?
                && let Some(batch) = source.read(
                    &query.root,
                    query.path.as_deref(),
                    query.consumer.as_deref(),
                    query.from_now,
                )?
            {
                if query.register {
                    return Ok(Reply::WatchReady);
                }
                if let Some(batch) = batch
                    && Some(&batch.token) != query.seen.as_ref()
                {
                    return Ok(Reply::WatchBatch { batch });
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
    register: bool,
    forget: bool,
    seen: Option<String>,
}

impl Options {
    pub fn run(self, config: &Path) -> Result<()> {
        let mut q = Query {
            root: self.root,
            path: self.path,
            consumer: self.consumer,
            from_now: self.from_now,
            register: self.ready,
            forget: self.forget,
            seen: None,
        };
        let mut delay = Duration::from_millis(100);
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
                    thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_secs(2));
                    continue;
                }
                Err(e) => return Err(e),
            };
            match reply {
                Reply::Acknowledged if self.forget => return Ok(()),
                Reply::WatchReady => {
                    q.register = false;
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
                        print!(
                            "{}  {}  {} {:?}",
                            batch.token, q.root, first.action, first.path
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
