use super::Dirty;
use std::{
    collections::{BTreeMap, BTreeSet},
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
const MAX_DIRECTORIES: usize = 256;
const MAX_ENTRIES_PER_DIRECTORY: usize = 256;

pub(super) struct DirectoryHints {
    queue: OwnedFd,
    root_id: RawFd,
    directories: BTreeMap<RawFd, (PathBuf, File)>,
}

impl DirectoryHints {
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

    fn register(&self, file: BorrowedFd<'_>, flags: u32) -> io::Result<()> {
        let change = libc::kevent {
            ident: file.as_raw_fd() as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: flags,
            data: 0,
            udata: ptr::null_mut(),
        };
        // The workspace owns the root descriptor. We retain each leaf descriptor.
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
        let mut events = [const { MaybeUninit::<libc::kevent>::uninit() }; MAX_DIRECTORIES];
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
        for event in &events[..count as usize] {
            let event = unsafe { event.assume_init() };
            let id = event.ident as RawFd;
            // A moved root takes priority over leaf hints and FSEvents.
            if id == self.root_id {
                return Ok(Dirty::All);
            }
            if count == 1
                && let Some((path, _)) = self.directories.get(&id)
            {
                hint = Dirty::Paths(BTreeSet::from([path.clone()]));
            }
            if event.fflags & MOVED != 0 {
                self.directories.remove(&id);
            }
        }
        Ok(hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_move_wakes_the_observer_even_with_a_pending_leaf_hint() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("project");
        let leaf = root.join("leaf");
        fs::create_dir_all(&leaf)?;
        let directory = File::open(&root)?;
        let mut hints = DirectoryHints::new(directory.as_fd())?;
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
