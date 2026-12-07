use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const MAX_DIRTY_PATHS: usize = 4096;
pub const VERIFY_INTERVAL: Duration = Duration::from_secs(300);
pub const FALLBACK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub enum Dirty {
    All,
    #[default]
    Clean,
    Paths(BTreeSet<PathBuf>),
}

pub struct Observer {
    signal: UnixStream,
    dirty: Arc<Mutex<Dirty>>,
    watcher: Option<RecommendedWatcher>,
    _sender: UnixStream,
}

impl Observer {
    pub fn watch(path: &Path, included: impl Fn(&Path) -> bool + Send + 'static) -> Result<Self> {
        let (signal, mut sender) = UnixStream::pair()?;
        signal.set_nonblocking(true)?;
        sender.set_nonblocking(true)?;
        let keepalive = sender.try_clone()?;
        let dirty = Arc::new(Mutex::new(Dirty::All));
        let callback_dirty = dirty.clone();
        let root = path.to_owned();
        let callback = move |result: notify::Result<Event>| {
            let mut dirty = callback_dirty.lock().expect("watch queue lock");
            match result {
                Ok(event) if !event.need_rescan() && !event.kind.is_access() => {
                    for path in event.paths {
                        if let Ok(relative) = path.strip_prefix(&root) {
                            if relative.as_os_str().is_empty() {
                                *dirty = Dirty::All;
                                break;
                            }
                            if included(relative) {
                                match &mut *dirty {
                                    Dirty::Clean => {
                                        *dirty =
                                            Dirty::Paths(BTreeSet::from([relative.to_owned()]));
                                    }
                                    Dirty::Paths(paths) if paths.len() < MAX_DIRTY_PATHS => {
                                        paths.insert(relative.to_owned());
                                    }
                                    _ => *dirty = Dirty::All,
                                }
                            }
                        }
                    }
                }
                Ok(event) if event.kind.is_access() && !event.need_rescan() => return,
                _ => *dirty = Dirty::All,
            }
            if !matches!(*dirty, Dirty::Clean) {
                // A full socket already has a wake-up waiting on the reader end.
                let _ = sender.write(&[1]);
            }
        };
        let watcher = (|| -> notify::Result<_> {
            let mut watcher = notify::recommended_watcher(callback)?;
            watcher.watch(path, RecursiveMode::Recursive)?;
            if let Some(parent) = path.parent() {
                watcher.watch(parent, RecursiveMode::NonRecursive)?;
            }
            Ok(watcher)
        })()
        .map_err(|error| {
            eprintln!(
                "bento: native watcher degraded for {}: {error}",
                path.display()
            )
        })
        .ok();
        Ok(Self {
            signal,
            dirty,
            watcher,
            _sender: keepalive,
        })
    }

    pub fn take(&mut self) -> Result<Dirty> {
        let mut dirty = self.dirty.lock().expect("watch queue lock");
        let mut buffer = [0; 1024];
        loop {
            match self.signal.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error).context("read filesystem wake-up"),
            }
        }
        Ok(std::mem::take(&mut *dirty))
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.signal.as_fd()
    }

    pub fn interval(&self) -> Duration {
        if self.watcher.is_some() {
            VERIFY_INTERVAL
        } else {
            FALLBACK_INTERVAL
        }
    }
}

pub fn wait(fds: &[BorrowedFd<'_>], timeout: Duration) -> io::Result<Vec<bool>> {
    let mut fds: Vec<_> = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let milliseconds = timeout.as_millis().min(i32::MAX as u128) as i32;
    // poll borrows the descriptor array for the duration of this call.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, milliseconds) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(fds.iter().map(|_| false).collect());
        }
        return Err(error);
    }
    Ok(fds.iter().map(|fd| fd.revents != 0).collect())
}
