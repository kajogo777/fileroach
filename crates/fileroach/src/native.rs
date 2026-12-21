#[cfg(feature = "service")]
use crate::{
    conflict_page::Conflicts,
    control::Control,
    secure::{HANDSHAKE_TIMEOUT, admission_time_left},
};
use crate::{
    control::{Choice, ConflictKey, Reply, Request, RootChange, RootState, RootStatus, Side},
    events::Events,
    identity::{Identity, PublicKey, decode_public_key},
    network,
    secure::{Channel, Socket},
    session, transport,
};
use anyhow::{Context, Result, bail, ensure};
use fileroach_core::IgnoreRule;
use fileroach_core::{
    Action, Change, Direction, PairedControl, PairedScope, PairedWorkspace, Peer, RecoveryState,
    ReplicaState, StaleConflict, SyncSession, serve_paired, validate_ignores,
};
use sdk::{Event, SyncPhase, SyncStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{BufRead, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "service")]
use std::{
    fs, io, net::TcpListener, os::unix::fs::OpenOptionsExt, sync::atomic::AtomicUsize, thread,
    time::Instant,
};

#[cfg(feature = "service")]
mod inbox;
pub(crate) mod sdk;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
enum Inbox {
    Store(String),
    Disabled(bool),
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Store {
    url: String,
    region: Option<String>,
}

impl Store {
    fn validate(&self) -> Result<()> {
        let (kind, id) = self
            .url
            .split_once("://")
            .context("expected s3://BUCKET or vercel-blob://STORE_ID")?;
        let label = |s: &str| {
            !s.is_empty()
                && s.len() <= 63
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !s.starts_with('-')
                && !s.ends_with('-')
        };
        match kind {
            "s3" => ensure!(
                label(id) && id.len() >= 3 && self.region.as_deref().is_none_or(label),
                "invalid S3 bucket or region (use a DNS label)"
            ),
            "vercel-blob" => ensure!(
                label(&id.trim_start_matches("store_").to_ascii_lowercase())
                    && self.region.is_none(),
                "invalid Vercel Blob store ID or unexpected region"
            ),
            _ => bail!("unsupported inbox provider"),
        }
        Ok(())
    }
}
#[cfg(feature = "service")]
pub mod service;

#[cfg(feature = "service")]
const RETRY: Duration = Duration::from_secs(1);
#[cfg(feature = "service")]
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(feature = "service")]
const MAX_HANDSHAKES: usize = 16;
// Each active root owns a workspace and may run a dial worker.
const MAX_ROOTS: usize = 128;
#[cfg(feature = "service")]
const MAX_CONFIG_SIZE: u64 = 1024 * 1024;
#[cfg(feature = "service")]
const CONFIG_CHECK_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    source: String,
    listen: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inbox: Option<Inbox>,
    #[serde(default)]
    ignore: Vec<IgnoreRule>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    stores: BTreeMap<String, Store>,
    peers: BTreeMap<String, Target>,
    roots: BTreeMap<String, Root>,
}

#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    endpoint: Option<String>,
    public_key: String,
}

