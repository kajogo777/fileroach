use crate::{
    control::{Control, Reply, Request, RootState, RootStatus},
    events::Events,
    identity::{Identity, PublicKey},
    network,
    secure::{Channel, Socket},
    session, transport,
};
use anyhow::{Context, Result, bail, ensure};
use fileroach::{
    Direction, PairedControl, PairedScope, PairedWorkspace, Peer, RecoveryState, ReplicaState,
    SyncSession, serve_paired, validate_ignores,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const RETRY: Duration = Duration::from_secs(1);
const MAX_HANDSHAKES: usize = 16;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    listen: Option<SocketAddr>,
    #[serde(default)]
    ignore: Vec<String>,
    peers: BTreeMap<String, Target>,
    roots: BTreeMap<String, Root>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Target {
    endpoint: Option<String>,
    public_key: String,
}

impl Target {
    fn key(&self) -> PublicKey {
        parse_key(&self.public_key).expect("validated peer public key")
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Root {
    local: PathBuf,
    peer: String,
    remote: Option<String>,
    #[serde(default)]
    direction: Direction,
    #[serde(default)]
    ignore: Vec<String>,
}

impl Root {
    fn remote<'a>(&'a self, name: &'a str) -> &'a str {
        self.remote.as_deref().unwrap_or(name)
    }
}

impl Config {
    pub fn load(path: &Path, explicit: bool) -> Result<Option<Self>> {
        let contents = fs::read_to_string(path)?;
        let value: toml::Value = toml::from_str(&contents)?;
        if value.get("peers").is_none() && value.get("listen").is_none() {
            return Ok(None);
        }
        let mut config: Self = value.try_into()?;
        ensure!(
            (1..=64).contains(&config.roots.len()),
            "configure between 1 and 64 roots"
        );
        validate_ignores(&config.ignore)?;
        let parent = path.parent().context("config needs a parent directory")?;
        let mut keys = std::collections::BTreeSet::new();
        for (name, peer) in &config.peers {
            ensure!(valid_name(name), "invalid peer name {name:?}");
            ensure!(
                keys.insert(parse_key(&peer.public_key)?),
                "peer identities must be unique"
            );
            if let Some(address) = &peer.endpoint {
                if let Some(ssh) = address.strip_prefix("ssh://") {
                    transport::ssh_forward_target(ssh)?;
                } else if address.starts_with("https://") {
                    network::validate_peer_websocket(address)?;
                } else {
                    address_of(address)?;
                }
            }
        }
        let mut used: Vec<PathBuf> = Vec::new();
        let mut mappings = std::collections::BTreeSet::new();
        for (name, root) in &mut config.roots {
            ensure!(
                valid_name(name) && valid_name(root.remote(name)),
                "invalid root name"
            );
            let peer = config
                .peers
                .get(&root.peer)
                .with_context(|| format!("unknown peer {:?}", root.peer))?;
            ensure!(
                peer.endpoint.is_some() || config.listen.is_some(),
                "root {name:?} needs a peer endpoint or a listener"
            );
            ensure!(
                mappings.insert((root.peer.clone(), root.remote(name).to_owned())),
                "remote root is mapped more than once"
            );
            root.local = parent.join(&root.local).canonicalize()?;
            ensure!(
                root.local.is_dir(),
                "local root {name:?} is not a directory"
            );
            ensure!(
                explicit || root.local.starts_with(parent),
                "select the config explicitly to authorize root {name:?}"
            );
            ensure!(
                used.iter()
                    .all(|path| !path.starts_with(&root.local) && !root.local.starts_with(path)),
                "local roots overlap"
            );
            used.push(root.local.clone());
            root.ignore.extend(config.ignore.iter().cloned());
            // A configuration discovered inside a workspace must not travel with it.
            root.ignore.push("fileroach.toml".into());
            if path.starts_with(&root.local) {
                let filename = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .context("config inside a root needs a UTF-8 filename")?;
                root.ignore.push(globset::escape(filename));
            }
            validate_ignores(&root.ignore)?;
        }
        Ok(Some(config))
    }

    pub fn status(&self, selected: Option<&str>) -> Result<Reply> {
        let roots = self
            .roots
            .iter()
            .filter(|(name, _)| selected.is_none_or(|wanted| wanted == *name))
            .map(|(name, root)| (name.clone(), self.status_for(root, RootState::Inactive)))
            .collect::<BTreeMap<_, _>>();
        ensure!(!roots.is_empty(), "unknown root");
        Ok(session::status_reply(roots))
    }

    pub fn select(&mut self, selected: Option<&str>) -> Result<()> {
        self.roots
            .retain(|name, _| selected.is_none_or(|wanted| wanted == name));
        ensure!(!self.roots.is_empty(), "unknown root");
        self.peers
            .retain(|name, _| self.roots.values().any(|root| root.peer == *name));
        Ok(())
    }

    fn status_for(&self, root: &Root, state: RootState) -> RootStatus {
        let endpoint = self.peers[&root.peer]
            .endpoint
            .as_ref()
            .unwrap_or(&root.peer);
        RootStatus {
            local: root.local.clone(),
            remote_endpoint: endpoint.clone(),
            state,
            conflicts: 0,
            pending: false,
            detail: None,
        }
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains([':', '/', '\\'])
        && !name.chars().any(char::is_control)
}

fn parse_key(key: &str) -> Result<PublicKey> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(key, &mut bytes).context("invalid public peer key")?;
    ensure!(bytes != [0; 32], "invalid public peer key");
    Ok(bytes)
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
    ignore: Vec<String>,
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
        ignore: Vec<String>,
    },
    Denied,
}

struct Slot {
    socket: Mutex<Option<Socket>>,
    status: Mutex<RootStatus>,
    wake: UnixStream,
    notify: UnixStream,
    request: mpsc::SyncSender<mpsc::Sender<Reply>>,
    requests: Mutex<mpsc::Receiver<mpsc::Sender<Reply>>>,
}

impl Slot {
    fn new(status: RootStatus) -> Result<Self> {
        let (wake, notify) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        notify.set_nonblocking(true)?;
        let (request, requests) = mpsc::sync_channel(4);
        Ok(Self {
            socket: Mutex::new(None),
            status: Mutex::new(status),
            wake,
            notify,
            request,
            requests: Mutex::new(requests),
        })
    }

    fn flush(&self) -> Result<mpsc::Receiver<Reply>> {
        let status = self.status.lock().unwrap();
        ensure!(status.state == RootState::Connected, "peer is disconnected");
        let (answer, receiver) = mpsc::channel();
        self.request
            .try_send(answer)
            .map_err(|_| anyhow::anyhow!("root control queue is busy"))?;
        let _ = (&self.notify).write_all(&[1]);
        Ok(receiver)
    }

    fn drain_wake(&self) {
        let mut bytes = [0; 64];
        while matches!((&self.wake).read(&mut bytes), Ok(n) if n > 0) {}
    }

    fn requests(&self) -> Vec<mpsc::Sender<Reply>> {
        self.requests.lock().unwrap().try_iter().collect()
    }

    fn reserve(&self, socket: &Socket) -> Result<Lease<'_>> {
        let mut active = self.socket.lock().unwrap();
        ensure!(active.is_none(), "workspace pair already has a session");
        *active = Some(socket.try_clone()?);
        Ok(Lease(self))
    }

    fn active(&self) -> bool {
        self.socket.lock().unwrap().is_some()
    }
}

struct Lease<'a>(&'a Slot);

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut active = self.0.socket.lock().unwrap();
        let mut status = self.0.status.lock().unwrap();
        status.state = RootState::Reconnecting;
        status.pending = false;
        drop(self.0.requests());
        if let Some(socket) = active.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
}

