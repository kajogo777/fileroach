mod conflict_cli;
mod conflict_review;
mod control;
mod events;
mod network;
mod settings;
mod transport;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use control::{Choice, Control, Reply, Request, Side};
use events::Events;
use fileroach::{
    Action, Change, ConflictResolution, MAX_CONFLICT_CONTENT, Peer, SyncSession, serve_stdio,
};
use settings::{EffectiveSettings, workspace};
use std::{
    ffi::OsString,
    io::{self, BufReader, BufWriter, Write},
    num::NonZeroU64,
    os::{fd::AsFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::ExitCode,
    process::{ChildStdin, ChildStdout},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct WorkspaceArgs {
    /// Workspace directory.
    #[arg(value_name = "WORKSPACE")]
    root: Option<PathBuf>,
    /// Select the workspace directory explicitly.
    #[arg(long, value_name = "DIR", conflicts_with = "root")]
    workspace: Option<PathBuf>,
}

impl WorkspaceArgs {
    fn directory(self) -> Result<PathBuf> {
        workspace(self.workspace.as_deref().or(self.root.as_deref()))
    }
}

#[derive(Args)]
struct RemoteArgs {
    /// Remote endpoint. Defaults to remote in fileroach.toml.
    remote: Option<String>,
    /// Select the remote endpoint explicitly.
    #[arg(long = "remote", value_name = "ENDPOINT", conflicts_with = "remote")]
    remote_option: Option<String>,
}

impl RemoteArgs {
    fn endpoint(self) -> Option<String> {
        self.remote_option.or(self.remote)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Keep a local workspace synchronized with a remote workspace.
    #[command(
        after_help = "Start with an explicit remote\n  fileroach sync --remote ssh://devbox/home/dev/project\n\nWith a remote in fileroach.toml\n  fileroach sync\n\nPress Ctrl+C to stop a live session."
    )]
    Sync {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[command(flatten)]
        remote: RemoteArgs,
        /// Reconcile once, then exit.
        #[arg(long)]
        once: bool,
        /// Write structured events to stdout.
        #[arg(long)]
        json: bool,
        /// Include verified small-file content in structured change events.
        #[arg(long, requires = "json")]
        capture: bool,
        /// Launch an external transport command using the arguments after --.
        #[arg(long, conflicts_with_all = ["remote", "remote_option"])]
        exec: bool,
        #[arg(last = true, requires = "exec")]
        argv: Vec<OsString>,
    },
    /// Inspect whether a workspace is inactive, connected, or reconnecting.
    Status {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        /// Write status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Wait until observed changes are acknowledged locally and remotely.
    Flush {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        /// Limit the wait for the session reply, in seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<NonZeroU64>,
        /// Write the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List, inspect, and resolve sync conflicts.
    Conflict {
        #[command(subcommand)]
        command: conflict_cli::Command,
    },
    #[command(hide = true)]
    Conflicts {
        workspace: Option<PathBuf>,
        /// Show one workspace-relative path or named-root:path.
        #[arg(long, conflicts_with = "after")]
        path: Option<String>,
        /// Continue a listing after the indicated path.
        #[arg(long)]
        after: Option<String>,
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    Show(conflict_cli::ShowArgs),
    #[command(hide = true)]
    Resolve(conflict_cli::ResolveArgs),
    /// Preview changes before syncing, or list known conflicts during a live session.
    Diff {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[command(flatten)]
        remote: RemoteArgs,
        /// Write preview records or live conflicts as JSON.
        #[arg(long)]
        json: bool,
        /// Launch an external transport command using the arguments after --.
        #[arg(long, conflicts_with_all = ["remote", "remote_option"])]
        exec: bool,
        #[arg(last = true, requires = "exec")]
        argv: Vec<OsString>,
    },
    /// Show the settings for a workspace.
    #[command(
        after_help = "Example fileroach.toml\n  remote = \"ssh://devbox/home/dev/workspace\"\n  ignore = [\"*.log\"]\n\n  [roots.code]\n  local = \"src\"\n  remote = \"project\"\n  direction = \"both\"\n\nDirections are both, send, and receive, relative to the local workspace."
    )]
    Config {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[command(flatten)]
        remote: RemoteArgs,
        /// Write effective settings as JSON with credentials redacted.
        #[arg(long)]
        json: bool,
    },
    /// Serve a workspace over standard input/output or an authenticated listener.
    Agent {
        /// Use standard input and output as the transport.
        #[arg(long)]
        stdio: bool,
        /// Serve a WebSocket listener. Public addresses require an HTTPS proxy.
        #[arg(long, conflicts_with = "stdio")]
        listen: Option<std::net::SocketAddr>,
        #[arg(long, requires = "listen", conflicts_with = "stdio")]
        tls_proxy: bool,
        /// Write the listening address as JSON.
        #[arg(long, requires = "listen", conflicts_with = "stdio")]
        json: bool,
        /// Directory to serve.
        #[arg(long, alias = "root", value_name = "DIR")]
        workspace: PathBuf,
    },
    #[command(hide = true)]
    Dial { url: String },
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::Sync { json, .. }
            | Self::Status { json, .. }
            | Self::Flush { json, .. }
            | Self::Diff { json, .. }
            | Self::Config { json, .. }
            | Self::Agent { json, .. } => *json,
            _ => false,
        }
    }
}