impl Target {
    fn key(&self) -> PublicKey {
        decode_public_key(&self.public_key).expect("validated peer public key")
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Root {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inbox: Option<Inbox>,
    local: PathBuf,
    peer: toml::Spanned<String>,
    remote: Option<String>,
    #[serde(default)]
    direction: Direction,
    #[serde(default)]
    ignore: Vec<IgnoreRule>,
}

impl Root {
    fn history_enabled(&self) -> bool {
        self.history.unwrap_or(false)
    }

    fn peer(&self) -> &str {
        self.peer.get_ref()
    }

    fn remote<'a>(&'a self, name: &'a str) -> &'a str {
        self.remote.as_deref().unwrap_or(name)
    }
}

#[cfg(feature = "cli")]
impl Config {
    /// Resolve paths for state inspection, including roots that have been removed.
    pub fn state_roots(path: &Path, explicit: bool) -> Result<BTreeMap<String, PathBuf>> {
        let source = read_config(path).with_context(|| format!("read {}", path.display()))?;
        let config: Self =
            toml::from_str(&source).with_context(|| format!("parse {}", path.display()))?;
        let parent = path.parent().context("config needs a parent directory")?;
        config
            .roots
            .into_iter()
            .map(|(name, root)| {
                let local = parent.join(root.local);
                let local = match local.canonicalize() {
                    Ok(local) => {
                        ensure!(
                            explicit || local.starts_with(parent),
                            "select the config explicitly to authorize root {name:?}"
                        );
                        local
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => local,
                    Err(error) => return Err(error).with_context(|| format!("open root {name:?}")),
                };
                Ok((name, local))
            })
            .collect()
    }
}

#[cfg(feature = "service")]
impl Config {
    fn history_root(
        &mut self,
        selected: Option<&str>,
        query: &fileroach_core::HistoryQuery,
    ) -> Result<String> {
        if let fileroach_core::HistoryQuery::Restore { to: Some(path), .. } = query {
            let parent = path
                .parent()
                .context("missing export parent")?
                .canonicalize()?;
            ensure!(
                !self.roots.values().any(|r| parent.starts_with(&r.local)),
                "choose a destination outside configured roots"
            );
        }
        self.select(selected)?;
        ensure!(self.roots.len() == 1, "select one root with --root");
        Ok(self.roots.keys().next().unwrap().clone())
    }

    fn history_offline(&self, name: &str, query: fileroach_core::HistoryQuery) -> Result<Reply> {
        let root = &self.roots[name];
        ensure!(
            root.history_enabled(),
            "set history = true for this root to enable history"
        );
        let mut owner = fileroach_core::History::open(&root.local, &root.ignore)?;
        Ok(Reply::History {
            report: owner.request(query)?,
        })
    }

    pub fn load(path: &Path, explicit: bool) -> Result<Self> {
        let contents = read_config(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(path, &contents, explicit)
    }

    pub fn parse(path: &Path, contents: &str, explicit: bool) -> Result<Self> {
        check_config_size(contents)?;
        let mut config: Self =
            toml::from_str(contents).with_context(|| format!("parse {}", path.display()))?;
        config.source = contents.to_owned();
        config.validate(
            path.parent().context("config needs a parent directory")?,
            Some(path),
            explicit,
        )?;
        Ok(config)
    }
}

impl Config {
    // Compare effective policy after inheritance, path resolution and validation.
    fn same_root(&self, next: &Self, name: &str) -> bool {
        let (Some(a), Some(b)) = (self.roots.get(name), next.roots.get(name)) else {
            return false;
        };
        a.local == b.local
            && a.remote(name) == b.remote(name)
            && a.peer() == b.peer()
            && a.history_enabled() == b.history_enabled()
            && a.inbox == b.inbox
            && self.store(a) == next.store(b)
            && a.direction == b.direction
            && a.ignore == b.ignore
            && self.peers[a.peer()] == next.peers[b.peer()]
    }

    fn store(&self, root: &Root) -> Option<&Store> {
        match &root.inbox {
            Some(Inbox::Store(name)) => self.stores.get(name),
            _ => None,
        }
    }

    fn validate(&mut self, parent: &Path, source: Option<&Path>, explicit: bool) -> Result<()> {
        ensure!(
            (1..=MAX_ROOTS).contains(&self.roots.len()),
            "configure between 1 and {MAX_ROOTS} roots"
        );
        for (name, store) in &self.stores {
            ensure!(valid_name(name), "invalid store name");
            store
                .validate()
                .with_context(|| format!("validate stores.{name}"))?;
        }
        for inbox in self
            .inbox
            .iter()
            .chain(self.roots.values().filter_map(|r| r.inbox.as_ref()))
        {
            match inbox {
                Inbox::Store(name) => ensure!(
                    self.stores.contains_key(name),
                    "unknown inbox store {name:?}"
                ),
                Inbox::Disabled(false) => (),
                Inbox::Disabled(true) => bail!("inbox must name a store or be false"),
            }
        }
        validate_ignores(&self.ignore).context("validate config-wide ignore rules")?;
        let mut keys = std::collections::BTreeSet::new();
        for (name, peer) in &self.peers {
            ensure!(valid_name(name), "invalid peer name {name:?}");
            let key = decode_public_key(&peer.public_key)
                .with_context(|| format!("validate peers.{name}.public_key"))?;
            ensure!(
                keys.insert(key),
                "peer {name:?} repeats a configured public key"
            );
            if let Some(address) = &peer.endpoint {
                let validation = if let Some(ssh) = address.strip_prefix("ssh://") {
                    transport::ssh_forward_target(ssh).map(|_| ())
                } else if address.starts_with("https://") {
                    network::validate_peer_websocket(address)
                } else {
                    address_of(address).map(|_| ())
                };
                validation.with_context(|| format!("validate peers.{name}.endpoint"))?;
            }
        }
        let mut used: Vec<(&str, PathBuf)> = Vec::new();
        let mut mappings = std::collections::BTreeSet::new();
        for (name, root) in &mut self.roots {
            ensure!(
                valid_name(name) && valid_name(root.remote(name)),
                "invalid root name"
            );
            let peer_name = root.peer();
            self.peers.get(peer_name).ok_or_else(|| {
                let offset = root.peer.span().start;
                let before = &self.source[..offset];
                let line = before.bytes().filter(|&byte| byte == b'\n').count() + 1;
                let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
                let suggestion = self.peers.keys()
                    .map(|name| (strsim::levenshtein(peer_name, name), name))
                    .min()
                    .filter(|(distance, _)| *distance <= 2)
                    .map_or_else(String::new, |(_, name)| format!(". Did you mean {name:?}?"));
                anyhow::anyhow!(
                    "{}:{line}:{column}: roots.{name}.peer refers to unknown peer {peer_name:?}{suggestion}",
                    source.unwrap_or(Path::new("config")).display(),
                )
            })?;
            ensure!(
                mappings.insert((peer_name.to_owned(), root.remote(name).to_owned())),
                "root {name:?} repeats the mapping to peer {peer_name:?}, root {:?}",
                root.remote(name)
            );
            let local = parent.join(&root.local);
            root.local = local
                .canonicalize()
                .with_context(|| format!("open roots.{name}.local at {}", local.display()))?;
            ensure!(
                root.local.is_dir(),
                "local root {name:?} is not a directory"
            );
            ensure!(
                explicit || root.local.starts_with(parent),
                "select the config explicitly to authorize root {name:?}"
            );
            if let Some((other, _)) = used
                .iter()
                .find(|(_, path)| path.starts_with(&root.local) || root.local.starts_with(path))
            {
                bail!("local roots {other:?} and {name:?} overlap");
            }
            used.push((name, root.local.clone()));
            root.history = root.history.or(self.history);
            root.inbox = root.inbox.take().or_else(|| self.inbox.clone());
            root.ignore.extend(self.ignore.iter().cloned());
            // A configuration discovered inside a workspace must not travel with it.
            root.ignore.push("fileroach.toml".into());
            if let Some(path) = source.filter(|path| path.starts_with(&root.local)) {
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("config inside a root needs a UTF-8 filename")?;
                root.ignore
                    .push(IgnoreRule::Glob(globset::escape(filename)));
            }
            validate_ignores(&root.ignore)
                .with_context(|| format!("validate ignore rules for root {name:?}"))?;
        }
        Ok(())
    }
}

#[cfg(feature = "service")]
impl Config {
    fn offline_status(
        &self,
        selected: Option<&str>,
        unconfirmed: bool,
    ) -> Result<crate::control::ServiceStatus> {
        let roots = self
            .roots
            .iter()
            .filter(|(name, _)| selected.is_none_or(|wanted| wanted == *name))
            .map(|(name, root)| {
                let mut status = self.status_for(root, RootState::Inactive);
                status.journal = offline_work(&root.local);
                status.pending_at_disconnect |= unconfirmed;
                (name.clone(), status)
            })
            .collect::<BTreeMap<_, _>>();
        ensure!(!roots.is_empty(), "unknown root");
        Ok(session::service_status(roots))
    }

    pub fn policy(
        &self,
        query: &crate::policy::Query,
        observed: Option<&fileroach_core::ObservedPeerPolicy>,
        connected: bool,
    ) -> Result<Reply> {
        let root = self.roots.get(&query.root).context("unknown policy root")?;
        let cached;
        let peer = if let Some(observed) = observed {
            Some(observed)
        } else {
            cached = fileroach_core::last_peer_policy(
                &root.local,
                (&query.root, root.remote(&query.root)),
                self.peers[root.peer()].key(),
            )?;
            cached.as_ref()
        };
        Ok(Reply::Policy(crate::policy::Report::from_rules(
            query,
            root.direction,
            &root.ignore,
            peer,
            connected,
        )?))
    }

    pub fn select(&mut self, selected: Option<&str>) -> Result<()> {
        self.roots
            .retain(|name, _| selected.is_none_or(|wanted| wanted == name));
        ensure!(!self.roots.is_empty(), "unknown root");
        self.peers
            .retain(|name, _| self.roots.values().any(|root| root.peer() == *name));
        Ok(())
    }
}

impl Config {
    fn status_for(&self, root: &Root, state: RootState) -> RootStatus {
        let endpoint = self.peers[root.peer()]
            .endpoint
            .as_deref()
            .unwrap_or(root.peer());
        RootStatus {
            inbox: None,
            history: None,
            local: root.local.clone(),
            remote_endpoint: endpoint.to_owned(),
            state,
            phase: match state {
                RootState::Inactive => "inactive",
                _ => "connecting",
            }
            .into(),
            entries_processed: 0,
            staged_bytes: 0,
            active_stage_remaining_bytes: None,
            journal: None,
            pending_at_disconnect: false,
            durability: Default::default(),
            pending_bytes: None,
            last_progress_unix_ms: None,
            blocker: None,
            skipped: None,
            conflicts: 0,
            pending: false,
            detail: None,
            last_change: None,
            last_checkpoint_unix_ms: None,
        }
    }
}

#[cfg(feature = "service")]
pub fn read_config(path: &Path) -> Result<String> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "config is not a regular file");
    let mut contents = String::new();
    file.take(MAX_CONFIG_SIZE + 1)
        .read_to_string(&mut contents)?;
    check_config_size(&contents)?;
    Ok(contents)
}

#[cfg(feature = "service")]
fn check_config_size(contents: &str) -> Result<()> {
    ensure!(
        contents.len() as u64 <= MAX_CONFIG_SIZE,
        "config exceeds 1 MiB"
    );
    Ok(())
}

#[cfg(feature = "service")]
fn check_policy(path: &Path, previous: &mut String) -> Result<()> {
    let current = read_config(path).context("sync config is unavailable")?;
    if current != *previous {
        let parsed = toml::from_str::<toml::Value>(&current)
            .context("sync config is invalid. Fix it and restart sync")?;
        ensure!(
            parsed == toml::from_str::<toml::Value>(previous)?,
            "sync config changed. Restart sync to apply the new config"
        );
        *previous = current;
    }
    Ok(())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains([':', '/', '\\'])
        && !name.chars().any(char::is_control)
}

#[cfg(feature = "cli")]
pub fn bootstrap_config<'a>(
    mappings: impl IntoIterator<Item = (&'a str, &'a Path, &'a [IgnoreRule])>,
    peer: &str,
    key: &str,
    listen: Option<SocketAddr>,
    endpoint: Option<String>,
) -> Result<String> {
    ensure!(valid_name(peer), "invalid peer name");
    decode_public_key(key)?;
    let peer = peer.to_owned();
    let mut roots = BTreeMap::new();
    for (name, local, ignore) in mappings {
        ensure!(valid_name(name), "invalid root name {name:?}");
        ensure!(!roots.contains_key(name), "duplicate root name {name:?}");
        roots.insert(
            name.to_owned(),
            Root {
                inbox: None,
                history: None,
                local: local.into(),
                peer: toml::Spanned::new(0..0, peer.clone()),
                remote: None,
                direction: Direction::Both,
                ignore: ignore.to_vec(),
            },
        );
    }
    Ok(toml::to_string_pretty(&Config {
        source: String::new(),
        listen,
        history: None,
        inbox: None,
        stores: BTreeMap::new(),
        ignore: Vec::new(),
        peers: BTreeMap::from([(
            peer.clone(),
            Target {
                public_key: key.into(),
                endpoint,
            },
        )]),
        roots,
    })?)
}

fn address_of(endpoint: &str) -> Result<&str> {
    let address = endpoint
        .strip_prefix("fileroach://")
        .context("use fileroach://HOST:PORT")?;
    ensure!(
        !address.contains(['/', '?', '#', '@']) && !address.chars().any(char::is_whitespace),
        "invalid peer address"
    );
    let (host, port) = address
        .rsplit_once(':')
        .context("peer endpoint requires a port")?;
    ensure!(
        !host.is_empty() && port.parse::<u16>().is_ok_and(|value| value != 0),
        "invalid peer host or port"
    );
    Ok(address)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    source: String,
    target: String,
    direction: Direction,
    ignore: Vec<IgnoreRule>,
    once: bool,
}

struct SessionMode {
    dialer: bool,
    once: bool,
}

#[derive(Deserialize, Serialize)]
enum Answer {
    Permitted {
        direction: Direction,
        ignore: Vec<IgnoreRule>,
    },
    Denied,
}

struct Slot {
    #[cfg(feature = "service")]
    delivery: Mutex<inbox::Delivery>,
    #[cfg(feature = "service")]
    inbox_busy: AtomicBool,
    #[cfg(feature = "service")]
    interrupt_poll: AtomicBool,
    name: String,
    stopped: Arc<AtomicBool>,
    history: Mutex<Option<fileroach_core::History>>,
    history_roots: usize,
    watch: Arc<crate::watch::Hub>,
    peer_policy: Mutex<Option<fileroach_core::ObservedPeerPolicy>>,
    socket: Mutex<Option<Socket>>,
    status: Mutex<RootStatus>,
    feed: Arc<crate::events::StatusFeed>,
    wake: UnixStream,
    notify: UnixStream,
    #[cfg(feature = "service")]
    request: mpsc::SyncSender<mpsc::Sender<Reply>>,
    requests: Mutex<mpsc::Receiver<mpsc::Sender<Reply>>>,
    #[cfg(feature = "service")]
    conflict: mpsc::SyncSender<ConflictWork>,
    conflicts: Mutex<mpsc::Receiver<ConflictWork>>,
}

struct ConflictWork {
    request: Request,
    answer: mpsc::Sender<Reply>,
}

impl Slot {
    fn new(name: &str, status: RootStatus, history_roots: usize) -> Result<Self> {
        let (wake, notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (_request, requests) = mpsc::sync_channel(4);
        let (_conflict, conflicts) = mpsc::sync_channel(4);
        Ok(Self {
            #[cfg(feature = "service")]
            delivery: Default::default(),
            #[cfg(feature = "service")]
            inbox_busy: Default::default(),
            #[cfg(feature = "service")]
            interrupt_poll: Default::default(),
            name: name.to_owned(),
            stopped: Default::default(),
            history: Mutex::new(None),
            history_roots,
            watch: Default::default(),
            peer_policy: Mutex::new(None),
            socket: Mutex::new(None),
            status: Mutex::new(status),
            feed: Default::default(),
            wake,
            notify,
            #[cfg(feature = "service")]
            request: _request,
            requests: Mutex::new(requests),
            #[cfg(feature = "service")]
            conflict: _conflict,
            conflicts: Mutex::new(conflicts),
        })
    }

    fn subscribe_status(&self) -> crate::StatusSubscription {
        self.feed
            .subscribe(self.status.lock().unwrap().snapshot(&self.name))
    }

    fn progress(&self, status: &RootStatus) {
        // An interrupted session can still finish I/O after its replacement publishes.
        if self.stopped.load(Ordering::Acquire) && status.phase != "stopped" {
            return;
        }
        self.feed.publish(|| status.snapshot(&self.name));
    }

    fn record_history(&self, report: serde_json::Value) {
        let mut status = self.status.lock().unwrap();
        let changed = RootStatus::history_fields(status.history.as_ref())
            != RootStatus::history_fields(Some(&report));
        status.history = Some(report);
        if changed {
            self.progress(&status);
        }
    }

    fn poll_history(&self, root: &Root, busy: &mut u8) -> Duration {
        let report = self
            .with_history(root, |owner| {
                *busy = if owner.poll(false) {
                    (*busy + 1).min(3)
                } else {
                    0
                };
                owner.status()
            })
            .unwrap_or_else(
                |error| serde_json::json!({"state":"blocked", "detail": format!("{error:#}")}),
            );
        if !self.stopped.load(Ordering::Acquire) {
            self.record_history(report);
        }
        // Coalesce successive edits under load. Foreground requests drain on demand.
        Duration::from_millis(150 * (1 + u64::from(*busy)))
    }

    fn capture_history(&self, root: &Root, wait: impl Fn(Duration) -> bool) {
        let mut busy = 0;
        while !self.stopped.load(Ordering::Acquire) && wait(self.poll_history(root, &mut busy)) {}
        self.finish_history();
    }

    fn finish_history(&self) {
        let owner = self.history.lock().unwrap().take();
        if let Some(mut history) = owner {
            history.poll(true);
            if let Ok(report) = history.status() {
                self.record_history(report);
            }
        }
    }

    fn with_history<T>(
        &self,
        root: &Root,
        f: impl FnOnce(&mut fileroach_core::History) -> Result<T>,
    ) -> Result<T> {
        let mut owner = self.history.lock().unwrap();
        ensure!(!self.stopped.load(Ordering::Acquire), "root retired");
        if owner.is_none() {
            *owner = Some(fileroach_core::History::open_for_roots(
                &root.local,
                &root.ignore,
                self.history_roots,
            )?);
        }
        f(owner.as_mut().unwrap())
    }

    #[cfg(feature = "service")]
    fn flush(&self) -> Result<Option<mpsc::Receiver<Reply>>> {
        let status = self.status.lock().unwrap();
        if status.state != RootState::Connected {
            return Ok(None);
        }
        let (answer, receiver) = mpsc::channel();
        self.request
            .try_send(answer)
            .map_err(|_| anyhow::anyhow!("root control queue is busy"))?;
        let _ = (&self.notify).write_all(&[1]);
        Ok(Some(receiver))
    }

    fn drain_wake(&self) {
        let mut bytes = [0; 64];
        while matches!((&self.wake).read(&mut bytes), Ok(n) if n > 0) {}
    }

    #[cfg(feature = "service")]
    fn request_conflict(&self, request: Request) -> Result<Reply> {
        let (answer, response) = mpsc::channel();
        {
            let status = self.status.lock().unwrap();
            ensure!(status.state == RootState::Connected, "peer is disconnected");
            self.conflict
                .try_send(ConflictWork { request, answer })
                .map_err(|_| anyhow::anyhow!("root control queue is busy"))?;
        }
        let _ = (&self.notify).write_all(&[1]);
        response.recv().context("root stopped before replying")
    }

    fn requests(&self) -> Vec<mpsc::Sender<Reply>> {
        self.requests.lock().unwrap().try_iter().collect()
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        #[cfg(feature = "service")]
        self.interrupt_poll.store(true, Ordering::Release);
        if let Some(socket) = self.socket.lock().unwrap().as_ref() {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = (&self.notify).write_all(&[1]);
        self.watch.wake();
    }

    fn reserve(&self, socket: &Socket) -> Result<Lease<'_>> {
        #[cfg(feature = "service")]
        let _offline = self.delivery.try_lock().map_err(|_| {
            self.interrupt_poll.store(true, Ordering::Release);
            RemoteBusy
        })?;
        let mut active = self.socket.lock().unwrap();
        ensure!(!self.stopped.load(Ordering::Acquire), "sync has stopped");
        ensure!(active.is_none(), "workspace pair already has a session");
        *active = Some(socket.try_clone()?);
        Ok(Lease(self))
    }

    #[cfg(feature = "service")]
    fn active(&self) -> bool {
        self.socket.lock().unwrap().is_some()
    }

    fn record_changes(&self, changes: &[Change]) {
        let Some(change) = changes
            .iter()
            .rev()
            .find(|change| change.action != Action::Conflict)
        else {
            return;
        };
        self.status.lock().unwrap().last_change = Some(RootChange {
            path: change.path.clone(),
            action: change.action,
            delete: change.delete,
            unix_ms: unix_ms(),
        });
    }

    fn connected(&self) {
        let mut status = self.status.lock().unwrap();
        status.reset(RootState::Connected);
        self.progress(&status);
        drop(status);
        self.watch.wake();
    }

    fn changes<R: Read + AsFd, W: Write>(
        &self,
        session: &mut SyncSession<std::io::BufReader<R>, W>,
        events: &Events,
        previous: &mut Vec<Change>,
        mut changes: Vec<Change>,
    ) -> Result<()> {
        self.record_changes(&changes);
        // Filter persistent conflicts once for both the peer and subscriber.
        // Only conflicts need to survive this round.
        let mut conflicts = Vec::new();
        changes.retain(|change| {
            if change.action != Action::Conflict {
                return true;
            }
            conflicts.push(change.clone());
            !previous.contains(change)
        });
        *previous = conflicts;
        let result = session.report_peer_changes(&changes);
        events.changes(&self.name, changes);
        result
    }
}

#[cfg(feature = "service")]
pub(crate) fn offline_work(root: &Path) -> Option<fileroach_core::RecoveryWork> {
    let replica = fileroach_core::workspace_replica_id(root).ok().flatten()?;
    fileroach_core::inspect_replica_work(&replica)
        .ok()
        .flatten()
}

pub fn unix_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug)]
struct RemoteBusy;
impl std::fmt::Display for RemoteBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote root already has a session")
    }
}
impl std::error::Error for RemoteBusy {}

