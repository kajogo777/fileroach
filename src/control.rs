use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use fileroach::{ConflictInfo, MAX_CONFLICT_CONTENT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_REQUEST: u64 = (2 * MAX_CONFLICT_CONTENT + 64 * 1024) as u64;
const MAX_RESPONSE: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct NoSession;

impl fmt::Display for NoSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no active Fileroach session in this workspace. Start one with fileroach sync")
    }
}

impl std::error::Error for NoSession {}

fn active_session() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConflictKey {
    pub root: String,
    pub path: String,
}

impl ConflictKey {
    pub fn parse(selector: &str) -> Self {
        let (root, path) = selector.split_once(':').unwrap_or(("", selector));
        Self {
            root: root.to_owned(),
            path: path.to_owned(),
        }
    }

    pub fn selector(&self) -> String {
        if self.root.is_empty() && !self.path.contains(':') {
            self.path.clone()
        } else {
            format!("{}:{}", self.root, self.path)
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Local,
    Peer,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Choice {
    Keep { side: Side },
    Merge { hex: String },
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ConflictItem {
    #[serde(flatten)]
    pub key: ConflictKey,
    #[serde(flatten)]
    pub info: ConflictInfo,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Request {
    Status,
    Diff,
    Conflicts {
        only: Option<ConflictKey>,
        after: Option<ConflictKey>,
    },
    ShowConflict {
        key: ConflictKey,
        side: Side,
        revision: Option<String>,
    },
    Flush,
    Resolve {
        root: String,
        path: String,
        keep_local: bool,
    },
    // A distinct request ensures older daemons cannot silently ignore the revision.
    ResolveChecked {
        key: ConflictKey,
        revision: String,
        choice: Choice,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Reply {
    Status {
        #[serde(default = "active_session")]
        active: bool,
        connected: bool,
        conflicts: usize,
        pending: bool,
        detail: Option<String>,
    },
    Diff {
        conflicts: Vec<(String, String)>,
        truncated: bool,
    },
    Conflicts {
        items: Vec<ConflictItem>,
        next: Option<ConflictKey>,
    },
    ConflictPreview {
        key: ConflictKey,
        side: Side,
        revision: String,
        hex: String,
    },
    StaleConflict {
        message: String,
    },
    Flushed,
    Resolved,
    Error {
        message: String,
        conflicts: bool,
    },
}

pub struct Control {
    listener: UnixListener,
    socket: PathBuf,
    _lock: fs::File,
}

impl Control {
    pub fn bind(root: &Path) -> Result<Self> {
        let socket = socket_path(root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(socket.with_extension("lock"))?;
        ensure!(lock.metadata()?.is_file(), "invalid Fileroach session lock");
        lock.try_lock()
            .context("workspace already has an active Fileroach session")?;
        match fs::remove_file(&socket) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            socket,
            _lock: lock,
        })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    pub fn handle(&self, mut handler: impl FnMut(Request) -> Reply) {
        for _ in 0..16 {
            let Ok((mut peer, _)) = self.listener.accept() else {
                break;
            };
            let result = (|| -> Result<()> {
                // On macOS the stream can inherit the listener's nonblocking mode.
                // Use the configured deadlines for partial requests and replies.
                peer.set_nonblocking(false)?;
                peer.set_read_timeout(Some(Duration::from_millis(500)))?;
                peer.set_write_timeout(Some(Duration::from_millis(500)))?;
                let mut request = String::new();
                BufReader::new((&peer).take(MAX_REQUEST)).read_line(&mut request)?;
                ensure!(request.ends_with('\n'), "invalid local control request");
                let reply = handler(serde_json::from_str(&request)?);
                serde_json::to_writer(&mut peer, &reply)?;
                peer.write_all(b"\n")?;
                Ok(())
            })();
            if let Err(error) = result {
                eprintln!("fileroach: local control request failed: {error:#}");
            }
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

pub fn request(root: &Path, request: &Request) -> Result<Reply> {
    request_with_timeout(root, request, Some(TIMEOUT))
}

pub fn flush(root: &Path, timeout: Option<Duration>) -> Result<Reply> {
    request_with_timeout(root, &Request::Flush, timeout)
}

pub fn request_with_timeout(
    root: &Path,
    request: &Request,
    timeout: Option<Duration>,
) -> Result<Reply> {
    let socket = socket_path(root)?;
    let mut stream = UnixStream::connect(socket).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => anyhow::Error::new(NoSession),
        _ => anyhow::Error::new(error).context("connect to the local Fileroach session"),
    })?;
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    let mut reply = String::new();
    BufReader::new(stream.take(MAX_RESPONSE))
        .read_line(&mut reply)
        .map_err(|error| match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                anyhow::anyhow!("wait for Fileroach session response: timed out")
            }
            _ => anyhow::Error::new(error).context("wait for Fileroach session response"),
        })?;
    Ok(serde_json::from_str(&reply)?)
}

fn socket_path(root: &Path) -> Result<PathBuf> {
    let root = root.canonicalize().context("resolve control workspace")?;
    // Keep short Unix socket paths and share the lock with earlier builds.
    // SAFETY: geteuid takes no arguments and does not access Rust memory.
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/tmp/bento-{uid}"));
    match DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "invalid Fileroach control directory {}",
        dir.display()
    );
    let digest = Sha256::digest(root.as_os_str().as_encoded_bytes());
    Ok(dir.join(format!("{}.sock", hex::encode(&digest[..16]))))
}
