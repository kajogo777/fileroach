//! Time the native notification for an atomic save on macOS.
use notify::{Config, Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    fs::{self, File},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::mpsc,
    time::{Duration, Instant},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path().canonicalize()?;
    let root = base.join("watched");
    fs::create_dir(&root)?;
    let targets: Vec<_> = (0..1000).map(|i| root.join(format!("edit-{i}"))).collect();
    for target in &targets {
        fs::write(target, [b'a'; 4096])?;
    }
    let mut samples = Vec::new();
    if std::env::args().nth(1).as_deref() == Some("kqueue") {
        let directory = File::open(&root)?;
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        let register = libc::kevent {
            ident: directory.as_raw_fd() as usize,
            filter: libc::EVFILT_VNODE,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_WRITE,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let result = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &register,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        assert_eq!(result, 0);
        let timeout = libc::timespec {
            tv_sec: 4,
            tv_nsec: 0,
        };
        for target in &targets {
            let source = base.join("staged");
            fs::write(&source, [b'x'; 4096])?;
            std::thread::sleep(Duration::from_millis(10));
            let started = Instant::now();
            fs::rename(&source, target)?;
            let mut event = std::mem::MaybeUninit::uninit();
            let result = unsafe {
                libc::kevent(
                    queue.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    event.as_mut_ptr(),
                    1,
                    &timeout,
                )
            };
            assert_eq!(result, 1);
            samples.push(started.elapsed().as_secs_f64() * 1000.0);
        }
    } else {
        let (signal, events) = mpsc::channel();
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<Event>| {
                if let Ok(event) = event
                    && !event.kind.is_access()
                {
                    let _ = signal.send((event.paths, Instant::now()));
                }
            },
            Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(&root, RecursiveMode::Recursive)?;
        watcher.watch(&base, RecursiveMode::NonRecursive)?;
        for target in &targets {
            let source = base.join("staged");
            fs::write(&source, [b'x'; 4096])?;
            std::thread::sleep(Duration::from_millis(10));
            let started = Instant::now();
            fs::rename(&source, target)?;
            loop {
                let (paths, observed) = events.recv_timeout(Duration::from_secs(4))?;
                if observed >= started && paths.contains(target) {
                    samples.push(observed.duration_since(started).as_secs_f64() * 1000.0);
                    break;
                }
            }
        }
    }
    println!("{}", serde_json::to_string(&samples)?);
    Ok(())
}