struct Lease<'a>(&'a Slot);

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut active = self.0.socket.lock().unwrap();
        let mut status = self.0.status.lock().unwrap();
        status.phase = "reconnecting".into();
        status.state = RootState::Reconnecting;
        status.pending_at_disconnect |= status.pending || status.conflicts > 0;
        status.pending = false;
        status.active_stage_remaining_bytes = None;
        self.0.watch.wake();
        drop(self.0.requests());
        self.0.conflicts.lock().unwrap().try_iter().for_each(drop);
        if let Some(socket) = active.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

impl RootStatus {
    fn reset(&mut self, state: RootState) {
        self.state = state;
        self.pending = state == RootState::Connected;
        self.phase = if self.pending {
            "scanning"
        } else {
            "connecting"
        }
        .into();
        self.entries_processed = 0;
        self.staged_bytes = 0;
        self.active_stage_remaining_bytes = None;
        self.pending_at_disconnect = false;
        self.last_progress_unix_ms = None;
        self.blocker = None;
        self.skipped = None;
        self.conflicts = 0;
        self.detail = None;
    }

    fn history_fields(report: Option<&serde_json::Value>) -> (Option<&str>, Option<&str>) {
        let Some(report) = report else {
            return (None, None);
        };
        (report["last_revision"].as_str(), report["detail"].as_str())
    }

    fn snapshot(&self, name: &str) -> SyncStatus {
        let (revision, error) = Self::history_fields(self.history.as_ref());
        SyncStatus {
            root: name.to_owned(),
            phase: match self.phase.as_str() {
                "scanning" => SyncPhase::Scanning,
                "transferring" => SyncPhase::Transferring,
                "awaiting_checkpoint" => SyncPhase::AwaitingCheckpoint,
                "synced" | "blocked" => SyncPhase::Idle,
                "stopped" => SyncPhase::Stopped,
                "failed" => SyncPhase::Failed,
                "reconfiguring" => SyncPhase::Reconfiguring,
                _ => SyncPhase::Connecting,
            },
            entries_processed: self.entries_processed,
            staged_bytes: self.staged_bytes,
            remaining_bytes: self.active_stage_remaining_bytes,
            conflicts: self.conflicts,
            blocker: self.blocker.clone(),
            skipped: self.skipped.clone(),
            history_revision: revision.map(str::to_owned),
            history_error: error.map(str::to_owned),
            error: self.detail.clone(),
        }
    }

