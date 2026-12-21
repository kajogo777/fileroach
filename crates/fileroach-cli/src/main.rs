mod bootstrap;
mod config_edit;
mod conflict_cli;
mod conflict_review;
mod history_cli;
mod peer_release;
mod settings;
mod state_cli;
mod sync_events;
mod watch_cli;
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use fileroach::{
    Identity,
    cli_support::{Reply, native},
    encode_public_key,
    service::{self, Diff, FlushOutcome, LocalDiff, SyncService},
};
use settings::config_path;
use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

// On macOS a child can briefly inherit a redb lock before exec. Tests that
// spawn processes share this guard. The prune test needs exclusive access
// because it checks for an unlocked journal immediately after closing it.
#[cfg(test)]
static TEST_PROCESS_SPAWN: std::sync::RwLock<()> = std::sync::RwLock::new(());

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
        /// Show sampled per-root progress on stderr.
        #[arg(long)]
        progress: bool,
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
    /// Apply available incoming changes through the current checkpoint.
    Drain {
        #[command(flatten)]
        selection: Selection,
        /// Limit the wait for the session reply, in seconds.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<NonZeroU64>,
    },
    /// Wait for outgoing changes to be durable on the peer or in its inbox.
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
    /// Set up a peer or store.
    #[command(
        override_usage = "fileroach bootstrap <URL> [OPTIONS]",
        help_template = "{about}\n\n{usage-heading} {usage}{after-help}\n",
        after_help = bootstrap::HELP,
        arg_required_else_help = true
    )]
    Bootstrap {
        // The URL selects the parser for the remaining arguments.
        #[arg(trailing_var_arg = true, num_args = 1.., hide = true)]
        args: Vec<std::ffi::OsString>,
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
            | Self::Drain { selection, .. }
            | Self::Flush { selection, .. }
            | Self::Diff(selection)
            | Self::Config { selection, .. } => selection.json,
            Self::Conflict { command } => command.json(),
            Self::Sync { json, .. } | Self::Update { json } => *json,
            Self::Bootstrap { args } => args.iter().any(|arg| arg == "--json"),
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
            Self::Bootstrap { args } => {
                bootstrap::run(args, explicit)?;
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
        let service = SyncService::new(&config, explicit.is_some());
        let draining = matches!(command, Self::Drain { .. });
        match command {
            Self::Log(args) => args.run(service),
            Self::Restore(args) => args.run(service),
            Self::Undo(args) => args.run(service),
            Self::History(args) => args.run(service),
            Self::Sync {
                once,
                json,
                progress,
            } => {
                let conflicts = sync_events::run(service, once, json, progress)?;
                Ok(if conflicts {
                    ExitCode::from(2)
                } else {
                    ExitCode::SUCCESS
                })
            }
            Self::Watch(options) => {
                options.run(service)?;
                Ok(ExitCode::SUCCESS)
            }
            Self::Ack { token } => {
                service.ack(&token)?;
                print_reply(Reply::Acknowledged, false)
            }
            Self::Status(selection) => {
                let snapshot = service.status(selection.root.as_deref())?;
                print_reply(Reply::Status(snapshot), selection.json)
            }
            Self::Drain { selection, timeout } | Self::Flush { selection, timeout } => {
                let barrier = if draining {
                    SyncService::drain
                } else {
                    SyncService::flush
                };
                let outcome = barrier(
                    &service,
                    selection.root.as_deref(),
                    timeout.map(|seconds| Duration::from_secs(seconds.get())),
                )?;
                let reply = match outcome {
                    FlushOutcome::Inbox {
                        roots,
                        skipped,
                        checkpoints,
                    } => Reply::InboxBarrier {
                        checkpoints,
                        final_sequence_confirmed: false,
                        inbox: roots,
                        drain: draining,
                        skipped,
                    },
                    FlushOutcome::Confirmed(skipped) => Reply::Flushed { skipped },
                    FlushOutcome::Conflicts(message) => Reply::Error {
                        message,
                        conflicts: true,
                    },
                };
                print_reply(reply, selection.json)
            }
            Self::Diff(selection) => match service.diff(selection.root.as_deref())? {
                Diff::Live(report) => print_reply(Reply::Diff(report), selection.json),
                Diff::Local(roots) => {
                    print_local_diff(roots, selection.json);
                    Ok(ExitCode::SUCCESS)
                }
            },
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
                    return print_reply(Reply::Policy(service.policy(root, path)?), selection.json);
                }
                let peers = service.effective_config(selection.root.as_deref())?;
                if selection.json {
                    let mut value = serde_json::to_value(peers)?;
                    value["type"] = "config".into();
                    println!("{value}");
                } else {
                    print!("{}", toml::to_string_pretty(&peers)?);
                }
                Ok(ExitCode::SUCCESS)
            }
            Self::Conflict { command } => command.run(&service),
            _ => unreachable!(),
        }
    }
}