fn run(command: Command) -> Result<ExitCode> {
    let conflict = match command {
        Command::Sync {
            workspace,
            remote,
            once,
            json,
            capture,
            exec,
            argv,
        } => {
            ensure!(
                !exec || !argv.is_empty(),
                "provide a transport command after --exec --"
            );
            sync(
                &workspace.directory()?,
                remote.endpoint(),
                once,
                false,
                (json, capture),
                &argv,
            )?
        }
        Command::Status { workspace, json } => {
            let response = match control::request(&workspace.directory()?, &Request::Status) {
                Ok(reply) => reply,
                Err(error) if error.is::<control::NoSession>() => Reply::Status {
                    active: false,
                    connected: false,
                    conflicts: 0,
                    pending: false,
                    detail: None,
                },
                Err(error) => return Err(error),
            };
            return print_reply(response, json);
        }
        Command::Flush {
            workspace,
            timeout,
            json,
        } => {
            return print_reply(
                control::flush(
                    &workspace.directory()?,
                    timeout.map(|seconds| Duration::from_secs(seconds.get())),
                )?,
                json,
            );
        }
        Command::Conflict { command } => return command.run(),
        Command::Conflicts {
            workspace,
            path,
            after,
            json,
        } => {
            return conflict_cli::Command::List {
                path,
                after,
                workspace,
                json,
            }
            .run();
        }
        Command::Show(args) => return conflict_cli::Command::Show(args).run(),
        Command::Resolve(args) => return conflict_cli::Command::Resolve(args).run(),
        Command::Diff {
            workspace,
            remote,
            json,
            exec,
            argv,
        } => {
            ensure!(
                !exec || !argv.is_empty(),
                "provide a transport command after --exec --"
            );
            let root = workspace.directory()?;
            let remote = remote.endpoint();
            if remote.is_none() && !exec {
                match control::request(&root, &Request::Diff) {
                    Ok(reply) => return print_reply(reply, json),
                    Err(error) if error.is::<control::NoSession>() => {}
                    Err(error) => return Err(error),
                }
            }
            sync(&root, remote, true, true, (json, false), &argv)?
        }
        Command::Config {
            workspace,
            remote,
            json,
        } => {
            let mut settings = EffectiveSettings::load(&workspace.directory()?, remote.endpoint())?;
            settings.redact_remote();
            if json {
                let mut value = serde_json::to_value(settings)?;
                value["type"] = "config".into();
                value["peer"] = value["remote"].clone();
                println!("{value}");
            } else {
                print!("{}", toml::to_string_pretty(&settings)?);
            }
            false
        }
        Command::Agent {
            stdio,
            listen,
            tls_proxy,
            json,
            workspace,
        } => {
            if let Some(address) = listen {
                network::listen(&workspace, address, tls_proxy, json)?;
            } else {
                ensure!(stdio, "use --stdio or --listen to serve a workspace");
                serve_stdio(
                    &workspace,
                    io::stdin().lock(),
                    BufWriter::new(io::stdout().lock()),
                )?;
            }
            false
        }
        Command::Dial { url } => {
            network::dial(&url)?;
            false
        }
    };
    Ok(if conflict {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

fn sync(
    root: &Path,
    remote: Option<String>,
    once: bool,
    dry_run: bool,
    output: (bool, bool),
    argv: &[OsString],
) -> Result<bool> {
    let explicit_remote = remote.is_some();
    let settings = EffectiveSettings::load(root, remote)?;
    anyhow::ensure!(
        explicit_remote
            || !argv.is_empty()
            || !settings
                .remote
                .as_deref()
                .is_some_and(transport::is_network_peer),
        "provide the network remote explicitly with --remote before sending FILEROACH_PEER_TOKEN"
    );
    let live = if once { None } else { Some(Live::new(root)?) };
    let events = Events::new(output.0, !once, output.1);
    let mut connected = false;
    let mut last_error = None;
    loop {
        if live.as_ref().is_some_and(Live::requested) {
            return Ok(false);
        }
        match sync_connection(
            &settings,
            argv,
            dry_run,
            &events,
            &mut connected,
            live.as_ref(),
            &mut last_error,
        ) {
            Ok(conflict) => return Ok(conflict),
            Err(error) if once || !connected => return Err(error),
            Err(_) if live.as_ref().is_some_and(Live::requested) => return Ok(false),
            Err(error) => {
                let message = format!("{error:#}");
                if last_error.as_ref() != Some(&message) {
                    if output.0 {
                        events.write(serde_json::json!({
                            "type": "disconnected",
                            "message": message,
                            "retrying": true
                        }))?;
                    }
                    eprintln!("fileroach: {message}. Reconnecting to the remote.");
                    last_error = Some(message);
                }
                if let Some(live) = &live {
                    live.control.handle(|request| match request {
                        Request::Status => Reply::Status {
                            active: true,
                            connected: false,
                            conflicts: 0,
                            pending: false,
                            detail: last_error.clone(),
                        },
                        _ => Reply::Error {
                            message: "remote is disconnected".into(),
                            conflicts: false,
                        },
                    });
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

type ProcessSession = SyncSession<BufReader<ChildStdout>, BufWriter<ChildStdin>>;

struct RootSession<'a> {
    name: &'a str,
    session: ProcessSession,
    connection: transport::Connection,
    previous: Vec<Change>,
}

fn sync_connection(
    settings: &EffectiveSettings,
    argv: &[OsString],
    dry_run: bool,
    events: &Events,
    connected: &mut bool,
    live: Option<&Live>,
    last_error: &mut Option<String>,
) -> Result<bool> {
    let mut roots = Vec::with_capacity(settings.roots.len());
    for (name, root) in &settings.roots {
        let mut connection = if argv.is_empty() {
            transport::connect(
                settings
                    .remote
                    .as_deref()
                    .context("specify --remote or set remote in fileroach.toml")?,
            )?
        } else {
            transport::external(argv)?
        };
        let (reader, writer) = connection.pipes()?;
        let peer = Peer::new(BufReader::new(reader), BufWriter::new(writer));
        let mut session = SyncSession::new_root(
            &root.local,
            peer,
            root.remote.as_deref(),
            &root.ignore,
            root.direction,
        )
        .with_context(|| {
            if name.is_empty() {
                "open workspace session".into()
            } else {
                format!("open root {name:?}")
            }
        })?;
        session.capture_small_files(events.capture);
        roots.push(RootSession {
            name,
            session,
            connection,
            previous: Vec::new(),
        });
    }
    *connected = true;
    let mut announced = false;
    let mut had_conflicts = false;
    loop {
        if live.is_some_and(Live::requested) {
            finish(roots)?;
            return Ok(false);
        }
        let conflicts = reconcile_roots(&mut roots, live.is_none(), dry_run, events)?;
        if live.is_none() {
            finish(roots)?;
            if !events.json && !dry_run {
                if conflicts == 0 {
                    println!("Workspace synchronized.");
                } else {
                    println!(
                        "{conflicts} unresolved conflicts. Start fileroach sync and run fileroach conflict list to review them."
                    );
                }
            }
            return Ok(conflicts != 0);
        }
        if !announced && roots.iter().all(|root| !root.session.has_pending()) {
            *last_error = None;
            if events.json {
                events.write(serde_json::json!({"type":"ready", "conflicts":conflicts}))?;
            } else if conflicts != 0 {
                println!("Watching for changes. Run fileroach conflict list to review conflicts.");
            } else {
                println!("Workspace synchronized. Watching for changes.");
            }
            announced = true;
        } else if announced && !events.json && !had_conflicts && conflicts != 0 {
            println!("Run fileroach conflict list to review conflicts.");
        }
        had_conflicts = conflicts != 0;
        events.flush_human()?;
        let live = live.expect("foreground session");
        let mut refresh = false;
        live.control.handle(|request| match request {
            Request::Status => Reply::Status {
                active: true,
                connected: true,
                conflicts: roots
                    .iter()
                    .map(|root| root.session.conflicts().len())
                    .sum(),
                pending: roots.iter().any(|root| root.session.has_pending()),
                detail: None,
            },
            Request::Diff => {
                let items = roots
                    .iter()
                    .flat_map(|root| {
                        root.session
                            .conflicts()
                            .keys()
                            .map(|path| (root.name.to_owned(), path.clone()))
                    })
                    .take(128)
                    .collect::<Vec<_>>();
                Reply::Diff {
                    truncated: roots
                        .iter()
                        .map(|root| root.session.conflicts().len())
                        .sum::<usize>()
                        > items.len(),
                    conflicts: items,
                }
            }
            Request::Conflicts { only, after } => {
                conflict_cli::page(&roots, only, after).unwrap_or_else(conflict_cli::error_reply)
            }
            Request::ShowConflict {
                key,
                side,
                revision,
            } => {
                refresh = true;
                let response = (|| -> Result<Reply> {
                    let session = conflict_root(&mut roots, &key.root)?;
                    let bytes = session.preview_conflict(
                        &key.path,
                        matches!(side, Side::Local),
                        revision.as_deref(),
                    )?;
                    let revision = session.conflict_info(&key.path)?.revision;
                    Ok(Reply::ConflictPreview {
                        key,
                        side,
                        revision,
                        hex: hex::encode(bytes),
                    })
                })();
                response.unwrap_or_else(conflict_cli::error_reply)
            }
            Request::Flush => {
                refresh = true;
                match reconcile_roots(&mut roots, true, false, events) {
                    Ok(0) => {
                        if events.json {
                            let _ =
                                events.write(serde_json::json!({"type":"barrier", "durable":true}));
                        }
                        Reply::Flushed
                    }
                    Ok(count) => Reply::Error {
                        message: format!(
                            "{count} unresolved conflicts. Run fileroach conflict list to review them"
                        ),
                        conflicts: true,
                    },
                    Err(error) => Reply::Error {
                        message: format!("{error:#}"),
                        conflicts: false,
                    },
                }
            }
            Request::Resolve {
                root,
                path,
                keep_local,
            } => {
                refresh = true;
                conflict_root(&mut roots, &root)
                    .and_then(|session| session.resolve(&path, keep_local))
                    .map(|()| Reply::Resolved)
                    .unwrap_or_else(conflict_cli::error_reply)
            }
            Request::ResolveChecked {
                key,
                revision,
                choice,
            } => {
                refresh = true;
                let response = (|| -> Result<Reply> {
                    let resolution = match choice {
                        Choice::Keep { side: Side::Local } => ConflictResolution::KeepLocal,
                        Choice::Keep { side: Side::Peer } => ConflictResolution::KeepPeer,
                        Choice::Merge { hex } => {
                            ensure!(
                                hex.len() <= MAX_CONFLICT_CONTENT * 2,
                                "resolved file exceeds 128 KiB"
                            );
                            ConflictResolution::Merge(
                                hex::decode(hex).context("invalid merged content")?,
                            )
                        }
                    };
                    conflict_root(&mut roots, &key.root)?
                        .resolve_checked(&key.path, &revision, resolution)?;
                    Ok(Reply::Resolved)
                })();
                response.unwrap_or_else(conflict_cli::error_reply)
            }
        });
        if !refresh {
            SyncSession::wait_any(
                roots.iter().map(|root| &root.session),
                [live.signal.as_fd(), live.control.fd()],
            )?;
        }
    }
}

fn conflict_root<'a>(
    roots: &'a mut [RootSession<'_>],
    name: &str,
) -> Result<&'a mut ProcessSession> {
    roots
        .iter_mut()
        .find(|root| root.name == name)
        .map(|root| &mut root.session)
        .with_context(|| format!("unknown root {name:?}"))
}

fn reconcile_roots(
    roots: &mut [RootSession<'_>],
    verify: bool,
    dry_run: bool,
    events: &Events,
) -> Result<usize> {
    let mut conflicts = 0;
    let mut has_changes = false;
    for root in roots {
        let changes = if verify {
            root.session.sync(dry_run)?
        } else {
            root.session.sync_live()?
        };
        has_changes |= !changes.is_empty();
        for change in &changes {
            if change.action != Action::Conflict || !root.previous.contains(change) {
                print_change(root.name, change, events, dry_run)?;
            }
        }
        root.previous = changes
            .into_iter()
            .filter(|change| change.action == Action::Conflict)
            .collect();
        conflicts += root.previous.len();
    }
    if dry_run && !has_changes && !events.json {
        println!("No changes to apply.");
    }
    Ok(conflicts)
}

fn print_reply(reply: Reply, json: bool) -> Result<ExitCode> {
    let code = match &reply {
        Reply::Diff { conflicts, .. } if !conflicts.is_empty() => ExitCode::from(2),
        Reply::StaleConflict { .. } => ExitCode::from(3),
        Reply::Error {
            conflicts: true, ..
        } => ExitCode::from(2),
        Reply::Error { .. } => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    };
    if json {
        if matches!(reply, Reply::Diff { .. }) {
            let mut value = serde_json::to_value(reply)?;
            value["scope"] = "live_conflicts".into();
            println!("{value}");
        } else {
            println!("{}", conflict_cli::reply_json(&reply)?);
        }
        return Ok(code);
    }
    match reply {
        Reply::Status {
            active,
            connected,
            conflicts,
            pending,
            detail,
        } => {
            if connected {
                if pending {
                    println!("Connected. Transfers pending. Run fileroach flush to wait.");
                } else {
                    println!("Connected. No transfers pending.");
                }
                if conflicts != 0 {
                    println!(
                        "{conflicts} unresolved conflicts. Run fileroach conflict list to review them."
                    );
                }
            } else if active {
                println!(
                    "Reconnecting. {}",
                    detail.as_deref().unwrap_or("Waiting for the remote.")
                );
            } else {
                println!("Inactive. Start syncing with fileroach sync.");
            }
        }
        Reply::Diff {
            conflicts,
            truncated,
        } => {
            if conflicts.is_empty() {
                println!("Live session has no known conflicts.");
            }
            for (root, path) in &conflicts {
                if root.is_empty() {
                    println!("conflict {path:?}");
                } else {
                    println!("conflict {root:?}:{path:?}");
                }
            }
            if truncated {
                eprintln!("Additional conflicts remain.");
            }
        }
        Reply::Conflicts { items, next } => conflict_cli::print_page(&items, next.as_ref()),
        Reply::ConflictPreview { hex, .. } => conflict_cli::print_preview(&hex)?,
        Reply::Flushed => {
            println!("Workspace synchronized and acknowledged.");
        }
        Reply::Resolved => {
            println!("Conflict resolved.");
        }
        Reply::Error { message, .. } | Reply::StaleConflict { message } => {
            eprintln!("fileroach: {message}")
        }
    }
    Ok(code)
}

fn finish(roots: Vec<RootSession<'_>>) -> Result<()> {
    for root in roots {
        drop(root.session);
        let mut connection = root.connection;
        connection.finish()?;
    }
    Ok(())
}

struct Live {
    control: Control,
    requested: Arc<AtomicBool>,
    signal: UnixStream,
}

impl Live {
    fn new(root: &Path) -> Result<Self> {
        let control = Control::bind(root)?;
        let (signal, mut sender) = UnixStream::pair()?;
        sender.set_nonblocking(true)?;
        let requested = Arc::new(AtomicBool::new(false));
        let handler_flag = requested.clone();
        ctrlc::set_handler(move || {
            handler_flag.store(true, Ordering::Relaxed);
            let _ = sender.write_all(&[1]);
        })?;
        Ok(Self {
            control,
            requested,
            signal,
        })
    }

    fn requested(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
    }
}

fn print_change(root: &str, change: &Change, events: &Events, preview: bool) -> Result<()> {
    if events.json {
        let mut event = serde_json::json!({"type":"change", "root":root, "change":change});
        if change.conflict.is_some() {
            let conflict = &mut event["change"]["conflict"];
            conflict["remote"] = conflict["peer"].clone();
        }
        if preview {
            event["preview"] = true.into();
        }
        return events.write(event);
    }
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
    if root.is_empty() {
        println!("{intent}{operation} {:?}", change.path);
    } else {
        println!("{intent}{operation} {:?}:{:?}", root, change.path);
    }
    Ok(())
}

fn main() -> ExitCode {
    let command = Cli::parse().command;
    let json = command.json();
    match run(command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("fileroach: {error:#}");
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "type": "error",
                        "message": format!("{error:#}"),
                        "conflicts": false
                    })
                );
            }
            ExitCode::FAILURE
        }
    }
}
