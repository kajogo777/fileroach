use std::{
    collections::BTreeMap,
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

const MAX_DIRECTORIES: usize = 256;
const MAX_ENTRIES_PER_DIRECTORY: usize = 256;

pub(super) struct DirectoryHints {
    queue: OwnedFd,
    directories: BTreeMap<RawFd, (PathBuf, File)>,
}

impl DirectoryHints {
    pub fn new() -> io::Result<Self> {
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // kqueue returns a new owned descriptor. Never pass it to an agent.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::fcntl(queue.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            queue,
            directories: BTreeMap::new(),
        })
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
        let id = file.as_raw_fd();
        let change = libc::kevent {
            ident: id as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
            data: 0,
            udata: ptr::null_mut(),
        };
        // Both descriptors remain open for the registration and are owned by this observer.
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
        self.directories.insert(id, (path.to_owned(), file));
        Ok(())
    }

    pub fn take(&mut self) -> io::Result<Vec<PathBuf>> {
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
        let mut paths = Vec::with_capacity(count as usize);
        for event in &events[..count as usize] {
            let event = unsafe { event.assume_init() };
            let id = event.ident as RawFd;
            if let Some((path, _)) = self.directories.get(&id) {
                paths.push(path.clone());
            }
            if event.fflags & (libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE) != 0 {
                self.directories.remove(&id);
            }
        }
        Ok(paths)
    }
}