    fn set_pending(&mut self, pending: bool) {
        self.pending = pending;
        if !pending {
            self.active_stage_remaining_bytes = None;
            self.phase = if self.conflicts == 0 {
                "synced"
            } else {
                "blocked"
            }
            .into();
        }
    }
}

// The coordinator derives this locally. The other peer receives the same
// fields in a single progress message. Publish the same transitions on both.
#[derive(Default, PartialEq)]
struct Round {
    pending: bool,
    conflicts: usize,
    blocker: Option<fileroach_core::Blocker>,
    skipped: Option<fileroach_core::SkippedEntries>,
}

impl Round {
    fn publish(
        &self,
        slot: &Slot,
        events: &Events,
        checkpoint: bool,
        flushed: bool,
        live: Option<&mut bool>,
    ) {
        let mut status = slot.status.lock().unwrap();
        let settled = status.pending && !self.pending;
        let count_changed = status.conflicts != self.conflicts;
        let blocker_changed = status.blocker != self.blocker;
        let skipped_changed = status.skipped != self.skipped;
        if blocker_changed {
            status.blocker.clone_from(&self.blocker);
        }
        if skipped_changed {
            status.skipped.clone_from(&self.skipped);
        }
        status.conflicts = self.conflicts;
        status.detail = None;
        status.set_pending(self.pending);
        if checkpoint || (flushed && !self.pending && self.conflicts == 0) {
            status.last_checkpoint_unix_ms = Some(unix_ms());
        }
        if checkpoint && events.subscribed() {
            events.emit(Event::Checkpoint {
                root: slot.name.clone(),
                pending: self.pending,
            });
        }
        let Some(announced) = live else {
            // The exchange emits one final snapshot after successful completion.
            return;
        };
        let ready = !*announced && !self.pending;
        let conflicts = *announced && count_changed;
        *announced |= ready;
        if !ready && !settled && !count_changed && !blocker_changed && !skipped_changed {
            return;
        }
        slot.progress(&status);
        if (ready || conflicts) && events.subscribed() {
            let snapshot = status.snapshot(&slot.name);
            events.emit(if ready {
                Event::Ready(snapshot)
            } else {
                Event::Conflicts(snapshot)
            });
        }
    }
}

struct ControlBridge<'a> {
    round: Round,
    slot: &'a Slot,
    events: &'a Events,
    once: bool,
    announced: bool,
    waiting: Vec<mpsc::Sender<Reply>>,
    conflict_answer: Option<mpsc::Sender<Reply>>,
}

impl PairedControl for ControlBridge<'_> {
    #[cfg(feature = "service")]
    fn confirm_inbox_handoff(&mut self, stream: &str) -> Result<()> {
        ensure!(
            self.slot.delivery.lock().unwrap().handoff() == Some(stream),
            "inbox handoff stream changed"
        );
        Ok(())
    }

    #[cfg(feature = "service")]
    fn refresh_inbox(
        &mut self,
        grant: Option<serde_json::Value>,
    ) -> Result<Option<serde_json::Value>> {
        let mut state = self.slot.delivery.lock().unwrap();
        state.accept(grant)?;
        state.take_renewal()
    }
    fn checkpoint(&mut self, transfers_pending: bool) {
        // A checkpoint can be the last message when the summary is unchanged.
        // Only a real progress report can establish initial readiness.
        self.round.pending = transfers_pending;
        self.round.publish(
            self.slot,
            self.events,
            true,
            false,
            self.announced.then_some(&mut self.announced),
        );
        self.slot.watch.wake();
    }

    fn blocker(&mut self, blocker: Option<fileroach_core::Blocker>) {
        self.round.blocker = blocker;
    }
    fn skipped(&mut self, skipped: Option<fileroach_core::SkippedEntries>) {
        self.round.skipped = skipped;
    }
    fn changes(&mut self, changes: Vec<Change>) -> Result<()> {
        self.slot.record_changes(&changes);
        self.events.changes(&self.slot.name, changes);
        Ok(())
    }

    fn wakeup(&self) -> BorrowedFd<'_> {
        self.slot.wake.as_fd()
    }

    fn take_flush(&mut self) -> bool {
        self.slot.drain_wake();
        if !self.waiting.is_empty() {
            return false;
        }
        self.waiting = self.slot.requests();
        #[cfg(feature = "service")]
        if self.slot.delivery.lock().unwrap().request_round() {
            return true;
        }
        !self.waiting.is_empty()
    }

    fn take_conflict_request(&mut self) -> Result<Option<serde_json::Value>> {
        if self.conflict_answer.is_some() {
            return Ok(None);
        }
        let Ok(work) = self.slot.conflicts.lock().unwrap().try_recv() else {
            return Ok(None);
        };
        self.conflict_answer = Some(work.answer);
        Ok(Some(serde_json::to_value(work.request)?))
    }

    fn deliver_conflict_result(&mut self, result: serde_json::Value) -> Result<()> {
        let answer = self
            .conflict_answer
            .take()
            .context("unexpected conflict reply")?;
        let _ = answer.send(serde_json::from_value(result)?);
        Ok(())
    }

    fn progress(&mut self, pending: bool, conflicts: usize, flushed: bool) -> Result<()> {
        #[cfg(feature = "service")]
        if !pending && conflicts == 0 {
            let mut delivery = self.slot.delivery.lock().unwrap();
            delivery.persist_offer()?;
            delivery.acknowledge_offer()?;
        }
        self.round.pending = pending;
        self.round.conflicts = conflicts;
        self.round.publish(
            self.slot,
            self.events,
            false,
            flushed,
            (!self.once).then_some(&mut self.announced),
        );
        self.slot.watch.wake();
        if flushed {
            answer_flush(self.waiting.drain(..), self.slot);
        }
        Ok(())
    }
}

fn reverse_side(side: &mut Side) {
    *side = match side {
        Side::Local => Side::Remote,
        Side::Remote => Side::Local,
    };
}

fn conflict_reply<R: BufRead, W: Write>(
    name: &str,
    session: &mut SyncSession<R, W>,
    request: Request,
    events: &Events,
    peer_root: Option<&str>,
) -> Reply {
    let perform = || -> Result<Reply> {
        let mut request = request;
        if let Some(remote) = peer_root {
            let set_root = |key: &mut ConflictKey| -> Result<()> {
                ensure!(
                    key.root == remote,
                    "conflict selector belongs to a different root"
                );
                key.root = name.into();
                Ok(())
            };
            match &mut request {
                Request::Diff { .. } => {}
                Request::Conflicts { only, after } => {
                    for key in only.iter_mut().chain(after.iter_mut()) {
                        set_root(key)?;
                    }
                }
                Request::ShowConflict { key, side, .. } => {
                    set_root(key)?;
                    reverse_side(side);
                }
                Request::ResolveChecked { key, choice, .. } => {
                    set_root(key)?;
                    if let Choice::Keep { side } = choice {
                        reverse_side(side);
                    }
                }
                _ => bail!("unexpected peer conflict request"),
            }
        }
        let mut reply = session::root_request(name, session, request, events)?;
        if matches!(reply, Reply::Resolved) {
            session.sync(false)?;
        }
        if let Some(remote) = peer_root {
            match &mut reply {
                Reply::Diff(crate::control::LiveDiff { conflicts, .. }) => {
                    for (root, _) in conflicts {
                        *root = remote.into();
                    }
                }
                Reply::Conflicts(crate::control::ConflictPage { items, next, .. }) => {
                    for item in items {
                        item.key.root = remote.into();
                        let info = &mut item.info;
                        std::mem::swap(&mut info.versions.local, &mut info.versions.peer);
                        std::mem::swap(&mut info.can_keep_local, &mut info.can_keep_peer);
                    }
                    if let Some(key) = next {
                        key.root = remote.into();
                    }
                }
                Reply::ConflictPreview(crate::control::ConflictPreview { key, side, .. }) => {
                    key.root = remote.into();
                    reverse_side(side);
                }
                _ => {}
            }
        }
        Ok(reply)
    };
    match perform() {
        Ok(reply) => reply,
        Err(error) if error.is::<StaleConflict>() => Reply::StaleConflict {
            message: error.to_string(),
        },
        Err(error) => Reply::Error {
            message: format!("{error:#}"),
            conflicts: false,
        },
    }
}

fn answer_flush(answers: impl IntoIterator<Item = mpsc::Sender<Reply>>, slot: &Slot) {
    for answer in answers {
        let status = slot.status.lock().unwrap();
        let conflicts = status.conflicts;
        let reply = if conflicts == 0 {
            session::flushed(&slot.name, status.skipped.clone())
        } else {
            Reply::Error {
                message: format!(
                    "{conflicts} unresolved conflicts{}. Run fileroach conflict list.",
                    status
                        .blocker
                        .as_ref()
                        .map(blocker_text)
                        .unwrap_or_default()
                ),
                conflicts: true,
            }
        };
        let _ = answer.send(reply);
    }
}