pub(crate) fn print_reply(reply: Reply, json: bool) -> Result<ExitCode> {
    let code = match &reply {
        Reply::Diff(service::LiveDiff { conflicts, .. }) if !conflicts.is_empty() => {
            ExitCode::from(2)
        }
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
        Reply::Status(service::ServiceStatus { active, roots, .. }) => {
            if !active {
                println!("Inactive. Start syncing with fileroach sync.");
            }
            let mut missing_inbox = false;
            for (name, root) in roots {
                let phase = if root.phase.is_empty() {
                    match root.state {
                        service::RootState::Inactive => "inactive",
                        service::RootState::Connecting => "connecting",
                        service::RootState::Reconnecting => "reconnecting",
                        service::RootState::Connected if root.conflicts > 0 => "blocked",
                        service::RootState::Connected if root.pending => "transferring",
                        service::RootState::Connected => "connected",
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
                    service::Durability::Unknown => print!("  backlog unknown"),
                    service::Durability::Unconfirmed => {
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
                    service::Durability::Confirmed => {}
                }
                if let Some(skipped) = &root.skipped {
                    print!("  {}", native::skipped_text(skipped));
                }
                if let Some(blocker) = &root.blocker {
                    print!("{}", native::blocker_text(blocker));
                }
                if let Some(inbox) = root.inbox {
                    print!("  inbox {}", inbox["state"].as_str().unwrap_or("unknown"));
                    for field in ["published", "applied"] {
                        if let Some(count) = inbox[field].as_u64() {
                            print!(" ({count} {field})");
                        }
                    }
                    if inbox["pending"] == true {
                        print!(" (checkpoint pending)");
                    }
                    if inbox["state"] == "degraded" || inbox["state"] == "expired" {
                        print!(" (run fileroach bootstrap --help on the receiver for setup steps)");
                    }
                    if let Some(until) = inbox["expires"].as_u64() {
                        print!(" ({}s remaining)", until.saturating_sub(now / 1000));
                    }
                    if let Some(error) = inbox["error"].as_str() {
                        print!(" ({error})");
                    }
                } else if active {
                    print!("  no active inbox");
                    missing_inbox = true;
                }
                if let Some(detail) = root.detail {
                    print!("  {detail}");
                }
                if let Some(time) = root.last_checkpoint_unix_ms {
                    print!("  checkpoint {}s ago", now.saturating_sub(time) / 1000);
                }
                println!();
            }
            if missing_inbox {
                println!(
                    "For durable sync, run fileroach bootstrap --help on the receiving machine."
                );
            }
        }
        Reply::WatchReady { .. } | Reply::WatchBatch { .. } => {
            anyhow::bail!("unexpected watch reply")
        }
        Reply::Acknowledged => println!("acknowledged"),
        Reply::Diff(service::LiveDiff {
            conflicts,
            truncated,
            unavailable,
        }) => {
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
        Reply::Conflicts(service::ConflictPage {
            items,
            next,
            unavailable,
        }) => {
            conflict_cli::print_page(&items, next.as_ref());
            print_unavailable(&unavailable);
        }
        Reply::ConflictPreview(service::ConflictPreview { hex, .. }) => {
            conflict_cli::print_preview(&hex)?
        }
        Reply::InboxBarrier {
            inbox,
            checkpoints,
            final_sequence_confirmed: _,
            drain,
            skipped,
        } => {
            for root in inbox {
                if let Some(count) = checkpoints.get(&root) {
                    print!("{root}  {count} checkpoints  ");
                } else {
                    print!("{root}  ");
                }
                println!(
                    "{}",
                    if drain {
                        "Visible inbox checkpoints applied. Final sender sequence unconfirmed."
                    } else {
                        "Outgoing changes durable in peer inbox. Peer application unconfirmed."
                    }
                );
            }
            for (root, summary) in skipped {
                println!("{root}  {}", native::skipped_text(&summary));
            }
        }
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
        if error.is::<clap::Error>() { ExitCode::from(2) } else { ExitCode::FAILURE }
    })
}

fn print_local_diff(roots: LocalDiff, json: bool) {
    let mut preview = std::collections::BTreeMap::new();
    for (name, changes) in roots {
        if json {
            let value = match changes {
                Some((changes, count)) => serde_json::json!({
                    "checkpoint_available": true, "changes": changes, "count": count,
                    "truncated": changes.len() < count,
                }),
                None => serde_json::json!({"checkpoint_available":false}),
            };
            preview.insert(name, value);
        } else if let Some((changes, count)) = changes {
            println!("{name}  {count} local changes since the last shared checkpoint");
            let displayed = changes.len();
            for change in changes {
                println!("{} {:?}", change.change, change.path);
            }
            if displayed < count {
                println!("{} more local changes", count - displayed);
            }
        } else {
            println!("{name}  No usable shared checkpoint available");
        }
    }
    if json {
        println!(
            "{}",
            serde_json::json!({"type":"diff", "scope":"local_since_checkpoint", "roots":preview})
        );
    } else {
        println!("Remote changes will be checked when sync reconnects.");
    }
}
