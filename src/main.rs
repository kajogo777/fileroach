mod config_edit;
mod conflict_cli;
mod conflict_review;
mod control;
mod enroll;
mod events;
mod identity;
mod native;
mod network;
mod peer_release;
mod secure;
mod session;
mod settings;
mod transport;

use anyhow::{Result, ensure};
use clap::{Args, Parser, Subcommand};
use control::{Reply, Request};
use settings::{EffectiveSettings, config_path};
use std::{
    io::{self, BufWriter},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Config file. Defaults to the nearest fileroach.toml in this directory or its ancestors.
    #[arg(long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Selection {
    /// Select a named root. Defaults to all roots.
    #[arg(long, value_name = "NAME")]
    root: Option<String>,
    /// Write structured output as JSON.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Synchronize the configured roots.
    Sync {
        /// Reconcile once, then exit.
        #[arg(long)]
        once: bool,
        /// Write structured events as JSON Lines.
        #[arg(long)]
        json: bool,
    },
    /// Inspect connection state and conflicts for the configured roots.
    Status(Selection),
    /// Wait until observed changes are acknowledged locally and remotely.
    Flush {
        #[command(flatten)]
        selection: Selection,
        /// Limit the wait for the session reply, in seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<NonZeroU64>,
    },
    /// Preview changes before syncing, or list known conflicts during sync.
    Diff(Selection),
    /// Show, validate, and format configuration.
    #[command(
        after_help = "Example fileroach.toml\n  [peers.buildbox]\n  public_key = \"<output of fileroach identity on buildbox>\"\n  endpoint = \"fileroach://buildbox:40441\"\n\n  [roots.project]\n  local = \".\"\n  peer = \"buildbox\"\n\nDirections are both, send, and receive, relative to the local directory."
    )]
    Config {
        #[command(flatten)]
        selection: Selection,
        #[command(subcommand)]
        action: Option<config_edit::Action>,
    },
    /// List, inspect, and resolve sync conflicts.
    Conflict {
        #[command(subcommand)]
        command: conflict_cli::Command,
    },
    /// Show this installation's public peer key.
    Identity,
    /// Approve a root through an existing authenticated login.
    Enroll {
        #[command(subcommand)]
        command: enroll::Command,
    },
    /// Update this executable to the latest stable release.
    Update {
        /// Write structured output as JSON.
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    AcceptEnrollment,
    #[command(hide = true)]
    ServeSsh,
    #[command(hide = true)]
    InstallSsh { version: String, checksum: String },
    /// Serve a workspace over standard input/output or an authenticated listener.
    #[cfg_attr(not(feature = "legacy-protocol"), command(hide = true))]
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
        directory: PathBuf,
    },
    #[command(hide = true)]
    Dial { url: String },
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::Status(selection)
            | Self::Flush { selection, .. }
            | Self::Diff(selection)
            | Self::Config { selection, .. } => selection.json,
            Self::Conflict { command } => command.json(),
            Self::Sync { json, .. } | Self::Agent { json, .. } | Self::Update { json } => *json,
            Self::Enroll { command } => command.json(),
            Self::Dial { .. }
            | Self::Identity
            | Self::AcceptEnrollment
            | Self::ServeSsh
            | Self::InstallSsh { .. } => false,
        }
    }

    fn run(self, explicit: Option<&Path>) -> Result<ExitCode> {
        let command = match self {
            Self::Agent {
                stdio,
                listen,
                tls_proxy,
                json,
                directory,
            } => {
                require_legacy()?;
                ensure!(
                    explicit.is_none(),
                    "agent serves the directory given as its argument"
                );
                if let Some(address) = listen {
                    network::listen(&directory, address, tls_proxy, json)?;
                } else {
                    ensure!(stdio, "use --stdio or --listen to serve a directory");
                    fileroach::serve_stdio(
                        &directory,
                        io::stdin().lock(),
                        BufWriter::new(io::stdout().lock()),
                    )?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            Self::Dial { url } => {
                require_legacy()?;
                network::dial(&url)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::Identity => {
                println!("{}", hex::encode(identity::Identity::load()?.public()));
                return Ok(ExitCode::SUCCESS);
            }
            Self::Enroll { command } => {
                command.run(explicit)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::Update { json } => {
                peer_release::update(json)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::AcceptEnrollment => {
                enroll::accept(explicit)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::ServeSsh => {
                native::serve_ssh(
                    explicit.ok_or_else(|| anyhow::anyhow!("provide the enrolled SSH config"))?,
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::InstallSsh { version, checksum } => {
                enroll::install_ssh(&version, &checksum)?;
                return Ok(ExitCode::SUCCESS);
            }
            command => command,
        };

        let config = config_path(explicit)?;
        match command {
            Self::Sync { once, json } => {
                let events = events::Events::new(json, !once);
                let conflicts =
                    if let Some(peers) = native::Config::load(&config, explicit.is_some())? {
                        native::sync(&config, peers, events, once)?
                    } else {
                        require_legacy()?;
                        let settings = EffectiveSettings::load(&config, explicit.is_some())?;
                        if once {
                            session::reconcile_once(&settings, &events, false)?
                        } else {
                            session::live(&config, &settings, &events)?
                        }
                    };
                Ok(if conflicts {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                })
            }
            Self::Status(selection) => {
                let request = Request::Status {
                    root: selection.root.clone(),
                };
                let reply = match control::request(&config, &request) {
                    Ok(reply) => reply,
                    Err(error) if error.is::<control::NoSession>() => {
                        if let Some(peers) = native::Config::load(&config, explicit.is_some())? {
                            peers.status(selection.root.as_deref())?
                        } else {
                            let settings = load_selection(
                                &config,
                                explicit.is_some(),
                                selection.root.as_deref(),
                            )?;
                            session::status_reply(
                                settings
                                    .roots
                                    .iter()
                                    .map(|(name, root)| {
                                        (
                                            name.clone(),
                                            session::root_status(
                                                root,
                                                control::RootState::Inactive,
                                            ),
                                        )
                                    })
                                    .collect(),
                            )
                        }
                    }
                    Err(error) => return Err(error),
                };
                print_reply(reply, selection.json)
            }
            Self::Flush { selection, timeout } => print_reply(
                control::request_flush(
                    &config,
                    selection.root,
                    timeout.map(|seconds| Duration::from_secs(seconds.get())),
                )?,
                selection.json,
            ),
            Self::Diff(selection) => {
                let request = Request::Diff {
                    root: selection.root.clone(),
                };
                match control::request(&config, &request) {
                    Ok(reply @ Reply::Diff { .. }) => {
                        if let Reply::Diff { unavailable, .. } = &reply
                            && !unavailable.is_empty()
                            && let Some(mut peers) =
                                native::Config::load(&config, explicit.is_some())?
                        {
                            peers.select(selection.root.as_deref())?;
                            if peers.all_unavailable(unavailable) {
                                peers.offline_diff(selection.json)?;
                                return Ok(ExitCode::SUCCESS);
                            }
                        }
                        print_reply(reply, selection.json)
                    }
                    Ok(reply) => print_reply(reply, selection.json),
                    Err(error) if error.is::<control::NoSession>() => {
                        if let Some(mut peers) = native::Config::load(&config, explicit.is_some())?
                        {
                            peers.select(selection.root.as_deref())?;
                            peers.offline_diff(selection.json)?;
                            return Ok(ExitCode::SUCCESS);
                        }
                        let settings =
                            load_selection(&config, explicit.is_some(), selection.root.as_deref())?;
                        let events = events::Events::new(selection.json, false);
                        let conflicts = session::reconcile_once(&settings, &events, true)?;
                        Ok(if conflicts {
                            ExitCode::from(2)
                        } else {
                            ExitCode::SUCCESS
                        })
                    }
                    Err(error) => Err(error),
                }
            }
            Self::Config { selection, action } => {
                if let Some(action) = action {
                    ensure!(
                        selection.root.is_none(),
                        "config fmt checks the entire configuration"
                    );
                    action.run(&config, explicit.is_some(), selection.json)?;
                    return Ok(ExitCode::SUCCESS);
                }
                if let Some(mut peers) = native::Config::load(&config, explicit.is_some())? {
                    peers.select(selection.root.as_deref())?;
                    if selection.json {
                        let mut value = serde_json::to_value(peers)?;
                        value["type"] = serde_json::json!("config");
                        println!("{value}");
                    } else {
                        print!("{}", toml::to_string_pretty(&peers)?);
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                let mut settings =
                    load_selection(&config, explicit.is_some(), selection.root.as_deref())?;
                for root in settings.roots.values_mut() {
                    root.remote_endpoint.redact();
                }
                if selection.json {
                    let mut value = serde_json::to_value(settings)?;
                    value["type"] = "config".into();
                    println!("{value}");
                } else {
                    print!("{}", toml::to_string_pretty(&settings)?);
                }
                Ok(ExitCode::SUCCESS)
            }
            Self::Conflict { command } => command.run(&config),
            _ => unreachable!(),
        }
    }
}

fn load_selection(config: &Path, explicit: bool, root: Option<&str>) -> Result<EffectiveSettings> {
    require_legacy()?;
    let mut settings = EffectiveSettings::load(config, explicit)?;
    if let Some(root) = root {
        ensure!(settings.roots.contains_key(root), "unknown root {root:?}");
        settings.roots.retain(|name, _| name == root);
    }
    Ok(settings)
}

fn require_legacy() -> Result<()> {
    ensure!(
        cfg!(feature = "legacy-protocol"),
        "configure enrolled peers under [peers.NAME] and start each side with fileroach sync"
    );
    Ok(())
}

fn print_reply(reply: Reply, json: bool) -> Result<ExitCode> {
    let code = match &reply {
        Reply::Diff { conflicts, .. } if !conflicts.is_empty() => ExitCode::from(2),
        Reply::StaleConflict { .. } => ExitCode::from(3),
        Reply::Error {
            conflicts: true, ..
        } => ExitCode::from(2),
        Reply::Error { .. } | Reply::FlushInterrupted { .. } => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    };
    if json {
        println!("{}", conflict_cli::reply_json(&reply)?);
        return Ok(code);
    }
    match reply {
        Reply::Status { active, roots, .. } => {
            if !active {
                println!("Inactive. Start syncing with fileroach sync.");
            }
            for (name, root) in roots {
                let state = match root.state {
                    control::RootState::Inactive => "Inactive",
                    control::RootState::Connecting => "Connecting",
                    control::RootState::Connected => "Connected",
                    control::RootState::Reconnecting => "Reconnecting",
                };
                print!("{name}  {state}  {}", root.remote_endpoint);
                if root.pending {
                    print!("  Transfers pending");
                }
                if root.conflicts > 0 {
                    print!("  {} unresolved conflicts", root.conflicts);
                }
                if let Some(detail) = root.detail {
                    print!("  {detail}");
                }
                println!();
            }
        }
        Reply::Diff {
            conflicts,
            truncated,
            unavailable,
        } => {
            if conflicts.is_empty() {
                println!("Live session has no known conflicts in connected roots.");
            }
            for (root, path) in conflicts {
                println!("conflict {:?}", format!("{root}:{path}"));
            }
            if truncated {
                eprintln!("Additional conflicts remain.");
            }
            print_unavailable(&unavailable);
        }
        Reply::Conflicts {
            items,
            next,
            unavailable,
        } => {
            conflict_cli::print_page(&items, next.as_ref());
            print_unavailable(&unavailable);
        }
        Reply::ConflictPreview { hex, .. } => conflict_cli::print_preview(&hex)?,
        Reply::Flushed => println!("Selected roots are synchronized and acknowledged."),
        Reply::Resolved => println!("Conflict resolved."),
        Reply::Error { message, .. }
        | Reply::StaleConflict { message }
        | Reply::FlushInterrupted { message, .. } => {
            eprintln!("fileroach: {message}")
        }
    }
    Ok(code)
}

fn print_unavailable(roots: &[String]) {
    if !roots.is_empty() {
        eprintln!("Disconnected roots: {}", roots.join(", "));
    }
}

fn main() -> ExitCode {
    let Cli { command, config } = Cli::parse();
    let json = command.json();
    command.run(config.as_deref()).unwrap_or_else(|error| {
        eprintln!("fileroach: {error:#}");
        if json {
            println!("{}", serde_json::json!({"type":"error", "message": format!("{error:#}"), "conflicts":false}));
        }
        ExitCode::FAILURE
    })
}
