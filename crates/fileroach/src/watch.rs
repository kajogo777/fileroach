use crate::WatchRead;
use crate::WatchSource;
#[cfg(feature = "service")]
use crate::control::{self, Reply};
use anyhow::{Result, ensure};
#[cfg(feature = "service")]
use sha2::{Digest, Sha256};
#[cfg(feature = "service")]
use std::{io, os::fd::AsRawFd, path::Path, sync::Arc};
use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{Mutex, Weak},
};
#[derive(Default)]
pub(crate) struct Hub {
    pub source: Mutex<Option<WatchSource>>,
    signal: std::sync::OnceLock<tokio::sync::watch::Sender<()>>,
    waiters: Mutex<Vec<Weak<UnixStream>>>,
}

impl Hub {
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.signal
            .get_or_init(|| tokio::sync::watch::Sender::new(()))
            .subscribe()
    }

    pub fn wake(&self) {
        if let Some(signal) = self.signal.get() {
            let _ = signal.send(());
        }
        self.waiters.lock().unwrap().retain(|weak| {
            let Some(socket) = weak.upgrade() else {
                return false;
            };
            let _ = (&*socket).write(&[1]);
            true
        });
    }

    #[cfg(feature = "service")]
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

    #[cfg(feature = "service")]
    pub fn read(
        &self,
        query: Query,
        root_dir: &Path,
        client: &UnixStream,
        status: &Mutex<control::RootStatus>,
        stopped: &std::sync::atomic::AtomicBool,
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
            if stopped.load(std::sync::atomic::Ordering::Acquire) {
                // The watcher retries on EOF against the new owner. Its existing
                // cursor still has to pass the normal journal scope checks.
                client.shutdown(std::net::Shutdown::Both)?;
                return Ok(Reply::Acknowledged);
            }
            if query.status {
                let mut snapshot = status.lock().unwrap().clone();
                let token = status_key(&snapshot)?;
                if query.seen.as_ref() != Some(&token) {
                    self.inspect_work(&mut snapshot);
                    return Ok(Reply::Status(crate::session::service_status(
                        std::collections::BTreeMap::from([(query.root, snapshot)]),
                    )));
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
                    query.cursor.as_deref(),
                )?;
                self.wake();
                return Ok(Reply::Acknowledged);
            }
            if let Some(source) = source {
                match query.read(&source, root_dir)? {
                    Some(WatchRead::Registered(cursor)) => {
                        return Ok(Reply::WatchReady { cursor });
                    }
                    Some(WatchRead::Batch(batch)) if query.seen.as_ref() != Some(&batch.token) => {
                        return Ok(Reply::WatchBatch { batch });
                    }
                    _ => {}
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

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Query {
    pub root: String,
    pub path: Option<String>,
    pub consumer: Option<String>,
    pub from_now: bool,
    pub cursor: Option<String>,
    pub status: bool,
    pub forget: bool,
    pub seen: Option<String>,
}

impl Query {
    pub(crate) fn read(
        &self,
        source: &WatchSource,
        root_dir: &std::path::Path,
    ) -> Result<Option<WatchRead>> {
        if !source.matches_root(root_dir)? {
            ensure!(
                self.cursor.is_none(),
                "watch scope changed; start a new watch for this replica"
            );
            return Ok(None);
        }
        source.read(
            &self.root,
            self.path.as_deref(),
            self.consumer.as_deref(),
            self.from_now,
            self.cursor.as_deref(),
        )
    }
}

// A checkpoint or last-change clock can advance for every file. Wake a model
// for connectivity, blockers and meaningful state transitions; keep counters in status.
#[cfg(feature = "service")]
pub fn status_key(s: &control::RootStatus) -> Result<String> {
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
