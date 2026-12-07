mod settings;
mod transport;

use anyhow::{Context, Result, ensure};
use bento::{Action, Change, Peer, SyncSession, serve};
use clap::{Parser, Subcommand};
use settings::Settings;
use std::{
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    thread,
    time::Duration,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Keep a workspace synchronized with a peer.
    Sync {
        /// Workspace directory.
        #[arg(default_value = ".")]
        root: PathBuf,
        /// SSH or Docker endpoint. Defaults to the peer in bento.toml.
        peer: Option<String>,
        /// Reconcile once, then exit.
        #[arg(long)]
        once: bool,
    },
    /// Show pending file changes and conflicts.
    Diff {
        #[arg(default_value = ".")]
        root: PathBuf,
        peer: Option<String>,
    },
    /// Show the settings for a workspace.
    Config {
        #[arg(default_value = ".")]
        root: PathBuf,
        peer: Option<String>,
    },
    /// Serve a workspace over standard input and output.
    Agent {
        #[arg(long)]
        stdio: bool,
        #[arg(long)]
        root: PathBuf,
    },
}

fn run() -> Result<ExitCode> {
    let conflict = match Cli::parse().command {
        Command::Sync { root, peer, once } => sync(&root, peer, once, false)?,
        Command::Diff { root, peer } => sync(&root, peer, true, true)?,
        Command::Config { root, peer } => {
            let settings = Settings::load(&root, peer)?;
            print!("{}", toml::to_string_pretty(&settings)?);
            false
        }
        Command::Agent { stdio, root } => {
            ensure!(stdio, "use --stdio to serve a workspace");
            serve(
                &root,
                io::stdin().lock(),
                BufWriter::new(io::stdout().lock()),
            )?;
            false
        }
    };
    Ok(if conflict {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

fn sync(root: &Path, peer: Option<String>, once: bool, dry_run: bool) -> Result<bool> {
    let settings = Settings::load(root, peer)?;
    let endpoint = settings
        .peer
        .as_deref()
        .context("specify a peer or set peer in bento.toml")?;
    let mut connected = false;
    let mut last_error = None;
    loop {
        match sync_connection(root, &settings, endpoint, once, dry_run, &mut connected) {
            Ok(conflict) => return Ok(conflict),
            Err(error) if once || !connected => return Err(error),
            Err(error) => {
                let message = format!("{error:#}");
                if last_error.as_ref() != Some(&message) {
                    eprintln!("bento: {message}. Retrying peer connection.");
                    last_error = Some(message);
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

fn sync_connection(
    root: &Path,
    settings: &Settings,
    endpoint: &str,
    once: bool,
    dry_run: bool,
    connected: &mut bool,
) -> Result<bool> {
    let mut connection = transport::connect(endpoint)?;
    let (reader, writer) = connection.pipes()?;
    let peer = Peer::new(BufReader::new(reader), BufWriter::new(writer));
    let mut session = SyncSession::new(root, peer, &settings.ignore, settings.direction)?;
    *connected = true;
    let mut previous = Vec::new();
    let mut announced = false;
    loop {
        let changes = session.sync(dry_run)?;
        let conflict = changes
            .iter()
            .any(|change| change.action == Action::Conflict);
        for change in &changes {
            if change.action != Action::Conflict || !previous.contains(change) {
                print_change(change);
            }
        }
        if once {
            drop(session);
            connection.finish()?;
            return Ok(conflict);
        }
        if !announced {
            if conflict {
                println!("Watching for changes. Resolve conflicts to finish synchronization.");
            } else {
                println!("Workspace synchronized. Watching for changes.");
            }
            announced = true;
        }
        io::stdout().flush()?;
        previous = changes
            .into_iter()
            .filter(|change| change.action == Action::Conflict)
            .collect();
        thread::sleep(Duration::from_millis(500));
    }
}

fn print_change(change: &Change) {
    let operation = match (change.action, change.delete) {
        (Action::Send, false) => "send",
        (Action::Receive, false) => "receive",
        (Action::Send, true) => "delete on peer",
        (Action::Receive, true) => "delete locally",
        (Action::Conflict, _) => "conflict",
    };
    println!("{operation} {:?}", change.path);
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("bento: {error:#}");
            ExitCode::FAILURE
        }
    }
}
