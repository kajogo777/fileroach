use cap_std::fs::{Dir, File, MetadataExt};
use std::{io, mem::MaybeUninit, os::fd::AsRawFd};

pub(super) fn is_apfs(dir: &Dir) -> bool {
    let mut info = MaybeUninit::<libc::statfs>::uninit();
    // fstatfs initializes the supplied structure on success.
    if unsafe { libc::fstatfs(dir.as_raw_fd(), info.as_mut_ptr()) } != 0 {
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

pub(super) fn flush_directory(dir: &Dir) -> io::Result<()> {
    // Require a real full sync here. A plain fsync fallback cannot complete
    // the ordering barrier or flush the other directories in the group.
    sync_command(&dir.open(".")?, libc::F_FULLFSYNC)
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