pub fn blocker_text(blocker: &fileroach_core::Blocker) -> String {
    let side = match (blocker.local_unsupported, blocker.remote_unsupported) {
        (true, true) => "both sides ",
        (true, false) => "local ",
        (false, true) => "remote ",
        _ => "",
    };
    format!(
        " · {side}{:?} · {}",
        blocker.path,
        crate::conflict_page::reason_text(blocker.reason)
    )
}

#[cfg(feature = "service")]
pub fn skipped_text(skipped: &fileroach_core::SkippedEntries) -> String {
    format!(
        "{} unsupported paths skipped · first {:?}",
        skipped.count, skipped.first_path
    )
}

struct Runtime {
    journal_directory: Option<PathBuf>,
    config: Config,
    identity: Arc<Identity>,
    roots: BTreeMap<String, Arc<Slot>>,
    draining: Arc<AtomicBool>,
    stopped: AtomicBool,
    #[cfg(feature = "service")]
    handshakes: Arc<AtomicUsize>,
    #[cfg(feature = "service")]
    outbound: BTreeMap<PublicKey, Arc<service::Admissions>>,
}

impl Runtime {
    fn new(config: Config, identity: Arc<Identity>, previous: Option<&Self>) -> Result<Self> {
        ensure!(
            config
                .peers
                .values()
                .all(|peer| peer.key() != identity.public()),
            "a peer key equals the local identity"
        );
        let history_roots = config
            .roots
            .values()
            .filter(|root| root.history_enabled())
            .count();
        let roots = config
            .roots
            .iter()
            .map(|(name, root)| {
                Ok((
                    name.clone(),
                    match previous.filter(|old| old.config.same_root(&config, name)) {
                        Some(old) => old.roots[name].clone(),
                        None => Arc::new(Slot::new(
                            name,
                            config.status_for(root, RootState::Connecting),
                            history_roots,
                        )?),
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        #[cfg(feature = "service")]
        let outbound = config
            .peers
            .values()
            .filter(|peer| peer.endpoint.is_some())
            .map(|peer| {
                let key = peer.key();
                let limit = previous
                    .and_then(|old| old.outbound.get(&key))
                    .cloned()
                    .unwrap_or_default();
                (key, limit)
            })
            .collect();
        Ok(Self {
            journal_directory: None,
            config,
            identity,
            roots,
            draining: previous.map(|old| old.draining.clone()).unwrap_or_default(),
            stopped: AtomicBool::new(false),
            #[cfg(feature = "service")]
            outbound,
            #[cfg(feature = "service")]
            handshakes: previous
                .map(|old| old.handshakes.clone())
                .unwrap_or_default(),
        })
    }
}

impl Runtime {
    fn restore_watch(&self, name: &str, slot: &Slot) -> Result<()> {
        let root = &self.config.roots[name];
        if slot.watch.source.lock().unwrap().is_none() {
            let restored = fileroach_core::WatchSource::restore(
                &root.local,
                &self.identity.public(),
                &self.config.peers[root.peer()].key(),
                (name, root.remote(name)),
                &root.ignore,
                self.journal_directory.as_deref(),
            )?;
            if let Some(source) = restored {
                slot.watch.source.lock().unwrap().get_or_insert(source);
            }
        }
        Ok(())
    }
}

#[cfg(feature = "service")]
impl Runtime {
    fn ack_watch(&self, token: &str) -> Result<Reply> {
        let mut lookup_error = None;
        for (name, slot) in &self.roots {
            let lookup = self.restore_watch(name, slot).and_then(|()| {
                let source = slot.watch.source.lock().unwrap().clone();
                if let Some(source) = source
                    && source.matches_root(&self.config.roots[name].local)?
                {
                    return source.ack(token);
                }
                Ok(false)
            });
            match lookup {
                Ok(true) => {
                    slot.watch.wake();
                    return Ok(Reply::Acknowledged);
                }
                Ok(false) => {}
                Err(error) => {
                    lookup_error.get_or_insert(error.context(format!("root {name}")));
                }
            }
        }
        if let Some(error) = lookup_error {
            return Err(error);
        }
        bail!("unknown watch token for this config")
    }

    fn flush_for_shutdown(&self) -> Result<()> {
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        eprintln!("Flushing connected roots before shutdown.");
        let requests: Vec<_> = self
            .roots
            .iter()
            .map(|(name, slot)| (name, slot.flush()))
            .collect();
        let mut unconfirmed = Vec::new();
        for (name, request) in requests {
            let outcome = match request {
                Ok(Some(reply)) => match reply
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    Ok(Reply::Flushed { skipped }) => {
                        for (root, summary) in skipped {
                            eprintln!("{root}  {}", skipped_text(&summary));
                        }
                        Ok(())
                    }
                    Ok(Reply::Error { message, .. } | Reply::FlushInterrupted { message, .. }) => {
                        Err(message)
                    }
                    Ok(_) => Err("unexpected flush reply".into()),
                    Err(mpsc::RecvTimeoutError::Timeout) => Err("shutdown flush timed out".into()),
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err("peer disconnected during flush".into())
                    }
                },
                Ok(None) => Err("peer is disconnected".into()),
                Err(error) => Err(error.to_string()),
            };
            match outcome {
                Ok(()) => eprintln!("{name}: flushed before shutdown."),
                Err(reason) => unconfirmed.push(format!("{name}: {reason}")),
            }
        }
        ensure!(
            unconfirmed.is_empty(),
            "shutdown could not confirm durable sync for {}",
            unconfirmed.join(", ")
        );
        Ok(())
    }
}

impl Runtime {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        for slot in self.roots.values() {
            slot.stop();
        }
    }
}

#[cfg(feature = "service")]
impl Runtime {
    fn request_conflict(&self, key: &ConflictKey, request: Request) -> Result<Reply> {
        self.roots
            .get(&key.root)
            .with_context(|| format!("unknown root {:?}", key.root))?
            .request_conflict(request)
    }

    fn handle_conflicts(&self, request: Request) -> Result<Reply> {
        match request {
            Request::Diff { root } => {
                if let Some(root) = &root {
                    ensure!(self.roots.contains_key(root), "unknown root {root:?}");
                }
                let (mut conflicts, mut unavailable, mut truncated) =
                    (Vec::new(), Vec::new(), false);
                for (name, slot) in &self.roots {
                    if root.as_ref().is_some_and(|wanted| wanted != name) {
                        continue;
                    }
                    if slot.status.lock().unwrap().state != RootState::Connected {
                        unavailable.push(name.clone());
                        continue;
                    }
                    let Reply::Diff(crate::control::LiveDiff {
                        conflicts: items,
                        truncated: more,
                        ..
                    }) = slot.request_conflict(Request::Diff { root: None })?
                    else {
                        bail!("invalid diff reply");
                    };
                    let limit = 128usize.saturating_sub(conflicts.len());
                    truncated |= more || items.len() > limit;
                    conflicts.extend(items.into_iter().take(limit));
                }
                Ok(Reply::Diff(crate::control::LiveDiff {
                    conflicts,
                    truncated,
                    unavailable,
                }))
            }
            Request::Conflicts { only: None, after } => {
                let unavailable = self
                    .roots
                    .iter()
                    .filter_map(|(name, slot)| {
                        (slot.status.lock().unwrap().state != RootState::Connected)
                            .then_some(name.clone())
                    })
                    .collect::<Vec<_>>();
                let mut page = Conflicts::default();
                for (name, slot) in &self.roots {
                    if unavailable.contains(name)
                        || after.as_ref().is_some_and(|key| key.root > *name)
                    {
                        continue;
                    }
                    let after = after.as_ref().filter(|key| &key.root == name).cloned();
                    let Reply::Conflicts(crate::control::ConflictPage { items, next, .. }) =
                        slot.request_conflict(Request::Conflicts { only: None, after })?
                    else {
                        bail!("invalid conflict list reply");
                    };
                    for item in items {
                        if !page.push(item)? {
                            return Ok(page.finish(true, unavailable));
                        }
                    }
                    if next.is_some() {
                        return Ok(page.finish(true, unavailable));
                    }
                }
                Ok(page.finish(false, unavailable))
            }
            Request::Conflicts {
                only: Some(ref key),
                ..
            }
            | Request::ShowConflict { ref key, .. }
            | Request::ResolveChecked { ref key, .. } => {
                self.request_conflict(&key.clone(), request)
            }
            _ => bail!("unexpected conflict command"),
        }
    }

    fn negotiate_inbound(
        &self,
        socket: TcpStream,
        deadline: Instant,
    ) -> Result<(String, Channel, Offer, Option<network::PeerWebSocket>)> {
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(admission_time_left(deadline)?))?;
        let mut beginning = [0];
        ensure!(
            socket.peek(&mut beginning)? == 1,
            "peer closed before its handshake"
        );
        let (socket, carrier): (Socket, _) = if beginning == *b"G" {
            let (stream, carrier) = network::peer_websocket_accept(socket, deadline)?;
            (stream.into(), Some(carrier))
        } else {
            (socket.into(), None)
        };
        let (name, channel, offer) =
            self.negotiate_peer(socket.with_admission_deadline(deadline))?;
        Ok((name, channel, offer, carrier))
    }

    fn negotiate_peer(&self, socket: Socket) -> Result<(String, Channel, Offer)> {
        let mut channel = Channel::accept(socket, &self.identity, |key| {
            !self.stopped.load(Ordering::Acquire)
                && self.config.peers.values().any(|peer| peer.key() == *key)
        })
        .context("authenticate the incoming peer")?;
        let offer: Offer = channel.receive().context("read the incoming root offer")?;
        ensure!(!self.stopped.load(Ordering::Acquire), "sync has stopped");
        let allowed = self.config.roots.get(&offer.target).filter(|root| {
            self.config.peers[root.peer()].key() == channel.remote
                && root.remote(&offer.target) == offer.source
        });
        let Some(allowed) = allowed else {
            channel.send(&Answer::Denied)?;
            bail!("remote asked for a root outside its authorized mapping");
        };
        validate_ignores(&offer.ignore)?;
        channel.send(&Answer::Permitted {
            direction: allowed.direction,
            ignore: allowed.ignore.clone(),
        })?;
        channel.finish_admission()?;
        Ok((offer.target.clone(), channel, offer))
    }

    fn serve_peer(
        &self,
        name: &str,
        channel: Channel,
        offer: Offer,
        events: &Events,
    ) -> Result<bool> {
        self.session(
            name,
            channel,
            offer.direction,
            offer.ignore,
            SessionMode {
                dialer: false,
                once: offer.once,
            },
            events,
        )
    }
}

impl Runtime {
    fn retry_busy(mut dial: impl FnMut() -> Result<bool>) -> Result<bool> {
        // The peer can still be releasing the previous session's lease.
        let mut result = dial();
        for ms in [10, 20, 40, 80, 160, 320] {
            if !matches!(&result, Err(e) if e.is::<RemoteBusy>()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(ms));
            result = dial();
        }
        result
    }

