mod bootstrap;
mod config_edit;
mod conflict_cli;
mod conflict_review;
mod history_cli;
mod peer_release;
mod settings;
mod state_cli;
mod watch_cli;
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use fileroach::{
    Identity,
    cli_support::{
        Events,
        control::{self, Reply, Request},
        native, policy,
    },
    encode_public_key,
};
use settings::config_path;
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

#[derive(Parser)]
#[command(name = "fileroach", version, about)]
struct Cli {
    /// Config file. Defaults to the nearest fileroach.toml in this directory or its ancestors.
    #[arg(long, value_name = "FILE", global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
pub(crate) struct Selection {
    /// Select a named root. Defaults to all roots.
    #[arg(long, value_name = "NAME")]
    pub(crate) root: Option<String>,
    /// Write structured output as JSON.
    #[arg(long, global = true)]
    pub(crate) json: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect recorded changes for a path or root.
    Log(history_cli::Log),
    /// Recover a deletion, historical version or approved plan.
    Restore(history_cli::Restore),
    /// Preview reversing a change without overwriting newer work.
    Undo(history_cli::Undo),
    /// Inspect or purge retained local history.
    History(history_cli::Admin),
    /// Synchronize the configured roots.
    Sync {
        /// Reconcile once, then exit.
        #[arg(long)]
        once: bool,
        /// Write structured events as JSON Lines.
        #[arg(long)]
        json: bool,
    },
    /// Follow confirmed changes and resume the last unacknowledged delivery.
    Watch(watch_cli::Options),
    /// Acknowledge a watch delivery after handling it.
    Ack { token: String },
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
        /// Explain how the selected root shares this root-relative path.
        #[arg(long, value_name = "PATH", requires = "root")]
        path: Option<String>,
        #[command(subcommand)]
        action: Option<config_edit::Action>,
    },
    /// List, inspect, and resolve sync conflicts.
    Conflict {
        #[command(subcommand)]
        command: conflict_cli::Command,
    },
    /// Inspect sync state or reclaim disk space.
    State {
        #[command(subcommand)]
        command: state_cli::Command,
    },
    /// Show this installation's public peer key in padded Base64.
    Identity,
    /// Set up a peer and its configuration through a trusted login.
    Bootstrap {
        #[command(subcommand)]
        command: bootstrap::Command,
    },
    /// Update this executable to the latest stable release.
    Update {
        /// Write structured output as JSON.
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    AcceptBootstrap {
        #[arg(long)]
        port: u16,
        #[arg(long)]
        sandbox: bool,
    },
    #[command(hide = true)]
    InstallSsh { version: String, checksum: String },
}

impl Command {
    fn json(&self) -> bool {
        match self {
            Self::Log(args) => args.target.selection.json,
            Self::Restore(args) => args.target.selection.json,
            Self::Undo(args) => args.target.selection.json,
            Self::History(args) => args.target.selection.json,
            Self::Status(selection)
            | Self::Flush { selection, .. }
            | Self::Diff(selection)
            | Self::Config { selection, .. } => selection.json,
            Self::Conflict { command } => command.json(),
            Self::Sync { json, .. } | Self::Update { json } => *json,
            Self::Bootstrap { command } => command.json(),
            Self::State { command } => command.json(),
            Self::Watch(options) => options.json,
            Self::Ack { .. } => false,
            Self::Identity | Self::AcceptBootstrap { .. } | Self::InstallSsh { .. } => false,
        }
    }

