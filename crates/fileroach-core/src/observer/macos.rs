use super::Dirty;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    ptr,
};

const MOVED: u32 = libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE;
const MAX_RECENT_FILES: usize = 4;
const MAX_DIRECTORIES: usize = 256;
const MAX_ENTRIES_PER_DIRECTORY: usize = 256;
const MAX_EVENTS: usize = 1 + MAX_DIRECTORIES + MAX_RECENT_FILES;

pub(super) struct VnodeHints {
    queue: OwnedFd,
    root_id: RawFd,
    recent: VecDeque<(PathBuf, File)>,
    directories: BTreeMap<RawFd, (PathBuf, File)>,
}

impl VnodeHints {
    pub fn new(root: BorrowedFd<'_>) -> io::Result<Self> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // kqueue returns a new owned descriptor. Never pass it to an agent.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let hints = Self {
            queue,
            root_id: root.as_raw_fd(),
            recent: VecDeque::new(),
            directories: BTreeMap::new(),
        };
        // Only watch the root's identity here. FSEvents names edits inside it.
        hints.register(root, MOVED)?;
        Ok(hints)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.queue.as_fd()
    }

    pub fn watch(&mut self, root: &Path, path: &Path) -> io::Result<()> {
        let full = root.join(path);
        let meta = full.symlink_metadata()?;
        if !meta.is_dir() {
            return Ok(());
        }
        if let Some((&id, (_, file))) = self.directories.iter().find(|(_, (p, _))| p == path) {
            let watched = file.metadata()?;
            if (meta.dev(), meta.ino()) == (watched.dev(), watched.ino()) {
                return Ok(());
            }
            self.directories.remove(&id);
        }
        if self.directories.len() == MAX_DIRECTORIES {
            return Ok(());
        }
        // A hint lacks a name. Keep the scan cost bounded for ordinary leaf directories.
        for (index, entry) in fs::read_dir(&full)?.enumerate() {
            if index == MAX_ENTRIES_PER_DIRECTORY || entry?.file_type()?.is_dir() {
                return Ok(());
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(full)?;
        self.register(file.as_fd(), MOVED | libc::NOTE_WRITE)?;
        self.directories
            .insert(file.as_raw_fd(), (path.to_owned(), file));
        Ok(())
    }

    // Directory events cover renames. An in-place write needs a watch on the
    // file itself to wake us before FSEvents delivers the changed paths.
    pub fn watch_file(&mut self, path: &str, file: File) -> io::Result<()> {
        if !file.metadata()?.is_file() {
            return Ok(());
        }
        self.register(file.as_fd(), MOVED | libc::NOTE_WRITE)?;
        self.recent.retain(|(name, _)| name != Path::new(path));
        if self.recent.len() == MAX_RECENT_FILES {
            self.recent.pop_front();
        }
        self.recent.push_back((path.into(), file));
        Ok(())
    }

    fn register(&self, file: BorrowedFd<'_>, flags: u32) -> io::Result<()> {
        let change = libc::kevent {
            ident: file.as_raw_fd() as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: flags,
            data: 0,
            udata: ptr::null_mut(),
        };
        // The workspace owns the root descriptor. We retain each watched descriptor.
        if unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                &change,
                1,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn take(&mut self) -> io::Result<Dirty> {
        let mut events = [const { MaybeUninit::<libc::kevent>::uninit() }; MAX_EVENTS];
        let immediate = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // kevent initializes exactly the slots in the returned range.
        let count = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                ptr::null(),
                0,
                events.as_mut_ptr().cast(),
                events.len() as i32,
                &immediate,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut hint = Dirty::Clean;
        let mut directories = 0;
        for event in &events[..count as usize] {
            let event = unsafe { event.assume_init() };
            let id = event.ident as RawFd;
            // A moved root takes priority over leaf hints and FSEvents.
            if id == self.root_id {
                return Ok(Dirty::All);
            }
            if let Some(index) = self
                .recent
                .iter()
                .position(|(_, file)| file.as_raw_fd() == id)
            {
                if event.fflags & MOVED != 0 {
                    self.recent.remove(index);
                } else if count == 1 {
                    hint.insert(&self.recent[index].0);
                }
                continue;
            }
            // A rename can wake the parent and retire a watched file together.
            directories += 1;
            if directories == 1
                && let Some((path, _)) = self.directories.get(&id)
            {
                hint.insert(path);
            }
            if event.fflags & MOVED != 0 {
                self.directories.remove(&id);
            }
        }
        Ok(if directories > 1 { Dirty::Clean } else { hint })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_files_wake_on_write_and_retire_on_replacement() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let mut hints = VnodeHints::new(directory.as_fd())?;
        let leaf = root.path().join("leaf");
        fs::create_dir(&leaf)?;
        for n in 0..=MAX_RECENT_FILES {
            let name = format!("leaf/{n}");
            let path = root.path().join(&name);
            fs::write(&path, "before")?;
            hints.watch_file(&name, File::open(path)?)?;
        }
        assert_eq!(hints.recent.len(), MAX_RECENT_FILES);
        fs::write(leaf.join("0"), "evicted")?;
        assert!(matches!(hints.take()?, Dirty::Clean));

        let path = leaf.join("1");
        hints.watch_file("leaf/1", File::open(&path)?)?;
        assert_eq!(hints.recent.len(), MAX_RECENT_FILES);
        fs::write(&path, "edited")?;
        assert!(crate::observer::wait(&[hints.fd()], std::time::Duration::from_secs(2))?[0]);
        assert!(matches!(hints.take()?, Dirty::Paths(p) if p.contains(Path::new("leaf/1"))));
        hints.watch(root.path(), Path::new("leaf"))?;
        let temp = root.path().join("temp");
        fs::write(&temp, "replacement")?;
        fs::rename(temp, path)?;
        assert!(matches!(hints.take()?, Dirty::Paths(p) if p.contains(Path::new("leaf"))));
        assert_eq!(hints.recent.len(), MAX_RECENT_FILES - 1);
        Ok(())
    }

    #[test]
    fn root_move_wakes_the_observer_even_with_a_pending_leaf_hint() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("project");
        let leaf = root.join("leaf");
        fs::create_dir_all(&leaf)?;
        let directory = File::open(&root)?;
        let mut hints = VnodeHints::new(directory.as_fd())?;
        hints.watch(&root, Path::new("leaf"))?;
        fs::create_dir(parent.path().join("sibling"))?;
        assert!(matches!(hints.take()?, Dirty::Clean));
        fs::write(leaf.join("one"), "save")?;
        assert!(crate::observer::wait(&[hints.fd()], std::time::Duration::from_secs(2))?[0]);
        assert!(matches!(hints.take()?, Dirty::Paths(p) if p.contains(Path::new("leaf"))));
        fs::write(leaf.join("two"), "save")?;
        fs::rename(&root, parent.path().join("moved"))?;
        fs::create_dir(&root)?;
        assert!(matches!(hints.take()?, Dirty::All));
        Ok(())
    }
}