    fn dial(&self, name: &str, endpoint: &str, once: bool, events: &Events) -> Result<bool> {
        let root = &self.config.roots[name];
        let peer = &self.config.peers[root.peer()];
        let key = peer.key();
        #[cfg(feature = "service")]
        let admission = self.outbound[&key].acquire();
        ensure!(
            !self.draining.load(Ordering::Acquire)
                && !self.roots[name].stopped.load(Ordering::Acquire),
            "sync has stopped"
        );
        let _forward;
        let _websocket;
        let socket: Socket = if let Some(ssh) = endpoint.strip_prefix("ssh://") {
            let (link, guard) = transport::forward_ssh(ssh)?;
            _forward = guard;
            link.into()
        } else if endpoint.starts_with("https://") {
            let (link, guard) = network::peer_websocket_dial(endpoint)?;
            _websocket = guard;
            link.into()
        } else {
            address_of(endpoint)?
                .to_socket_addrs()?
                .find_map(|address| {
                    TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()
                })
                .context("configured peer is unreachable")?
                .into()
        };
        let mut channel = Channel::dial(socket, &self.identity, &key)
            .context("authenticate the configured peer")?;
        let offer = Offer {
            source: name.into(),
            target: root.remote(name).into(),
            direction: root.direction,
            ignore: root.ignore.clone(),
            once,
        };
        let answer: Answer = channel.exchange(&offer).with_context(|| {
            if offer
                .ignore
                .iter()
                .any(|r| matches!(r, IgnoreRule::WithExceptions { .. }))
            {
                "authorize the root pair; ignore exceptions require an updated Fileroach peer"
            } else {
                "authorize the configured root pair"
            }
        })?;
        #[cfg(feature = "service")]
        drop(admission);
        let Answer::Permitted { direction, ignore } = answer else {
            bail!("the configured peer has not authorized this root mapping");
        };
        validate_ignores(&ignore)?;
        self.session(
            name,
            channel,
            direction,
            ignore,
            SessionMode { dialer: true, once },
            events,
        )
    }

