use crate::{
    control::{Control, Reply, Request, RootState, RootStatus},
    events::Events,
    identity::{Identity, PublicKey},
    secure::Channel,
    session,
};
use anyhow::{Context, Result, bail, ensure};
use fileroach::{Direction, Peer, SyncSession, serve_paired, validate_ignores};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs, io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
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
                address_of(address)?;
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

#[derive(Deserialize, Serialize)]
enum Answer {
    Permitted {
        direction: Direction,
        ignore: Vec<String>,
    },
    Denied,
}

struct Slot {
    socket: Mutex<Option<TcpStream>>,
    status: Mutex<RootStatus>,
}

impl Slot {
    fn reserve(&self, socket: &TcpStream) -> Result<Lease<'_>> {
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
        if let Some(socket) = active.take() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }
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
        let identity = Identity::load()?;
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
                (
                    name.clone(),
                    Slot {
                        socket: Mutex::new(None),
                        status: Mutex::new(config.status_for(root, RootState::Connecting)),
                    },
                )
            })
            .collect();
        Ok(Self {
            config,
            identity,
            roots,
            stopped: AtomicBool::new(false),
            handshakes: AtomicUsize::new(0),
        })
    }

    fn negotiate_inbound(&self, socket: TcpStream) -> Result<(String, Channel, Offer)> {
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
        Ok((offer.target.clone(), channel, offer))
    }

    fn dial(&self, name: &str, endpoint: &str, once: bool, events: &Events) -> Result<bool> {
        let root = &self.config.roots[name];
        let peer = &self.config.peers[&root.peer];
        let mut socket = None;
        for address in address_of(endpoint)?.to_socket_addrs()? {
            if let Ok(available) = TcpStream::connect_timeout(&address, Duration::from_secs(2)) {
                socket = Some(available);
                break;
            }
        }
        let socket = socket.context("configured peer is unreachable")?;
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
        self.session(name, channel, direction, ignore, once, events)
    }

    fn session(
        &self,
        name: &str,
        mut channel: Channel,
        remote_direction: Direction,
        remote_ignore: Vec<String>,
        once: bool,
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
        // Session admission is owned by the same peer in both dial directions.
        let coordinator = self.identity.public() < channel.remote;
        let _lease = if coordinator {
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
        channel.finish_setup()?;
        if !coordinator {
            let mut status = slot.status.lock().unwrap();
            status.state = RootState::Connected;
            status.pending = true;
            status.detail = Some("reconciliation is running on the other peer".into());
            drop(status);
            return serve_paired(
                &config.local,
                channel.reader,
                channel.writer,
                &ignore,
                direction,
                once,
            );
        }
        let mut session = SyncSession::new(
            &config.local,
            Peer::new(channel.reader, channel.writer),
            &ignore,
            direction,
        )?;
        session.capture_small_files(events.capture);
        let (mut previous, mut announced) = (Vec::new(), false);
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
            let pending = session.has_pending();
            let conflicts = session.conflicts().len();
            {
                let mut status = slot.status.lock().unwrap();
                status.state = RootState::Connected;
                status.pending = pending;
                status.conflicts = conflicts;
                status.detail = None;
            }
            if !announced && !pending && !once {
                if events.json {
                    events.write(serde_json::json!({"type":"root_ready", "root":name, "conflicts":conflicts}))?;
                } else {
                    println!("{name}  Connected. Watching for changes.");
                }
                announced = true;
            }
            if once {
                session.finish_paired()?;
                return Ok(conflicts != 0);
            }
            if self.stopped.load(Ordering::Relaxed) {
                return Ok(conflicts != 0);
            }
            SyncSession::wait_any([&session], [])?;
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
            events.write(serde_json::json!({"type":"listening", "address":address}))?;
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
            _ => Reply::Error {
                message: "this command is not yet available for native peer sessions".into(),
                conflicts: false,
            },
        };
        while !runtime.stopped.load(Ordering::Relaxed) {
            if let Some(listener) = &listener {
                match listener.accept() {
                    Ok((socket, _))
                        if runtime.handshakes.load(Ordering::Relaxed) < MAX_HANDSHAKES =>
                    {
                        runtime.handshakes.fetch_add(1, Ordering::Relaxed);
                        let runtime = Arc::clone(&runtime);
                        let events = Arc::clone(&events);
                        thread::spawn(move || {
                            let result = runtime.negotiate_inbound(socket);
                            runtime.handshakes.fetch_sub(1, Ordering::Relaxed);
                            let result = result.and_then(|(name, channel, offer)| {
                                runtime.session(
                                    &name,
                                    channel,
                                    offer.direction,
                                    offer.ignore,
                                    offer.once,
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
                    Err(error) => return Err(error.into()),
                }
            }
            control.handle(&handler);
            thread::sleep(Duration::from_millis(10));
        }
        for slot in runtime.roots.values() {
            if let Some(socket) = slot.socket.lock().unwrap().as_ref() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
        Ok(())
    })?;
    Ok(false)
}
