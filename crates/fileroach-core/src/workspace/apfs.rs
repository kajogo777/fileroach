use cap_std::fs::{Dir, File, MetadataExt};
use std::{
    collections::BTreeMap,
    io,
    mem::MaybeUninit,
    os::fd::AsRawFd,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

pub(super) fn is_apfs(handle: &impl AsRawFd) -> bool {
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    // fstatfs initializes the supplied structure on success.
    if unsafe { libc::fstatfs(handle.as_raw_fd(), info.as_mut_ptr()) } != 0 {
        return false;
    }
    let info = unsafe { info.assume_init() };
    info.f_fstypename[..5] == [b'a' as _, b'p' as _, b'f' as _, b's' as _, 0]
}

fn retry(mut operation: impl FnMut() -> libc::c_int) -> io::Result<()> {
    loop {
        if operation() == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) fn sync_to_device(file: &File) -> io::Result<()> {
    // The caller holds the descriptor until fsync returns.
    retry(|| unsafe { libc::fsync(file.as_raw_fd()) })
}

fn sync_command(file: &File, command: libc::c_int) -> io::Result<()> {
    // Both sync commands ignore their third argument.
    retry(|| unsafe { libc::fcntl(file.as_raw_fd(), command, 0) })
}

/// Order the contents before the rename. A successful barrier still needs
/// a full device flush after the rename, before reporting success.
pub(super) fn order_before_rename(file: &File) -> io::Result<()> {
    sync_command(file, libc::F_BARRIERFSYNC).or_else(|error| match error.raw_os_error() {
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ENOTTY) => file.sync_all(),
        _ => Err(error),
    })
}

/// Only overlapping calls on one APFS volume share a device flush. The first
/// caller proceeds immediately. The registry lock is released before I/O.
struct FlushQueue {
    queued: AtomicU64,
    completed: Mutex<Result<u64, i32>>,
}

impl FlushQueue {
    fn volume(device: u64) -> Arc<Self> {
        static QUEUES: Mutex<BTreeMap<u64, Weak<FlushQueue>>> = Mutex::new(BTreeMap::new());
        let mut queues = QUEUES.lock().unwrap();
        if let Some(queue) = queues.get(&device).and_then(Weak::upgrade) {
            return queue;
        }
        queues.retain(|_, q| q.strong_count() != 0);
        let queue = Arc::new(Self {
            queued: AtomicU64::new(0),
            completed: Mutex::new(Ok(0)),
        });
        queues.insert(device, Arc::downgrade(&queue));
        queue
    }

    fn run(
        &self,
        submit: impl FnOnce() -> io::Result<()>,
        flush: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let (mut completed, ticket) = match self.completed.try_lock() {
            Ok(guard) => (guard, None),
            Err(_) => {
                // fsync our own descriptor before joining a later full flush.
                submit()?;
                let ticket = self.queued.fetch_add(1, Ordering::Release) + 1;
                (self.completed.lock().unwrap(), Some(ticket))
            }
        };
        let through = (*completed).map_err(io::Error::from_raw_os_error)?;
        if ticket.is_some_and(|t| t <= through) {
            return Ok(());
        }
        // A caller arriving during F_FULLFSYNC needs a later flush. Snapshot
        // before issuing it and fail the whole group on any device error.
        let limit = self.queued.load(Ordering::Acquire);
        let result = flush();
        *completed = match &result {
            Ok(()) => Ok(limit),
            Err(error) => Err(error.raw_os_error().unwrap_or(libc::EIO)),
        };
        result
    }
}

pub(super) fn flush_directory(dir: &Dir) -> io::Result<()> {
    flush(&dir.open(".")?, dir.dir_metadata()?.dev())
}

fn flush(file: &File, device: u64) -> io::Result<()> {
    FlushQueue::volume(device).run(
        || sync_to_device(file),
        || sync_command(file, libc::F_FULLFSYNC),
    )
}

/// Persist one phase of namespace changes on a single APFS volume. No
/// receipt or cleanup may start until the final device flush succeeds.
pub(super) fn sync_directories(dirs: &[&Dir]) -> io::Result<bool> {
    let Some((&last, others)) = dirs.split_last() else {
        return Ok(false);
    };
    if !is_apfs(last) {
        return Ok(false);
    }
    let device = last.dir_metadata()?.dev();
    for dir in others {
        if dir.dir_metadata()?.dev() != device {
            return Ok(false);
        }
    }
    for dir in others {
        sync_to_device(&dir.open(".")?)?;
    }
    flush_directory(last)?;
    Ok(true)
}

// Keep redb's locking and positional I/O. The duplicate descriptor lets
// sync_data join a flush without reopening the database by path.
#[derive(Debug)]
struct DatabaseFile {
    backend: redb::backends::FileBackend,
    file: File,
    device: u64,
}

pub(crate) fn open_database(
    builder: &redb::Builder,
    file: std::fs::File,
) -> Result<redb::Database, redb::DatabaseError> {
    if is_apfs(&file)
        && let Ok(copy) = file.try_clone()
    {
        return builder.create_with_backend(DatabaseFile {
            backend: redb::backends::FileBackend::new(file)?,
            device: std::os::unix::fs::MetadataExt::dev(&copy.metadata()?),
            file: File::from_std(copy),
        });
    }
    builder.create_file(file)
}

impl redb::StorageBackend for DatabaseFile {
    fn len(&self) -> io::Result<u64> {
        self.backend.len()
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> io::Result<()> {
        self.backend.read(offset, out)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.backend.set_len(len)
    }

    fn write(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.backend.write(offset, data)
    }

    fn sync_data(&self) -> io::Result<()> {
        flush(&self.file, self.device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn arrivals_during_a_flush_share_the_next_one() {
        let queue = FlushQueue::volume(1);
        let calls = AtomicU64::new(0);
        thread::scope(|scope| {
            queue
                .run(
                    || unreachable!(),
                    || {
                        for _ in 0..4 {
                            scope.spawn(|| {
                                queue
                                    .run(
                                        || Ok(()),
                                        || {
                                            assert_eq!(queue.queued.load(Ordering::Acquire), 4);
                                            calls.fetch_add(1, Ordering::Relaxed);
                                            Ok(())
                                        },
                                    )
                                    .unwrap();
                            });
                        }
                        let start = Instant::now();
                        while queue.queued.load(Ordering::Acquire) < 4 {
                            assert!(start.elapsed() < Duration::from_secs(5));
                            thread::yield_now();
                        }
                        Ok(())
                    },
                )
                .unwrap();
        });
        assert_eq!(calls.into_inner(), 1);
    }

    #[test]
    fn errors_do_not_acknowledge_writes_or_leak_to_other_volumes() {
        let queue = FlushQueue::volume(2);
        let fail = || Err(io::Error::from_raw_os_error(libc::EIO));
        let guard = queue.completed.lock().unwrap();
        assert!(queue.run(fail, || unreachable!()).is_err());
        assert_eq!(queue.queued.load(Ordering::Relaxed), 0);
        drop(guard);
        assert!(queue.run(|| unreachable!(), fail).is_err());
        assert!(
            FlushQueue::volume(2)
                .run(|| unreachable!(), || Ok(()))
                .is_err()
        );
        let succeed = |volume| {
            FlushQueue::volume(volume)
                .run(|| unreachable!(), || Ok(()))
                .unwrap()
        };
        succeed(3);
        drop(queue);
        succeed(2);
    }
}