    fn session(
        &self,
        name: &str,
        mut channel: Channel,
        remote_direction: Direction,
        remote_ignore: Vec<IgnoreRule>,
        mode: SessionMode,
        events: &Events,
    ) -> Result<bool> {
        ensure!(
            !self.draining.load(Ordering::Relaxed),
            "sync is shutting down"
        );
        let config = &self.config.roots[name];
        let slot = &self.roots[name];
        let direction = config
            .direction
            .shared(remote_direction)
            .context("both directions are blocked by root policy")?;
        let peer_policy = fileroach_core::ObservedPeerPolicy {
            direction: remote_direction,
            ignore: remote_ignore,
        };
        let mut ignore = config.ignore.clone();
        ignore.extend(peer_policy.ignore.iter().cloned());
        ignore.sort_unstable();
        ignore.dedup();
        // Keep admission order stable when both sides dial at once.
        let admits = self.identity.public() < channel.remote;
        let _lease = if admits {
            let lease = slot.reserve(channel.socket());
            channel.send(&lease.is_ok())?;
            let lease = lease?;
            ensure!(channel.receive::<bool>()?, RemoteBusy);
            lease
        } else {
            ensure!(channel.receive::<bool>()?, RemoteBusy);
            let lease = slot.reserve(channel.socket());
            channel.send(&lease.is_ok())?;
            lease?
        };
        ensure!(!slot.stopped.load(Ordering::Acquire), "sync has stopped");
        #[cfg(feature = "service")]
        channel.begin_root_setup()?;
        #[cfg(feature = "service")]
        if self.journal_directory.is_none()
            && direction != Direction::Send
            && self.config.store(config).is_some()
        {
            channel.setup_work(|| self.reconcile_inbox(name, &ignore))?;
        }
        let mut workspace = if config.history_enabled() {
            slot.with_history(config, |owner| {
                owner.paired(&ignore, &self.identity.public(), &channel.remote)
            })?
        } else {
            PairedWorkspace::open(
                &config.local,
                &ignore,
                &self.identity.public(),
                &channel.remote,
            )?
        };
        workspace.set_journal_directory(self.journal_directory.clone());
        let activity = slot.clone();
        workspace.observe_activity(Arc::new(move |phase, count, bytes, remaining| {
            let mut state = activity.status.lock().unwrap();
            let changed = state.phase != phase || !state.pending;
            let sample = changed
                || state.staged_bytes >> 20 != (state.staged_bytes + bytes) >> 20
                || state.entries_processed / 256 != (state.entries_processed + count) / 256;
            phase.clone_into(&mut state.phase);
            state.entries_processed += count;
            state.staged_bytes += bytes;
            if remaining.is_some() || count > 0 || changed {
                state.active_stage_remaining_bytes = remaining;
            }
            state.last_progress_unix_ms = Some(unix_ms());
            state.pending = true;
            if sample {
                activity.progress(&state);
            }
            drop(state);
            if changed {
                activity.watch.wake();
            }
        }));
        workspace.watch_revocation(Arc::clone(&slot.stopped));
        #[cfg(feature = "service")]
        let _inbox_lock;
        #[cfg(feature = "service")]
        let remote_replica = {
            let replica = inbox::Replica {
                state: workspace.state()?,
                inbox_v2: !mode.once && self.journal_directory.is_none(),
                offer: direction != Direction::Send && self.config.store(config).is_some(),
            };
            let other: inbox::Replica = channel
                .exchange(&replica)
                .context("exchange replica state")?;
            _inbox_lock = self.live_inbox_lock(name, replica.offer || other.offer)?;
            if replica.inbox_v2 && other.inbox_v2 && (replica.offer || other.offer) {
                ensure!(
                    !(replica.offer && other.offer),
                    "both peers configured an inbox for this root; set inbox = false on the sender"
                );
                self.negotiate_inbox(
                    name,
                    &mut channel,
                    direction,
                    &ignore,
                    &replica.state.identity,
                    &other,
                )?;
            } else {
                *slot.delivery.lock().unwrap() = Default::default();
            }
            if self.journal_directory.is_none() {
                self.retire_sender(name)?;
                self.retire_unreplaced_receiver(name)?;
            }
            other.state
        };
        #[cfg(not(feature = "service"))]
        let remote_replica: ReplicaState = channel
            .exchange(&workspace.state()?)
            .context("exchange replica state")?;
        #[cfg(feature = "service")]
        if self.journal_directory.is_none()
            && direction != Direction::Send
            && self.config.store(config).is_some()
        {
            channel.setup_work(|| self.adopt_inbox(name, &workspace, &remote_replica, &ignore))?;
        }
        let (local_recovery, source) = workspace.recovery_and_watch(&remote_replica, &ignore)?;
        let source = source.authorize(
            (name, config.remote(name)),
            &config.ignore,
            channel.remote,
            &peer_policy,
        )?;
        *slot.peer_policy.lock().unwrap() = Some(peer_policy);
        let previous = slot.watch.source.lock().unwrap().replace(source.clone());
        if previous.is_some_and(|previous| !previous.same_scope(&source)) {
            slot.status.lock().unwrap().last_checkpoint_unix_ms = None;
        }
        slot.watch.wake();
        let remote_recovery: RecoveryState = channel.exchange(&local_recovery)?;
        ensure!(
            !(local_recovery.unconfirmed && remote_recovery.unconfirmed),
            "both peers have unsettled work; keeping both workspaces intact"
        );
        // Give unresolved work to its journal owner. Otherwise either dial direction can drive.
        let coordinator = if local_recovery.unconfirmed != remote_recovery.unconfirmed {
            local_recovery.unconfirmed
        } else if local_recovery.has_history != remote_recovery.has_history {
            local_recovery.has_history
        } else {
            mode.dialer
        };
        let once = mode.once;
        channel.finish_setup()?;
        slot.connected();
        let conflicts = if !coordinator {
            let mut bridge = ControlBridge {
                round: Round::default(),
                slot,
                events,
                once,
                announced: false,
                waiting: Vec::new(),
                conflict_answer: None,
            };
            serve_paired(
                workspace,
                channel.reader,
                channel.writer,
                PairedScope {
                    ignore: &ignore,
                    direction,
                    once,
                    control: &mut bridge,
                },
            )?
        } else {
            let mut session = SyncSession::resume_paired(
                workspace,
                Peer::new(channel.reader, channel.writer),
                &ignore,
                direction,
            )?;
            let (mut previous, mut announced, mut reported) = (Vec::new(), false, None);
            loop {
                ensure!(!slot.stopped.load(Ordering::Acquire), "sync has stopped");
                let changes = if once {
                    session.sync(false)?
                } else {
                    session.sync_live()?
                };
                slot.changes(&mut session, events, &mut previous, changes)?;
                slot.drain_wake();
                ensure!(!slot.stopped.load(Ordering::Acquire), "sync has stopped");
                if let Some(request) = session.take_peer_conflict_request() {
                    let reply = conflict_reply(
                        name,
                        &mut session,
                        serde_json::from_value(request)?,
                        events,
                        Some(config.remote(name)),
                    );
                    session.deliver_peer_conflict_result(serde_json::to_value(reply)?)?;
                }
                for work in slot.conflicts.lock().unwrap().try_iter() {
                    let reply = conflict_reply(name, &mut session, work.request, events, None);
                    let _ = work.answer.send(reply);
                }
                let local_flush = slot.requests();
                let peer_flush = session.take_peer_flush();
                let flushed = peer_flush || !local_flush.is_empty();
                if flushed {
                    let changes = session.sync(false)?;
                    slot.changes(&mut session, events, &mut previous, changes)?;
                }
                let pending = session.has_pending();
                let conflicts = session.conflicts().len();
                let checkpoint = session.take_checkpoint_observed();
                let progress = Round {
                    pending,
                    conflicts,
                    blocker: session.first_blocker(),
                    skipped: session.skipped_entries(),
                };
                #[cfg(feature = "service")]
                let renewal = slot.delivery.lock().unwrap().take_renewal()?;
                #[cfg(not(feature = "service"))]
                let renewal = None;
                let report =
                    renewal.is_some() || peer_flush || reported.as_ref() != Some(&progress);
                if report {
                    #[cfg(feature = "service")]
                    if !pending && conflicts == 0 {
                        let handoff = slot.delivery.lock().unwrap().handoff().map(str::to_owned);
                        if let Some(stream) = handoff {
                            session.confirm_inbox_handoff(stream)?;
                        }
                        slot.delivery.lock().unwrap().persist_offer()?;
                    }
                    let response = session.report_with_inbox(peer_flush, renewal)?;
                    #[cfg(feature = "service")]
                    {
                        let mut delivery = slot.delivery.lock().unwrap();
                        if !pending && conflicts == 0 {
                            delivery.acknowledge_offer()?;
                        }
                        delivery.accept(response)?;
                        if delivery.request_round() {
                            let _ = (&slot.notify).write_all(&[1]);
                        }
                    }
                    #[cfg(not(feature = "service"))]
                    ensure!(response.is_none(), "unexpected inbox grant");
                }
                progress.publish(
                    slot,
                    events,
                    checkpoint,
                    flushed,
                    (!once).then_some(&mut announced),
                );
                if report {
                    reported = Some(progress);
                }
                answer_flush(local_flush, slot);
                if checkpoint || report {
                    slot.watch.wake();
                }
                if once {
                    session.finish_paired()?;
                    break conflicts != 0;
                }
                SyncSession::wait_any([&session], [slot.wake.as_fd()])?;
            }
        };
        if once {
            if mode.dialer && config.history_enabled() {
                let report = slot.with_history(config, |history| {
                    history.poll(true);
                    history.status()
                })?;
                slot.status.lock().unwrap().history = Some(report);
            }
            let status = slot.status.lock().unwrap();
            slot.progress(&status);
            if events.subscribed() {
                events.emit(Event::Completed(status.snapshot(name)));
            }
        }
        Ok(conflicts)
    }
}

#[cfg(feature = "service")]
fn validate_live(config: &Config) -> Result<()> {
    if config.listen.is_none() {
        for (name, root) in &config.roots {
            ensure!(
                config.peers[root.peer()].endpoint.is_some(),
                "root {name:?} needs a peer endpoint or a listener to start sync directly"
            );
        }
    }
    Ok(())
}

impl Runtime {
    fn sync_once(&self, events: &Events) -> Result<bool> {
        let mut conflicts = false;
        for (name, root) in &self.config.roots {
            let endpoint = self.config.peers[root.peer()]
                .endpoint
                .as_deref()
                .context("--once requires a dialable peer")?;
            conflicts |= self.dial(name, endpoint, true, events)?;
        }
        Ok(conflicts)
    }
}

#[cfg(feature = "service")]
fn with_policy_watch<T>(
    path: &Path,
    runtime: &Runtime,
    sync: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let mut policy = runtime.config.source.clone();
    check_policy(path, &mut policy)?;
    thread::scope(|scope| {
        let (finished, running) = mpsc::channel::<()>();
        let watch = scope.spawn(move || -> Result<()> {
            while running.recv_timeout(CONFIG_CHECK_INTERVAL)
                == Err(mpsc::RecvTimeoutError::Timeout)
            {
                if let Err(error) = check_policy(path, &mut policy) {
                    runtime.stop();
                    return Err(error);
                }
            }
            Ok(())
        });
        let result = sync();
        drop(finished);
        watch
            .join()
            .map_err(|_| anyhow::anyhow!("config monitor panicked"))??;
        result
    })
}

#[cfg(feature = "service")]
impl Runtime {
    fn handle(&self, request: Request, client: &UnixStream) -> Reply {
        let drain = matches!(request, Request::Drain { .. });
        match request {
            Request::History { root, query } => {
                let result = self
                    .roots
                    .get(&root)
                    .context("unknown history root")
                    .and_then(|slot| {
                        let config = &self.config.roots[&root];
                        ensure!(
                            config.history_enabled(),
                            "set history = true for this root to enable history"
                        );
                        slot.with_history(config, |owner| owner.request(query))
                    });
                match result {
                    Ok(report) => Reply::History { report },
                    Err(e) => Reply::Error {
                        message: format!("{e:#}"),
                        conflicts: false,
                    },
                }
            }
            Request::Watch(query) => {
                let result = self
                    .roots
                    .get(&query.root)
                    .context("unknown watch root")
                    .and_then(|slot| {
                        if !query.status {
                            self.restore_watch(&query.root, slot)?;
                        }
                        let path = &self.config.roots[&query.root].local;
                        slot.watch
                            .read(query, path, client, &slot.status, &slot.stopped)
                    });
                result.unwrap_or_else(|e| Reply::Error {
                    message: format!("{e:#}"),
                    conflicts: false,
                })
            }
            Request::Ack { token } => self.ack_watch(&token).unwrap_or_else(|e| Reply::Error {
                message: format!("{e:#}"),
                conflicts: false,
            }),
            Request::Policy(query) => {
                let result = (|| -> Result<Reply> {
                    let slot = self.roots.get(&query.root).context("unknown policy root")?;
                    let observed = slot.peer_policy.lock().unwrap().clone();
                    let connected = slot.status.lock().unwrap().state == RootState::Connected;
                    self.config
                        .policy(&query, observed.as_ref(), connected && observed.is_some())
                })();
                result.unwrap_or_else(|e| Reply::Error {
                    message: format!("{e:#}"),
                    conflicts: false,
                })
            }
            Request::Status { root } => {
                let statuses = self
                    .roots
                    .iter()
                    .filter(|(name, _)| root.as_ref().is_none_or(|wanted| wanted == *name))
                    .map(|(name, slot)| {
                        let mut status = slot.status.lock().unwrap().clone();
                        slot.watch.inspect_work(&mut status);
                        status.inbox = slot
                            .delivery
                            .try_lock()
                            .map(|d| d.report())
                            .unwrap_or_else(|_| Some(serde_json::json!({"state":"busy"})));
                        (name.clone(), status)
                    })
                    .collect::<BTreeMap<_, _>>();
                if statuses.is_empty() {
                    Reply::Error {
                        message: "unknown root".into(),
                        conflicts: false,
                    }
                } else {
                    Reply::Status(session::service_status(statuses))
                }
            }
            Request::Flush { root } | Request::Drain { root } => {
                let targets = self
                    .roots
                    .iter()
                    .filter(|(name, _)| root.as_ref().is_none_or(|wanted| wanted == *name))
                    .map(|(name, slot)| (name, slot.flush()))
                    .collect::<Vec<_>>();
                if targets.is_empty() {
                    return Reply::Error {
                        message: "unknown root".into(),
                        conflicts: false,
                    };
                }
                let mut skipped = BTreeMap::new();
                let mut inbox = Vec::new();
                let mut checkpoints = BTreeMap::new();
                for (name, receiver) in targets {
                    let reply = match receiver {
                        Ok(Some(answer)) => {
                            Ok(answer.recv().unwrap_or_else(|_| Reply::FlushInterrupted {
                                message:
                                    "the peer disconnected before acknowledging the checkpoint"
                                        .into(),
                                admitted: true,
                            }))
                        }
                        Ok(None) => self.offline_checkpoint(name, drain, true).map(|done| {
                            if let Some(count) = done {
                                checkpoints.insert(name.clone(), count);
                                inbox.push(name.clone());
                                session::flushed(name, None)
                            } else {
                                Reply::FlushInterrupted {
                                    message: "peer is disconnected".into(),
                                    admitted: false,
                                }
                            }
                        }),
                        Err(error) => Err(error),
                    };
                    match reply {
                        Ok(Reply::Flushed { skipped: entries }) => skipped.extend(entries),
                        Ok(Reply::FlushInterrupted { message, admitted }) => {
                            return Reply::FlushInterrupted {
                                message: format!("{name}: {message}"),
                                admitted,
                            };
                        }
                        Ok(Reply::Error { message, conflicts }) => {
                            return Reply::Error {
                                message: format!("{name}: {message}"),
                                conflicts,
                            };
                        }
                        Ok(_) => {
                            return Reply::Error {
                                message: format!("{name}: invalid flush reply"),
                                conflicts: false,
                            };
                        }
                        Err(error) => {
                            return Reply::Error {
                                message: format!("{name}: {error:#}"),
                                conflicts: false,
                            };
                        }
                    }
                }
                if inbox.is_empty() {
                    Reply::Flushed { skipped }
                } else {
                    Reply::InboxBarrier {
                        inbox,
                        checkpoints,
                        final_sequence_confirmed: false,
                        drain,
                        skipped,
                    }
                }
            }
            request => self
                .handle_conflicts(request)
                .unwrap_or_else(|error| Reply::Error {
                    message: format!("{error:#}"),
                    conflicts: false,
                }),
        }
    }

