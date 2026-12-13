use anyhow::{Context, Result, ensure};
use fileroach::{Action, ConflictInfo, MAX_CONFLICT_CONTENT};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_REQUEST: u64 = (2 * MAX_CONFLICT_CONTENT + 64 * 1024) as u64;
const MAX_RESPONSE: u64 = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub struct NoSession;

impl fmt::Display for NoSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no active Fileroach session for this config. Start one with fileroach sync")
    }
}

impl std::error::Error for NoSession {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConflictKey {
    pub root: String,
    pub path: String,
}

impl ConflictKey {
    pub fn parse(selector: &str) -> Result<Self> {
        let (root, path) = selector
            .split_once(':')
            .context("use a conflict selector like project:src/main.rs")?;
        ensure!(
            !root.is_empty() && !path.is_empty(),
            "provide both the root and the file path"
        );
        Ok(Self {
            root: root.into(),
            path: path.into(),
        })
    }

    pub fn selector(&self) -> String {
        format!("{}:{}", self.root, self.path)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Local,
    Remote,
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
    History {
        root: String,
        query: fileroach::HistoryQuery,
    },
    Policy(crate::policy_cli::Query),
    Watch(crate::watch_cli::Query),
    Ack {
        token: String,
    },
    Status {
        root: Option<String>,
    },
    Diff {
        root: Option<String>,
    },
    Conflicts {
        only: Option<ConflictKey>,
        after: Option<ConflictKey>,
    },
    ShowConflict {
        key: ConflictKey,
        side: Side,
        revision: Option<String>,
    },
    Flush {
        root: Option<String>,
    },
    ResolveChecked {
        key: ConflictKey,
        revision: String,
        choice: Choice,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RootStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<serde_json::Value>,
    pub local: PathBuf,
    pub remote_endpoint: String,
    pub state: RootState,
    pub conflicts: usize,
    pub pending: bool,
    pub detail: Option<String>,
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub entries_processed: usize,
    #[serde(default)]
    pub staged_bytes: u64,
    #[serde(default)]
    pub active_stage_remaining_bytes: Option<u64>,
    #[serde(default)]
    pub journal: Option<fileroach::RecoveryWork>,
    #[serde(default)]
    pub pending_at_disconnect: bool,
    #[serde(default)]
    pub durability: Durability,
    #[serde(default)]
    pub pending_bytes: Option<u64>,
    #[serde(default)]
    pub last_progress_unix_ms: Option<u64>,
    #[serde(default)]
    pub blocker: Option<fileroach::Blocker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<fileroach::SkippedEntries>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_change: Option<RootChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint_unix_ms: Option<u64>,
}

impl RootStatus {
    pub(crate) fn update_durability(&mut self) {
        if let Some(time) = self
            .journal
            .as_ref()
            .and_then(|work| work.last_checkpoint_unix_ms)
        {
            self.last_checkpoint_unix_ms = Some(
                self.last_checkpoint_unix_ms
                    .map_or(time, |observed| observed.max(time)),
            );
        }
        self.durability = if self.pending
            || self.pending_at_disconnect
            || self.conflicts > 0
            || self
                .journal
                .as_ref()
                .is_some_and(fileroach::RecoveryWork::unconfirmed)
        {
            Durability::Unconfirmed
        } else if self.state == RootState::Connected && self.phase == "synced" {
            Durability::Confirmed
        } else {
            Durability::Unknown
        };
        self.pending_bytes = (self.durability == Durability::Confirmed).then_some(0);
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    Confirmed,
    Unconfirmed,
    #[default]
    Unknown,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct RootChange {
    pub path: String,
    pub action: Action,
    pub delete: bool,
    pub unix_ms: u64,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootState {
    Inactive,
    Connecting,
    Connected,
    Reconnecting,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", tag = "type")]
pub enum Reply {
    History {
        report: serde_json::Value,
    },
    Policy(crate::policy_cli::Report),
    WatchReady {
        cursor: String,
    },
    WatchBatch {
        batch: fileroach::WatchBatch,
    },
    Acknowledged,
    Status {
        active: bool,
        connected: bool,
        conflicts: usize,
        pending: bool,
        roots: BTreeMap<String, RootStatus>,
    },
    Diff {
        conflicts: Vec<(String, String)>,
        truncated: bool,
        unavailable: Vec<String>,
    },
    Conflicts {
        items: Vec<ConflictItem>,
        next: Option<ConflictKey>,
        unavailable: Vec<String>,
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
    Flushed {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        skipped: BTreeMap<String, fileroach::SkippedEntries>,
    },
    FlushInterrupted {
        message: String,
        admitted: bool,
    },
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
    active: Arc<AtomicUsize>,
    watches: Arc<AtomicUsize>,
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
            active: Arc::default(),
            watches: Arc::default(),
        })
    }

    pub fn handle(
        &self,
        handler: &(impl Fn(Request, &UnixStream) -> Reply + Clone + Send + 'static),
    ) {
        for _ in 0..16 {
            let Ok((mut peer, _)) = self.listener.accept() else {
                break;
            };
            let active = self.active.clone();
            if active.fetch_add(1, Ordering::Relaxed) >= 32 {
                active.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let handler = handler.clone();
            let watches = self.watches.clone();
            thread::spawn(move || {
                let result = (|| -> Result<()> {
                    // On macOS the stream can inherit the listener's nonblocking mode.
                    // Use the configured deadlines for partial requests and replies.
                    peer.set_nonblocking(false)?;
                    peer.set_read_timeout(Some(Duration::from_millis(500)))?;
                    peer.set_write_timeout(Some(Duration::from_millis(500)))?;
                    let mut request = String::new();
                    BufReader::new((&peer).take(MAX_REQUEST)).read_line(&mut request)?;
                    ensure!(request.ends_with('\n'), "invalid local control request");
                    let request = serde_json::from_str(&request)?;
                    let reply = if matches!(request, Request::Watch(_)) {
                        // Reserve capacity for acknowledgements, status and flush.
                        let count = watches.fetch_add(1, Ordering::Relaxed);
                        let reply = if count < 16 {
                            handler(request, &peer)
                        } else {
                            Reply::Error {
                                message: "too many active watches for this config".into(),
                                conflicts: false,
                            }
                        };
                        watches.fetch_sub(1, Ordering::Relaxed);
                        reply
                    } else {
                        handler(request, &peer)
                    };
                    serde_json::to_writer(&mut peer, &reply)?;
                    peer.write_all(b"\n")?;
                    Ok(())
                })();
                active.fetch_sub(1, Ordering::Relaxed);
                if let Err(error) = result {
                    // A caller can time out while a durable operation is still running.
                    if error
                        .downcast_ref::<io::Error>()
                        .is_none_or(|error| error.kind() != io::ErrorKind::BrokenPipe)
                    {
                        eprintln!("fileroach: local control request failed: {error:#}");
                    }
                }
            });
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

pub fn request_flush(
    root: &Path,
    selected: Option<String>,
    timeout: Option<Duration>,
) -> Result<Reply> {
    let started = Instant::now();
    let request = Request::Flush { root: selected };
    let mut retrying = false;
    loop {
        let remaining = timeout.map(|duration| duration.saturating_sub(started.elapsed()));
        ensure!(
            remaining.is_none_or(|duration| !duration.is_zero()),
            "timed out waiting for a durable checkpoint"
        );
        let reply = request_with_timeout(root, &request, remaining)?;
        let Reply::FlushInterrupted { message, admitted } = reply else {
            return Ok(reply);
        };
        if !admitted && !retrying && timeout.is_none() {
            return Ok(Reply::Error {
                message,
                conflicts: false,
            });
        }
        retrying = true;
        let pause = Duration::from_millis(100);
        thread::sleep(timeout.map_or(pause, |duration| {
            duration.saturating_sub(started.elapsed()).min(pause)
        }));
    }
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
    let mut frame = serde_json::to_vec(request)?;
    frame.push(b'\n');
    stream.write_all(&frame)?;
    let mut reply = Vec::new();
    BufReader::new(stream.take(MAX_RESPONSE))
        .read_until(b'\n', &mut reply)
        .map_err(|error| match error.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                anyhow::anyhow!("wait for Fileroach session response: timed out")
            }
            _ => anyhow::Error::new(error).context("wait for Fileroach session response"),
        })?;
    if !reply.ends_with(b"\n") {
        ensure!(
            reply.len() < MAX_RESPONSE as usize,
            "local control response exceeds size limit"
        );
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
    }
    Ok(serde_json::from_slice(&reply)?)
}

fn socket_path(root: &Path) -> Result<PathBuf> {
    let root = root.canonicalize().context("resolve control workspace")?;
    // SAFETY: geteuid takes no arguments and does not access Rust memory.
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/tmp/fileroach-{uid}"));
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