    fn run(self, explicit: Option<&Path>) -> Result<ExitCode> {
        let command = match self {
            Self::Identity => {
                let key = Identity::load()?.public();
                println!("{}", encode_public_key(key));
                return Ok(ExitCode::SUCCESS);
            }
            Self::Bootstrap { command } => {
                command.run(explicit)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::State { command } => {
                command.run(explicit)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::Update { json } => {
                peer_release::update(json)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::AcceptBootstrap { port, sandbox } => {
                bootstrap::accept(explicit, port, sandbox)?;
                return Ok(ExitCode::SUCCESS);
            }
            Self::InstallSsh { version, checksum } => {
                bootstrap::install_ssh(&version, &checksum)?;
                return Ok(ExitCode::SUCCESS);
            }
            command => command,
        };

        let config = config_path(explicit)?;
        let load = || native::Config::load(&config, explicit.is_some());
        match command {
            Self::Log(args) => args.run(&config, load()?),
            Self::Restore(args) => args.run(&config, load()?),
            Self::Undo(args) => args.run(&config, load()?),
            Self::History(args) => args.run(&config, load()?),
            Self::Sync { once, json } => {
                let events = Events::new(json, !once);
                let conflicts = native::sync(&config, load()?, events, once, explicit.is_some())?;
                Ok(if conflicts {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                })
            }
            Self::Watch(options) => {
                load()?.select(Some(&options.root))?;
                options.run(&config, |root| load()?.status(Some(root)))?;
                Ok(ExitCode::SUCCESS)
            }
            Self::Ack { token } => {
                print_reply(control::request(&config, &Request::Ack { token })?, false)
            }
            Self::Status(selection) => {
                let request = Request::Status {
                    root: selection.root.clone(),
                };
                let reply = match control::request(&config, &request) {
                    Ok(reply) => reply,
                    Err(error) if error.is::<control::NoSession>() => {
                        load()?.status(selection.root.as_deref())?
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
                        {
                            let mut peers = load()?;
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
                        let mut peers = load()?;
                        peers.select(selection.root.as_deref())?;
                        peers.offline_diff(selection.json)?;
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(error) => Err(error),
                }
            }
            Self::Config {
                selection,
                path,
                action,
            } => {
                if let Some(action) = action {
                    ensure!(
                        selection.root.is_none() && path.is_none(),
                        "config fmt checks the entire configuration"
                    );
                    action.run(&config, explicit.is_some(), selection.json)?;
                    return Ok(ExitCode::SUCCESS);
                }
                if let Some(path) = path {
                    let root = selection.root.context("select --root with --path")?;
                    let request = Request::Policy(policy::Query { root, path });
                    let reply = match control::request(&config, &request) {
                        Ok(reply) => reply,
                        Err(error) if error.is::<control::NoSession>() => {
                            let Request::Policy(query) = request else {
                                unreachable!()
                            };
                            load()?.policy(&query, None, false)?
                        }
                        Err(error) => return Err(error),
                    };
                    return print_reply(reply, selection.json);
                }
                let mut peers = load()?;
                peers.select(selection.root.as_deref())?;
                if selection.json {
                    let mut value = serde_json::to_value(peers)?;
                    value["type"] = "config".into();
                    println!("{value}");
                } else {
                    print!("{}", toml::to_string_pretty(&peers)?);
                }
                Ok(ExitCode::SUCCESS)
            }
            Self::Conflict { command } => command.run(&config),
            _ => unreachable!(),
        }
    }
}

pub(crate) fn print_reply(reply: Reply, json: bool) -> Result<ExitCode> {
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
        Reply::History { report } => history_cli::print(&report),
        Reply::Policy(report) => report.print(),
        Reply::Status { active, roots, .. } => {
            if !active {
                println!("Inactive. Start syncing with fileroach sync.");
            }
            for (name, root) in roots {
                let phase = if root.phase.is_empty() {
                    match root.state {
                        control::RootState::Inactive => "inactive",
                        control::RootState::Connecting => "connecting",
                        control::RootState::Reconnecting => "reconnecting",
                        control::RootState::Connected if root.conflicts > 0 => "blocked",
                        control::RootState::Connected if root.pending => "transferring",
                        control::RootState::Connected => "connected",
                    }
                } else {
                    &root.phase
                };
                print!("{name}  {phase}");
                if let Some(history) = &root.history {
                    print!(
                        "  history {}",
                        history["state"].as_str().unwrap_or("unknown")
                    );
                    if let Some(detail) = history["detail"].as_str() {
                        print!(" ({detail})");
                    }
                }
                if root.conflicts > 0 {
                    print!("  {} unresolved conflicts", root.conflicts);
                }
                let now = native::unix_ms();
                if root.pending && !root.phase.is_empty() {
                    print!("  {} entries processed", root.entries_processed);
                    if root.staged_bytes != 0 {
                        print!(" · {} bytes staged", root.staged_bytes);
                    }
                    if let Some(bytes) = root.active_stage_remaining_bytes {
                        print!(" · {bytes} bytes left in active file");
                    }
                    if let Some(time) = root.last_progress_unix_ms {
                        print!("  advanced {}s ago", now.saturating_sub(time) / 1000);
                    }
                }
                match root.durability {
                    control::Durability::Unknown => print!("  backlog unknown"),
                    control::Durability::Unconfirmed => {
                        print!("  unconfirmed");
                        if let Some(work) = &root.journal
                            && work.unconfirmed()
                        {
                            print!(
                                " · {} prepared · {} awaiting checkpoint",
                                work.prepared_paths, work.checkpoint_paths
                            );
                        }
                    }
                    control::Durability::Confirmed => {}
                }
                if let Some(skipped) = &root.skipped {
                    print!("  {}", native::skipped_text(skipped));
                }
                if let Some(blocker) = &root.blocker {
                    print!("{}", native::blocker_text(blocker));
                }
                if let Some(detail) = root.detail {
                    print!("  {detail}");
                }
                if let Some(time) = root.last_checkpoint_unix_ms {
                    print!("  checkpoint {}s ago", now.saturating_sub(time) / 1000);
                }
                println!();
            }
        }
        Reply::WatchReady { .. } | Reply::WatchBatch { .. } => {
            anyhow::bail!("unexpected watch reply")
        }
        Reply::Acknowledged => println!("acknowledged"),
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
        Reply::Flushed { skipped } => {
            if skipped.is_empty() {
                println!("Selected roots are synchronized and acknowledged.");
            } else {
                println!("Supported changes are synchronized and acknowledged.");
                for (root, summary) in skipped {
                    println!("{root}  {}", native::skipped_text(&summary));
                }
            }
        }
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
    #[cfg(target_os = "macos")]
    fileroach::cli_support::JSON_DIAGNOSTICS.store(json, std::sync::atomic::Ordering::Relaxed);
    command.run(config.as_deref()).unwrap_or_else(|error| {
        eprintln!("fileroach: {error:#}");
        if json {
            println!("{}", serde_json::json!({"type":"error", "message": format!("{error:#}"), "conflicts":false}));
        }
        ExitCode::FAILURE
    })
}