    // Build and validate every replacement, including the listener, before revoking
    // any root. Existing workers retain their slot and its publication guard.
    fn reload(
        &self,
        path: &Path,
        source: &str,
        explicit: bool,
        listener: &mut Option<TcpListener>,
    ) -> Result<Arc<Self>> {
        let config = Config::parse(path, source, explicit)?;
        validate_live(&config)?;
        let next = Arc::new(Self::new(config, self.identity.clone(), Some(self))?);
        if next.config.listen != self.config.listen {
            let replacement = next.config.listen.map(TcpListener::bind).transpose()?;
            if let Some(socket) = &replacement {
                socket.set_nonblocking(true)?;
            }
            *listener = replacement;
        }
        // Incomplete handshakes must not authorize against the old peer list.
        if self.config.peers != next.config.peers || self.config.listen != next.config.listen {
            self.stopped.store(true, Ordering::Release);
        }
        for (name, slot) in &self.roots {
            if !next.reuses(name, slot) {
                slot.stop();
            }
        }
        Ok(next)
    }

    fn reuses(&self, name: &str, slot: &Arc<Slot>) -> bool {
        self.roots.get(name).is_some_and(|s| Arc::ptr_eq(s, slot))
    }

    fn start<'scope>(
        self: &Arc<Self>,
        scope: &'scope thread::Scope<'scope, '_>,
        events: &Arc<Events>,
        previous: Option<&Runtime>,
        history: &'scope service::HistoryWorkers,
    ) {
        for (name, root) in &self.config.roots {
            if previous.is_some_and(|old| old.reuses(name, &self.roots[name])) {
                continue;
            }
            if root.history_enabled() {
                history.schedule(scope, self.roots[name].clone(), root.clone());
            }
            if self.config.peers[root.peer()].endpoint.is_none() {
                continue;
            }
            let runtime = self.clone();
            let events = events.clone();
            let key = name.clone();
            let mut replacing = previous.is_some();
            scope.spawn(move || {
                let name = &key;
                let root = &runtime.config.roots[name];
                let slot = &runtime.roots[name];
                let endpoint = runtime.config.peers[root.peer()]
                    .endpoint
                    .as_deref()
                    .unwrap();
                let mut error = String::new();
                // Prefer the smaller identity's dial without making its route mandatory.
                if !replacing
                    && runtime.config.listen.is_some()
                    && runtime.identity.public() > runtime.config.peers[root.peer()].key()
                {
                    thread::sleep(RETRY);
                }
                while !runtime.draining.load(Ordering::Relaxed)
                    && !slot.stopped.load(Ordering::Relaxed)
                {
                    let dial = || runtime.dial(name, endpoint, false, &events);
                    if !slot.active()
                        && let Err(cause) = if std::mem::take(&mut replacing) {
                            Self::retry_busy(dial)
                        } else {
                            dial()
                        }
                    {
                        let message = format!("{cause:#}");
                        if error != message && !slot.stopped.load(Ordering::Relaxed) {
                            eprintln!("fileroach: {name}: {message}");
                            let mut status = runtime.roots[name].status.lock().unwrap();
                            status.detail = Some(message.clone());
                            runtime.roots[name].watch.wake();
                            error = message;
                        }
                    }
                    thread::sleep(RETRY);
                }
            });
        }
    }
}

#[cfg(feature = "service")]
fn sync_live(service: service::SyncService, mut runtime: Arc<Runtime>) -> Result<()> {
    let path = &service.path;
    let events = &service.events;
    let mut listener = runtime.config.listen.map(TcpListener::bind).transpose()?;
    // Once we announce the listener, history requests must reach this owner
    // instead of racing startup by opening the workspace in offline mode.
    let control = Control::bind(path)?;
    if let Some(listener) = &listener {
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        events.emit(Event::Listening {
            address,
            public_key: runtime.identity.public(),
        });
    }
    let history = service::HistoryWorkers::default();
    thread::scope(|scope| -> Result<()> {
        runtime.start(scope, events, None, &history);
        let mut checked = Instant::now();
        let mut inbox_poll = None;
        let inbox_jobs = Arc::new(AtomicUsize::new(0));
        let mut seen = runtime.config.source.clone();
        let listener_result = loop {
            if checked.elapsed() >= CONFIG_CHECK_INTERVAL
                && !runtime.draining.load(Ordering::Acquire)
            {
                checked = Instant::now();
                let source = match read_config(path) {
                    Ok(source) => source,
                    Err(error) => break Err(error.context("sync config is unavailable")),
                };
                if source != seen {
                    seen = source;
                    match runtime.reload(path, &seen, service.explicit, &mut listener) {
                        Err(error) => eprintln!(
                            "fileroach: reload rejected, keeping previous config: {error:#}"
                        ),
                        Ok(next) => {
                            let affected = runtime
                                .roots
                                .iter()
                                .filter(|(name, slot)| !next.reuses(name, slot))
                                .map(|(name, _)| name.clone())
                                .chain(
                                    next.roots
                                        .keys()
                                        .filter(|name| !runtime.roots.contains_key(*name))
                                        .cloned(),
                                )
                                .collect::<Vec<_>>();
                            let address = listener.as_ref().and_then(|l| l.local_addr().ok());
                            events.emit(Event::ConfigReloaded {
                                address,
                                affected_roots: affected,
                            });
                            service.attach_roots(&next);
                            next.start(scope, events, Some(&runtime), &history);
                            history.wake();
                            runtime = next;
                        }
                    }
                }
            }
            if runtime.draining.load(Ordering::Relaxed) {
                break runtime.flush_for_shutdown();
            }
            // Bound background HTTP and checkpoint memory across all roots.
            if inbox_poll.is_none_or(|t: Instant| t.elapsed() >= RETRY) {
                inbox_poll = Some(Instant::now());
                for (name, slot) in &runtime.roots {
                    if inbox_jobs.load(Ordering::Acquire) >= 4 {
                        break;
                    }
                    if !runtime.inbox_due(name) || slot.inbox_busy.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    let count = inbox_jobs.clone();
                    count.fetch_add(1, Ordering::Relaxed);
                    let job = runtime.clone();
                    let root = name.clone();
                    scope.spawn(move || {
                        job.inbox_tick(&root);
                        job.roots[&root].inbox_busy.store(false, Ordering::Release);
                        count.fetch_sub(1, Ordering::Release);
                    });
                }
            }
            let mut accepted = false;
            if let Some(listener) = &listener {
                match listener.accept() {
                    Ok((socket, _))
                        if runtime.handshakes.load(Ordering::Relaxed) < MAX_HANDSHAKES =>
                    {
                        accepted = true;
                        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
                        runtime.handshakes.fetch_add(1, Ordering::Relaxed);
                        let runtime = Arc::clone(&runtime);
                        let events = Arc::clone(events);
                        scope.spawn(move || {
                            let result = runtime.negotiate_inbound(socket, deadline);
                            runtime.handshakes.fetch_sub(1, Ordering::Relaxed);
                            let result = result.and_then(|(name, channel, offer, _carrier)| {
                                runtime.serve_peer(&name, channel, offer, &events)
                            });
                            if let Err(error) = result
                                && !runtime.stopped.load(Ordering::Relaxed)
                            {
                                eprintln!("fileroach: inbound session: {error:#}");
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => break Err(error.into()),
                }
            }
            let current = runtime.clone();
            control.handle(&move |request, client| current.handle(request, client));
            if !accepted {
                thread::sleep(Duration::from_millis(10));
            }
        };
        runtime.stop();
        history.wake();
        listener_result
    })
}
