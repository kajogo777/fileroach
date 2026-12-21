#[cfg(target_os = "linux")]
use crate::workspace::Entry;
#[cfg(target_os = "macos")]
mod macos;
use crate::workspace::Patch;
use anyhow::{Context, Result};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, os::unix::fs::MetadataExt};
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
// Linux registers directories before the first workspace scan. Stop building
// that index at a fixed bound and use the existing polling fallback.
#[cfg(target_os = "linux")]
const MAX_WATCHES: usize = 65_536;
pub const VERIFY_INTERVAL: Duration = Duration::from_secs(300);
pub const FALLBACK_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Default)]
pub enum Dirty {
    All,
    #[default]
    Clean,
    Paths(BTreeSet<PathBuf>),
}

impl Dirty {
    fn insert(&mut self, path: &Path) {
        match self {
            Self::Clean => *self = Self::Paths(BTreeSet::from([path.to_owned()])),
            Self::Paths(paths) if paths.len() < MAX_DIRTY_PATHS => {
                paths.insert(path.to_owned());
            }
            _ => *self = Self::All,
        }
    }
}

pub struct Observer {
    signal: UnixStream,
    dirty: Arc<Mutex<Dirty>>,
    watcher: Option<RecommendedWatcher>,
    _sender: UnixStream,
    root: PathBuf,
    #[cfg(target_os = "linux")]
    watched: BTreeMap<PathBuf, (u64, u64)>,
    #[cfg(target_os = "macos")]
    hints: Option<macos::VnodeHints>,
}

impl Observer {
    pub fn watch(
        path: &Path,
        _directory: BorrowedFd<'_>,
        included: impl Fn(&Path) -> bool + Send + Sync + 'static,
    ) -> Result<Self> {
        let (signal, mut sender) = UnixStream::pair()?;
        signal.set_nonblocking(true)?;
        sender.set_nonblocking(true)?;
        let keepalive = sender.try_clone()?;
        let dirty = Arc::new(Mutex::new(Dirty::All));
        let callback_dirty = dirty.clone();
        let root = path.to_owned();
        let included = Arc::new(included);
        let event_included = included.clone();
        let callback = move |result: notify::Result<Event>| {
            let mut dirty = callback_dirty.lock().expect("watch queue lock");
            let was_clean = matches!(*dirty, Dirty::Clean);
            match result {
                Ok(event) if !event.need_rescan() && !event.kind.is_access() => {
                    for path in event.paths {
                        if let Ok(relative) = path.strip_prefix(&root) {
                            if relative.as_os_str().is_empty() {
                                *dirty = Dirty::All;
                                break;
                            }
                            if event_included(relative) {
                                dirty.insert(relative);
                            }
                        }
                    }
                }
                Ok(event) if event.kind.is_access() && !event.need_rescan() => return,
                _ => *dirty = Dirty::All,
            }
            if was_clean && !matches!(*dirty, Dirty::Clean) {
                // take() drains the socket and resets the queue under this same lock.
                // One wake-up covers every path added before that drain.
                let _ = sender.write_all(&[1]);
            }
        };
        #[cfg(target_os = "linux")]
        let mut watched = BTreeMap::new();
        // FSEvents streams for the parent deliver sibling trees too, even for
        // nonrecursive watches. Prefer a vnode notification for root moves.
        #[cfg(target_os = "macos")]
        let hints = if crate::descriptor_limit() >= 1024 {
            macos::VnodeHints::new(_directory).ok()
        } else {
            None
        };
        #[cfg(target_os = "macos")]
        let watch_parent = hints.is_none();
        #[cfg(target_os = "linux")]
        let watch_parent = true;
        let watcher = (|| -> Result<_> {
            let config = notify::Config::default().with_follow_symlinks(false);
            let mut watcher = RecommendedWatcher::new(callback, config)?;
            #[cfg(target_os = "linux")]
            {
                watcher.watch(path, RecursiveMode::NonRecursive)?;
                watch_subdirectories(path, path, &*included, &mut watcher, &mut watched)?;
            }
            #[cfg(target_os = "macos")]
            watcher.watch(path, RecursiveMode::Recursive)?;
            if watch_parent && let Some(parent) = path.parent() {
                watcher.watch(parent, RecursiveMode::NonRecursive)?;
            }
            Ok(watcher)
        })()
        .map_err(|error| {
            eprintln!(
                "fileroach: native watcher degraded for {}; checking for changes every {} seconds: {error:#}",
                path.display(),
                FALLBACK_INTERVAL.as_secs()
            )
        })
        .ok();
        #[cfg(target_os = "linux")]
        if watcher.is_none() {
            watched.clear();
        }
        Ok(Self {
            signal,
            dirty,
            watcher,
            _sender: keepalive,
            root: path.to_owned(),
            #[cfg(target_os = "linux")]
            watched,
            #[cfg(target_os = "macos")]
            hints,
        })
    }

