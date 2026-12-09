use crate::{
    conflict_cli::{self, Conflicts},
    control::{Choice, ConflictKey, Control, Reply, Request, RootState, RootStatus, Side},
    events::Events,
    settings::{EffectiveSettings, Root},
    transport::{self, Process},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use fileroach::{Action, Change, ConflictResolution, MAX_CONFLICT_CONTENT, Peer, SyncSession};
use std::{
    collections::BTreeMap,
    io::{self, BufReader, BufWriter, Read, Write},
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
    process::{ChildStdin, ChildStdout},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

type Session = SyncSession<BufReader<ChildStdout>, BufWriter<ChildStdin>>;
type Work = (Request, SyncSender<Reply>);

pub fn reconcile_once(
    settings: &EffectiveSettings,
    events: &Events,
    preview: bool,
) -> Result<bool> {
    let (mut changes, mut conflicts) = (0, 0);
    let mut errors = Vec::new();
    thread::scope(|scope| {
        let workers = settings
            .roots
            .iter()
            .map(|(name, root)| {
                (
                    name,
                    scope.spawn(move || -> Result<(usize, usize)> {
                        let (mut session, mut connection) =
                            connect(root, &Process::default(), events)?;
                        let round = session.sync(preview)?;
                        emit_changes(name, &round, &[], events, preview)?;
                        let conflicts = session.conflicts().len();
                        drop(session);
                        connection.finish()?;
                        Ok((round.len(), conflicts))
                    }),
                )
            })
            .collect::<Vec<_>>();
        for (name, worker) in workers {
            match worker
                .join()
                .unwrap_or_else(|_| Err(anyhow!("root worker failed")))
            {
                Ok((count, unresolved)) => {
                    changes += count;
                    conflicts += unresolved;
                }
                Err(error) => errors.push(format!("{name}: {error:#}")),
            }
        }
    });
    ensure!(errors.is_empty(), "{}", errors.join("\n"));
    if !events.json {
        if preview && changes == 0 {
            println!("No changes to apply.");
        } else if !preview && conflicts == 0 {
            println!("Selected roots synchronized.");
        } else if !preview {
            println!(
                "{conflicts} unresolved conflicts. Run fileroach sync and then fileroach conflict list."
            );
        }
    }
    Ok(conflicts != 0)
}

fn connect(
    root: &Root,
    process: &Process,
    events: &Events,
) -> Result<(Session, transport::Connection)> {
    let mut connection = transport::connect(
        &root.remote_endpoint,
        root.token_env.as_deref(),
        &root.config_dir,
        process,
    )?;
    let (reader, writer) = connection.pipes()?;
    let peer = Peer::new(BufReader::new(reader), BufWriter::new(writer));
    let mut session = SyncSession::new_root(
        &root.local,
        peer,
        root.remote_child(),
        &root.ignore,
        root.direction,
    )?;
    session.capture_small_files(events.capture);
    Ok((session, connection))
}

struct Client {
    status: Mutex<RootStatus>,
    sender: SyncSender<Work>,
    wake: UnixStream,
    process: Process,
}

impl Client {
    fn wake(&self) {
        let _ = (&self.wake).write(&[1]);
    }

    fn request(&self, request: Request) -> Result<Receiver<Reply>> {
        let status = self.status.lock().unwrap();
        ensure!(
            status.state == RootState::Connected,
            "remote is disconnected"
        );
        let (sender, receiver) = mpsc::sync_channel(1);
        self.sender
            .try_send((request, sender))
            .map_err(|_| anyhow!("root control queue is busy"))?;
        drop(status);
        self.wake();
        Ok(receiver)
    }
}

struct Hub {
    roots: BTreeMap<String, Client>,
    stopped: AtomicBool,
    ready: AtomicBool,
}

impl Hub {
    fn selected(&self, name: Option<&str>) -> Result<Vec<(&String, &Client)>> {
        if let Some(name) = name {
            Ok(vec![self.roots.get_key_value(name).with_context(|| {
                format!("root {name:?} is not active in this session")
            })?])
        } else {
            Ok(self.roots.iter().collect())
        }
    }

    fn request(&self, name: &str, request: Request) -> Result<Reply> {
        let (_, client) = self.selected(Some(name))?[0];
        client
            .request(request)?
            .recv()
            .context("root stopped before replying")
    }

    fn handle(&self, request: Request) -> Result<Reply> {
        ensure!(!self.stopped.load(Ordering::Relaxed), "session is stopping");
        match request {
            Request::Status { root } => Ok(status_reply(
                self.selected(root.as_deref())?
                    .into_iter()
                    .map(|(name, client)| (name.clone(), client.status.lock().unwrap().clone()))
                    .collect(),
            )),
            Request::Flush { root } => self.flush(root.as_deref()),
            Request::Diff { root } => self.diff(root.as_deref()),
            Request::Conflicts {
                only: Some(ref key),
                ..
            } => self.request(&key.root.clone(), request),
            Request::Conflicts { only: None, after } => self.conflicts(after),
            Request::ShowConflict { ref key, .. } | Request::ResolveChecked { ref key, .. } => {
                self.request(&key.root.clone(), request)
            }
        }
    }

    fn flush(&self, root: Option<&str>) -> Result<Reply> {
        let requests: Vec<_> = self
            .selected(root)?
            .into_iter()
            .map(|(name, client)| (name, client.request(Request::Flush { root: None })))
            .collect();
        let (mut disconnected, mut failed, mut conflicts) = (Vec::new(), Vec::new(), Vec::new());
        for (name, receiver) in requests {
            match receiver.and_then(|reply| Ok(reply.recv()?)) {
                Ok(Reply::Flushed) => {}
                Ok(Reply::Error {
                    message,
                    conflicts: true,
                }) => conflicts.push(format!("{name}: {message}")),
                Ok(Reply::Error { message, .. }) => failed.push(format!("{name}: {message}")),
                Ok(_) => failed.push(format!("{name}: invalid flush reply")),
                Err(error) => disconnected.push(format!("{name}: {error}")),
            }
        }
        disconnected.append(&mut failed);
        if !disconnected.is_empty() {
            disconnected.append(&mut conflicts);
            bail!("{}", disconnected.join("\n"));
        }
        if conflicts.is_empty() {
            Ok(Reply::Flushed)
        } else {
            Ok(Reply::Error {
                message: conflicts.join("\n"),
                conflicts: true,
            })
        }
    }

    fn diff(&self, root: Option<&str>) -> Result<Reply> {
        let (mut conflicts, mut unavailable, mut truncated) = (Vec::new(), Vec::new(), false);
        for (name, client) in self.selected(root)? {
            if client.status.lock().unwrap().state != RootState::Connected {
                unavailable.push(name.clone());
                continue;
            }
            let Reply::Diff {
                conflicts: items,
                truncated: more,
                ..
            } = self.request(name, Request::Diff { root: None })?
            else {
                bail!("invalid diff reply");
            };
            let limit = 128usize.saturating_sub(conflicts.len());
            truncated |= more || items.len() > limit;
            conflicts.extend(items.into_iter().take(limit));
        }
        Ok(Reply::Diff {
            conflicts,
            truncated,
            unavailable,
        })
    }

    fn conflicts(&self, after: Option<ConflictKey>) -> Result<Reply> {
        let mut page = Conflicts::default();
        let unavailable = self
            .roots
            .iter()
            .filter(|(_, client)| client.status.lock().unwrap().state != RootState::Connected)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in self.roots.keys() {
            if unavailable.contains(name) || after.as_ref().is_some_and(|key| key.root > *name) {
                continue;
            }
            let reply = self.request(
                name,
                Request::Conflicts {
                    only: None,
                    after: after.clone(),
                },
            )?;
            match reply {
                Reply::Conflicts { items, next, .. } => {
                    for item in items {
                        if !page.push(item)? {
                            return Ok(page.finish(true, unavailable));
                        }
                    }
                    if next.is_some() {
                        return Ok(page.finish(true, unavailable));
                    }
                }
                error @ Reply::Error { .. } => return Ok(error),
                _ => bail!("invalid conflict list reply"),
            }
        }
        Ok(page.finish(false, unavailable))
    }
}

pub fn root_status(root: &Root, state: RootState) -> RootStatus {
    RootStatus {
        local: root.local.clone(),
        remote_endpoint: root.remote_endpoint.display(),
        state,
        pending: false,
        conflicts: 0,
        detail: None,
    }
}

pub fn status_reply(roots: BTreeMap<String, RootStatus>) -> Reply {
    Reply::Status {
        active: roots.values().any(|root| root.state != RootState::Inactive),
        connected: roots
            .values()
            .all(|root| root.state == RootState::Connected),
        conflicts: roots.values().map(|root| root.conflicts).sum(),
        pending: roots.values().any(|root| root.pending),
        roots,
    }
}

pub fn live(config: &Path, settings: &EffectiveSettings, events: &Events) -> Result<bool> {
    let control = Control::bind(config)?;
    let (signal, mut signal_sender) = UnixStream::pair()?;
    signal.set_nonblocking(true)?;
    signal_sender.set_nonblocking(true)?;
    ctrlc::set_handler(move || {
        let _ = signal_sender.write_all(&[1]);
    })?;
    let mut clients = BTreeMap::new();
    let mut workers = Vec::new();
    for (name, root) in &settings.roots {
        let (wake, wake_writer) = UnixStream::pair()?;
        wake.set_nonblocking(true)?;
        wake_writer.set_nonblocking(true)?;
        let (sender, receiver) = mpsc::sync_channel(4);
        clients.insert(
            name.clone(),
            Client {
                status: Mutex::new(root_status(root, RootState::Connecting)),
                sender,
                wake: wake_writer,
                process: Process::default(),
            },
        );
        workers.push((name.as_str(), root, wake, receiver));
    }
    let hub = Arc::new(Hub {
        roots: clients,
        stopped: AtomicBool::new(false),
        ready: AtomicBool::new(false),
    });
    thread::scope(|scope| {
        let threads = workers
            .into_iter()
            .map(|(name, root, mut wake, receiver)| {
                let hub = &*hub;
                scope.spawn(move || run_root(hub, name, root, &mut wake, &receiver, events))
            })
            .collect::<Vec<_>>();
        let handler = {
            let hub = hub.clone();
            move |request| {
                hub.handle(request)
                    .unwrap_or_else(conflict_cli::error_reply)
            }
        };
        let result = (|| -> Result<()> {
            while (&signal).read(&mut [0u8; 1]).is_err() {
                control.handle(&handler);
                Session::wait_any([], [signal.as_fd(), control.fd()])?;
            }
            Ok(())
        })();
        hub.stopped.store(true, Ordering::Relaxed);
        for client in hub.roots.values() {
            client.wake();
        }
        let deadline = Instant::now() + Duration::from_millis(350);
        while threads.iter().any(|thread| !thread.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        for client in hub.roots.values() {
            client.process.terminate();
        }
        for thread in threads {
            thread.join().map_err(|_| anyhow!("root worker failed"))?;
        }
        result
    })?;
    Ok(false)
}

fn run_root(
    hub: &Hub,
    name: &str,
    root: &Root,
    wake: &mut UnixStream,
    receiver: &Receiver<Work>,
    events: &Events,
) {
    let client = &hub.roots[name];
    let mut last_error = None;
    while !hub.stopped.load(Ordering::Relaxed) {
        let result = (|| -> Result<()> {
            let (mut session, mut connection) = connect(root, &client.process, events)?;
            let (mut previous, mut announced) = (Vec::new(), false);
            while !hub.stopped.load(Ordering::Relaxed) {
                let round = session.sync_live()?;
                emit_changes(name, &round, &previous, events, false)?;
                previous = round
                    .into_iter()
                    .filter(|change| change.action == Action::Conflict)
                    .collect();
                update_status(client, &session);
                let pending = session.has_pending();
                if !announced && !pending {
                    announced = true;
                    last_error = None;
                    if events.json {
                        events.write(serde_json::json!({"type":"root_ready", "root":name, "conflicts":previous.len()}))?;
                    } else {
                        println!("{name}  Connected. Watching for changes.");
                    }
                    announce_ready(hub, events)?;
                }
                let mut refresh = false;
                drain(wake);
                for _ in 0..4 {
                    let Ok((request, answer)) = receiver.try_recv() else {
                        break;
                    };
                    refresh |= matches!(
                        request,
                        Request::Flush { .. }
                            | Request::ResolveChecked { .. }
                            | Request::ShowConflict { .. }
                    );
                    let reply = root_request(name, &mut session, request, events)
                        .unwrap_or_else(conflict_cli::error_reply);
                    update_status(client, &session);
                    let _ = answer.send(reply);
                }
                if !refresh {
                    Session::wait_any([&session], [wake.as_fd()])?;
                }
            }
            drop(session);
            connection.finish()
        })();
        if hub.stopped.load(Ordering::Relaxed) {
            break;
        }
        let message = match result {
            Ok(()) => "transport closed".into(),
            Err(error) => format!("{error:#}"),
        };
        {
            let mut status = client.status.lock().unwrap();
            status.state = RootState::Reconnecting;
            status.detail = Some(message.clone());
            status.pending = false;
        }
        hub.ready.store(false, Ordering::Relaxed);
        if last_error.as_ref() != Some(&message) {
            if events.json {
                let _ = events.write(serde_json::json!({"type":"disconnected", "root":name, "message":message, "retrying":true}));
            }
            eprintln!("fileroach: {name}: {message}. Reconnecting to the remote.");
            last_error = Some(message);
        }
        while let Ok((_, answer)) = receiver.try_recv() {
            let _ = answer.send(conflict_cli::error_reply(anyhow!("remote is disconnected")));
        }
        let interval = Duration::from_secs(1);
        let _ = wake.set_nonblocking(false);
        let _ = wake.set_read_timeout(Some(interval));
        let _ = wake.read(&mut [0u8; 64]);
        let _ = wake.set_nonblocking(true);
    }
}

fn drain(wake: &mut UnixStream) {
    while matches!(wake.read(&mut [0u8; 256]), Ok(n) if n > 0) {}
}

fn update_status(client: &Client, session: &Session) {
    let mut status = client.status.lock().unwrap();
    status.state = RootState::Connected;
    status.pending = session.has_pending();
    status.conflicts = session.conflicts().len();
    status.detail = None;
}

fn announce_ready(hub: &Hub, events: &Events) -> Result<()> {
    let statuses = hub
        .roots
        .values()
        .map(|client| client.status.lock().unwrap())
        .collect::<Vec<_>>();
    if !statuses
        .iter()
        .all(|status| status.state == RootState::Connected && !status.pending)
        || hub.ready.swap(true, Ordering::Relaxed)
    {
        return Ok(());
    }
    let conflicts: usize = statuses.iter().map(|root| root.conflicts).sum();
    drop(statuses);
    if events.json {
        events.write(serde_json::json!({"type":"ready", "conflicts":conflicts}))?;
    } else if conflicts == 0 {
        println!("Selected roots synchronized. Watching for changes.");
    } else {
        println!("Watching for changes. Run fileroach conflict list to review conflicts.");
    }
    Ok(())
}

pub(crate) fn root_request<R: io::BufRead, W: Write>(
    name: &str,
    session: &mut SyncSession<R, W>,
    request: Request,
    events: &Events,
) -> Result<Reply> {
    match request {
        Request::Flush { .. } => {
            let changes = session.sync(false)?;
            emit_changes(name, &changes, &[], events, false)?;
            let count = session.conflicts().len();
            if count != 0 {
                return Ok(Reply::Error {
                    message: format!(
                        "{count} unresolved conflicts. Run fileroach conflict list to review them"
                    ),
                    conflicts: true,
                });
            }
            if events.json {
                let _ = events
                    .write(serde_json::json!({"type":"barrier", "root":name, "durable":true}));
            }
            Ok(Reply::Flushed)
        }
        Request::Diff { .. } => Ok(Reply::Diff {
            conflicts: session
                .conflicts()
                .keys()
                .take(128)
                .map(|path| (name.to_owned(), path.clone()))
                .collect(),
            truncated: session.conflicts().len() > 128,
            unavailable: Vec::new(),
        }),
        Request::Conflicts { only, after } => conflict_cli::page(name, session, only, after),
        Request::ShowConflict {
            key,
            side,
            revision,
        } => {
            let contents = session.preview_conflict(
                &key.path,
                matches!(side, Side::Local),
                revision.as_deref(),
            )?;
            let revision = session.conflict_info(&key.path)?.revision;
            Ok(Reply::ConflictPreview {
                key,
                side,
                revision,
                hex: hex::encode(contents),
            })
        }
        Request::ResolveChecked {
            key,
            revision,
            choice,
        } => {
            let resolution = match choice {
                Choice::Keep { side: Side::Local } => ConflictResolution::KeepLocal,
                Choice::Keep { side: Side::Remote } => ConflictResolution::KeepPeer,
                Choice::Merge { hex } => {
                    ensure!(
                        hex.len() <= MAX_CONFLICT_CONTENT * 2,
                        "resolved file exceeds 128 KiB"
                    );
                    ConflictResolution::Merge(hex::decode(hex).context("invalid merged content")?)
                }
            };
            session.resolve_checked(&key.path, &revision, resolution)?;
            Ok(Reply::Resolved)
        }
        _ => bail!("unexpected root request"),
    }
}

pub(crate) fn emit_changes(
    name: &str,
    changes: &[Change],
    previous: &[Change],
    events: &Events,
    preview: bool,
) -> Result<()> {
    for change in changes {
        if change.action == Action::Conflict && previous.contains(change) {
            continue;
        }
        if events.json {
            let mut event = serde_json::json!({"type":"change", "root":name, "change":change});
            if change.conflict.is_some() {
                conflict_cli::rename_version(&mut event["change"]["conflict"]);
            }
            if preview {
                event["preview"] = true.into();
            }
            events.write(event)?;
        } else {
            let operation = match (change.action, change.delete) {
                (Action::Send, false) => "send",
                (Action::Receive, false) => "receive",
                (Action::Send, true) => "delete remotely",
                (Action::Receive, true) => "delete locally",
                (Action::Conflict, _) => "conflict",
            };
            let intent = if preview && change.action != Action::Conflict {
                "would "
            } else {
                ""
            };
            println!(
                "{intent}{operation} {:?}",
                format!("{name}:{}", change.path)
            );
        }
    }
    events.flush_human()
}