struct ControlBridge<'a> {
    slot: &'a Slot,
    name: &'a str,
    events: &'a Events,
    once: bool,
    announced: bool,
    waiting: Vec<mpsc::Sender<Reply>>,
}

impl PairedControl for ControlBridge<'_> {
    fn wakeup(&self) -> BorrowedFd<'_> {
        self.slot.wake.as_fd()
    }

    fn take_flush(&mut self) -> bool {
        self.slot.drain_wake();
        if !self.waiting.is_empty() {
            return false;
        }
        self.waiting = self.slot.requests();
        !self.waiting.is_empty()
    }

    fn progress(&mut self, pending: bool, conflicts: usize, flushed: bool) -> Result<()> {
        let mut status = self.slot.status.lock().unwrap();
        status.pending = pending;
        status.conflicts = conflicts;
        status.detail = None;
        drop(status);
        if flushed {
            answer_flush(self.waiting.drain(..), conflicts);
        }
        announce(
            self.name,
            self.events,
            self.once,
            &mut self.announced,
            pending,
            conflicts,
        )
    }
}

fn answer_flush(answers: impl IntoIterator<Item = mpsc::Sender<Reply>>, conflicts: usize) {
    for answer in answers {
        let reply = if conflicts == 0 {
            Reply::Flushed
        } else {
            Reply::Error {
                message: format!("{conflicts} unresolved conflicts"),
                conflicts: true,
            }
        };
        let _ = answer.send(reply);
    }
}