    pub fn update_directories(&mut self, _patch: &Patch) {
        #[cfg(target_os = "linux")]
        for (path, entry) in _patch {
            if entry == &Some(Entry::Directory) {
                self.watch_directory(path);
            } else if let Some(watcher) = self.watcher.as_mut() {
                let full = self.root.join(path);
                if self.watched.remove(&full).is_some() {
                    let _ = watcher.unwatch(&full);
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn watch_file(&mut self, path: &str, file: cap_std::fs::File) {
        if let Some(hints) = &mut self.hints {
            let _ = hints.watch_file(path, file.into_std());
        }
    }

    pub fn watch_directory(&mut self, _path: &str) {
        #[cfg(target_os = "macos")]
        if let Some(hints) = &mut self.hints {
            let _ = hints.watch(&self.root, Path::new(_path));
        }
        #[cfg(target_os = "linux")]
        {
            let Some(watcher) = self.watcher.as_mut() else {
                return;
            };
            let full = self.root.join(_path);
            let Ok(meta) = full.symlink_metadata() else {
                return;
            };
            if !meta.is_dir() {
                return;
            }
            let identity = (meta.dev(), meta.ino());
            if self.watched.get(&full) == Some(&identity) {
                return;
            }
            if self.watched.remove(&full).is_some() {
                let _ = watcher.unwatch(&full);
            }
            if self.watched.len() >= MAX_WATCHES {
                eprintln!(
                    "fileroach: directory watch limit reached for {}, switching to polling",
                    self.root.display()
                );
                self.watcher = None;
                self.watched.clear();
                return;
            }
            if let Err(error) = watcher.watch(&full, RecursiveMode::NonRecursive) {
                if full.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
                    eprintln!(
                        "fileroach: native watcher degraded for {}; checking for changes every {} seconds: {error}",
                        full.display(),
                        FALLBACK_INTERVAL.as_secs()
                    );
                    self.watcher = None;
                    self.watched.clear();
                }
                return;
            }
            self.watched.insert(full, identity);
        }
    }

    // Deferred uploads already wake the next round. Recheck their paths
    // even if the OS hasn't delivered the replacement event yet.
    pub fn recheck(&self, paths: &BTreeSet<String>) {
        let mut dirty = self.dirty.lock().expect("watch queue lock");
        for path in paths {
            dirty.insert(Path::new(path));
        }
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
        #[cfg(target_os = "macos")]
        if let Some(hints) = &mut self.hints {
            match hints.take() {
                // Use a hint for isolated saves. FSEvents supplies individual paths
                // during bursts, which avoids statting every neighboring file.
                Ok(Dirty::All) => *dirty = Dirty::All,
                Ok(hint) if matches!(*dirty, Dirty::Clean) => *dirty = hint,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => {
                    // Stopping FSEvents can join a callback waiting on this lock.
                    drop(dirty);
                    self.hints = None;
                    self.watcher = None;
                    return Ok(Dirty::All);
                }
            }
        }
        Ok(std::mem::take(&mut *dirty))
    }

    pub fn fds(&self) -> impl Iterator<Item = BorrowedFd<'_>> {
        #[cfg(target_os = "macos")]
        let hint = self.hints.as_ref().map(macos::VnodeHints::fd);
        #[cfg(target_os = "linux")]
        let hint = None;
        std::iter::once(self.signal.as_fd()).chain(hint)
    }

    pub fn interval(&self) -> Duration {
        if self.watcher.is_some() {
            VERIFY_INTERVAL
        } else {
            FALLBACK_INTERVAL
        }
    }
}

#[cfg(target_os = "linux")]
fn watch_subdirectories(
    root: &Path,
    current: &Path,
    included: &impl Fn(&Path) -> bool,
    watcher: &mut RecommendedWatcher,
    watched: &mut BTreeMap<PathBuf, (u64, u64)>,
) -> Result<()> {
    for child in std::fs::read_dir(current)? {
        let child = child?;
        let child_path = child.path();
        if child.file_type()?.is_dir() && included(child_path.strip_prefix(root)?) {
            anyhow::ensure!(watched.len() < MAX_WATCHES, "directory watch limit reached");
            let meta = child.metadata()?;
            watcher.watch(&child_path, RecursiveMode::NonRecursive)?;
            watched.insert(child_path.clone(), (meta.dev(), meta.ino()));
            watch_subdirectories(root, &child_path, included, watcher, watched)?;
        }
    }
    Ok(())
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
