use cap_std::fs::{Dir, File};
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

pub(super) fn sync_to_device(file: &File) -> io::Result<()> {
    loop {
        // The stage still owns this descriptor. fsync passes its writes to the
        // device, and the recovery descriptor's later F_FULLFSYNC flushes it.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}