fn announce(
    name: &str,
    events: &Events,
    once: bool,
    announced: &mut bool,
    pending: bool,
    conflicts: usize,
) -> Result<()> {
    if !*announced && !pending && !once {
        if events.json {
            events.write(
                serde_json::json!({"type":"root_ready", "root":name, "conflicts":conflicts}),
            )?;
        } else {
            println!("{name}  Connected. Watching for changes.");
        }
        *announced = true;
    }
    Ok(())
}

struct Runtime {
    config: Config,
    identity: Identity,
    roots: BTreeMap<String, Slot>,
    stopped: AtomicBool,
    handshakes: AtomicUsize,
}

impl Runtime {
    fn new(config: Config) -> Result<Self> {
        let identity =
            if std::env::var_os("FILEROACH_EPHEMERAL_PEER").as_deref() == Some("1".as_ref()) {
                Identity::generate()?
            } else {
                Identity::load()?
            };
        ensure!(
            config
                .peers
                .values()
                .all(|peer| peer.key() != identity.public()),
            "a peer key equals the local identity"
        );
        let roots = config
            .roots
            .iter()
            .map(|(name, root)| {
                Ok((
                    name.clone(),
                    Slot::new(config.status_for(root, RootState::Connecting))?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        Ok(Self {
            config,
            identity,
            roots,
            stopped: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
        })
    }

    fn negotiate_inbound(
        &self,
        socket: TcpStream,
    ) -> Result<(String, Channel, Offer, Option<network::PeerWebSocket>)> {
        socket.set_nonblocking(false)?;
        socket.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut beginning = [0];
        ensure!(
            socket.peek(&mut beginning)? == 1,
            "peer closed before its handshake"
        );
        let (socket, carrier) = if beginning == *b"G" {
            let (stream, carrier) = network::peer_websocket_accept(socket)?;
            (Socket::Pipe(stream), Some(carrier))
        } else {
            (Socket::Tcp(socket), None)
        };
        let mut channel = Channel::accept(socket, &self.identity, |key| {
            self.config.peers.values().any(|peer| peer.key() == *key)
        })?;
        let offer: Offer = channel.receive()?;
        let allowed = self.config.roots.get(&offer.target).filter(|root| {
            self.config.peers[&root.peer].key() == channel.remote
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
        Ok((offer.target.clone(), channel, offer, carrier))
    }

    fn dial(&self, name: &str, endpoint: &str, once: bool, events: &Events) -> Result<bool> {
        let root = &self.config.roots[name];
        let peer = &self.config.peers[&root.peer];
        let _forward;
        let _websocket;
        let socket = if let Some(ssh) = endpoint.strip_prefix("ssh://") {
            let (link, guard) = transport::forward_ssh(ssh)?;
            _forward = guard;
            Socket::Pipe(link)
        } else if endpoint.starts_with("https://") {
            let (link, guard) = network::peer_websocket_dial(endpoint)?;
            _websocket = guard;
            Socket::Pipe(link)
        } else {
            Socket::Tcp(
                address_of(endpoint)?
                    .to_socket_addrs()?
                    .find_map(|address| {
                        TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()
                    })
                    .context("configured peer is unreachable")?,
            )
        };
        let mut channel = Channel::dial(socket, &self.identity, &peer.key())?;
        let offer = Offer {
            source: name.into(),
            target: root.remote(name).into(),
            direction: root.direction,
            ignore: root.ignore.clone(),
            once,
        };
        let answer: Answer = channel.exchange(&offer)?;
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
        remote_ignore: Vec<String>,
        mode: SessionMode,
        events: &Events,
    ) -> Result<bool> {
        let config = &self.config.roots[name];
        let slot = &self.roots[name];
        let direction = config
            .direction
            .shared(remote_direction)
            .context("both directions are blocked by root policy")?;
        let mut ignore = config.ignore.clone();
        ignore.extend(remote_ignore);
        ignore.sort_unstable();
        ignore.dedup();
        // Keep admission order stable when both sides dial at once.
        let admits = self.identity.public() < channel.remote;
        let _lease = if admits {
            let lease = slot.reserve(channel.socket());
            channel.send(&lease.is_ok())?;
            let lease = lease?;
            ensure!(
                channel.receive::<bool>()?,
                "remote root already has a session"
            );
            lease
        } else {
            ensure!(
                channel.receive::<bool>()?,
                "remote root already has a session"
            );
            let lease = slot.reserve(channel.socket());
            channel.send(&lease.is_ok())?;
            lease?
        };
        let workspace = PairedWorkspace::open(&config.local, &ignore)?;
        let remote_replica: ReplicaState = channel.exchange(&workspace.state()?)?;
        let local_recovery = workspace.recovery(&remote_replica, &ignore)?;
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
        if !coordinator {
            let mut status = slot.status.lock().unwrap();
            status.state = RootState::Connected;
            status.pending = true;
            status.detail = Some("reconciliation is running on the other peer".into());
            drop(status);
            let mut bridge = ControlBridge {
                slot,
                name,
                events,
                once,
                announced: false,
                waiting: Vec::new(),
            };
            return serve_paired(
                workspace,
                channel.reader,
                channel.writer,
                PairedScope {
                    ignore: &ignore,
                    direction,
                    once,
                    control: &mut bridge,
                },
            );
        }
        let mut session = SyncSession::resume_paired(
            workspace,
            Peer::new(channel.reader, channel.writer),
            &ignore,
            direction,
        )?;
        session.capture_small_files(events.capture);
        let (mut previous, mut announced, mut reported) = (Vec::new(), false, None);
        loop {
            let changes = if once {
                session.sync(false)?
            } else {
                session.sync_live()?
            };
            session::emit_changes(name, &changes, &previous, events, false)?;
            previous = changes
                .into_iter()
                .filter(|change| change.action == fileroach::Action::Conflict)
                .collect();
            slot.drain_wake();
            let local_flush = slot.requests();
            let peer_flush = session.take_peer_flush();
            let flushed = peer_flush || !local_flush.is_empty();
            if flushed {
                let changes = session.sync(false)?;
                session::emit_changes(name, &changes, &previous, events, false)?;
                previous = changes
                    .into_iter()
                    .filter(|change| change.action == fileroach::Action::Conflict)
                    .collect();
            }
            let pending = session.has_pending();
            let conflicts = session.conflicts().len();
            {
                let mut status = slot.status.lock().unwrap();
                status.state = RootState::Connected;
                status.pending = pending;
                status.conflicts = conflicts;
                status.detail = None;
            }
            if peer_flush || (!pending && reported != Some(conflicts)) {
                session.report_peer_progress(peer_flush)?;
                reported = Some(conflicts);
            }
            answer_flush(local_flush, conflicts);
            announce(name, events, once, &mut announced, pending, conflicts)?;
            if once {
                session.finish_paired()?;
                return Ok(conflicts != 0);
            }
            if self.stopped.load(Ordering::Relaxed) {
                return Ok(conflicts != 0);
            }
            SyncSession::wait_any([&session], [slot.wake.as_fd()])?;
        }
    }
}

pub fn sync(path: &Path, config: Config, events: Events, once: bool) -> Result<bool> {
    let runtime = Arc::new(Runtime::new(config)?);
    if once {
        let mut conflicts = false;
        for (name, root) in &runtime.config.roots {
            let endpoint = runtime.config.peers[&root.peer]
                .endpoint
                .as_deref()
                .context("--once requires a dialable peer")?;
            conflicts |= runtime.dial(name, endpoint, true, &events)?;
        }
        return Ok(conflicts);
    }

    let listener = runtime.config.listen.map(TcpListener::bind).transpose()?;
    if let Some(listener) = &listener {
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        if events.json {
            events.write(serde_json::json!({"type":"listening", "address":address,
                "public_key":hex::encode(runtime.identity.public())}))?;
        } else {
            println!("Listening on {address}");
        }
    }
    let control = Control::bind(path)?;
    let stop = Arc::clone(&runtime);
    ctrlc::set_handler(move || stop.stopped.store(true, Ordering::Relaxed))?;
    let events = Arc::new(events);
    thread::scope(|scope| -> Result<()> {
        for (name, root) in &runtime.config.roots {
            let Some(endpoint) = runtime.config.peers[&root.peer].endpoint.as_deref() else {
                continue;
            };
            let runtime = &*runtime;
            let events = &*events;
            scope.spawn(move || {
                let mut error = String::new();
                // Prefer the smaller identity's dial without making its route mandatory.
                if runtime.identity.public() > runtime.config.peers[&root.peer].key() {
                    thread::sleep(RETRY);
                }
                while !runtime.stopped.load(Ordering::Relaxed) {
                    if !runtime.roots[name].active()
                        && let Err(cause) = runtime.dial(name, endpoint, false, events)
                    {
                        let message = format!("{cause:#}");
                        if error != message && !runtime.stopped.load(Ordering::Relaxed) {
                            eprintln!("fileroach: {name}: {message}");
                            let mut status = runtime.roots[name].status.lock().unwrap();
                            status.detail = Some(message.clone());
                            error = message;
                        }
                    }
                    thread::sleep(RETRY);
                }
            });
        }
        let serve_control = Arc::clone(&runtime);
        let handler = move |request| match request {
            Request::Status { root } => {
                let statuses = serve_control
                    .roots
                    .iter()
                    .filter(|(name, _)| root.as_ref().is_none_or(|wanted| wanted == *name))
                    .map(|(name, slot)| (name.clone(), slot.status.lock().unwrap().clone()))
                    .collect::<BTreeMap<_, _>>();
                if statuses.is_empty() {
                    Reply::Error {
                        message: "unknown root".into(),
                        conflicts: false,
                    }
                } else {
                    session::status_reply(statuses)
                }
            }
            Request::Flush { root } => {
                let targets = serve_control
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
                for (name, receiver) in targets {
                    match receiver.and_then(|answer| Ok(answer.recv()?)) {
                        Ok(Reply::Flushed) => {}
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
                                message: format!("{name}: {error}"),
                                conflicts: false,
                            };
                        }
                    }
                }
                Reply::Flushed
            }
            _ => Reply::Error {
                message: "this command is not yet available for native peer sessions".into(),
                conflicts: false,
            },
        };
        let listener_result = loop {
            if runtime.stopped.load(Ordering::Relaxed) {
                break Ok(());
            }
            if let Some(listener) = &listener {
                match listener.accept() {
                    Ok((socket, _))
                        if runtime.handshakes.load(Ordering::Relaxed) < MAX_HANDSHAKES =>
                    {
                        runtime.handshakes.fetch_add(1, Ordering::Relaxed);
                        let runtime = Arc::clone(&runtime);
                        let events = Arc::clone(&events);
                        scope.spawn(move || {
                            let result = runtime.negotiate_inbound(socket);
                            runtime.handshakes.fetch_sub(1, Ordering::Relaxed);
                            let result = result.and_then(|(name, channel, offer, _carrier)| {
                                runtime.session(
                                    &name,
                                    channel,
                                    offer.direction,
                                    offer.ignore,
                                    SessionMode {
                                        dialer: false,
                                        once: offer.once,
                                    },
                                    &events,
                                )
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
            control.handle(&handler);
            thread::sleep(Duration::from_millis(10));
        };
        runtime.stopped.store(true, Ordering::Relaxed);
        for slot in runtime.roots.values() {
            if let Some(socket) = slot.socket.lock().unwrap().as_ref() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
        listener_result
    })?;
    Ok(false)
}
