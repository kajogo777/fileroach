use crate::{
    Selection,
    control::{self, Request},
    native::Config,
    print_reply,
};
use anyhow::{Result, ensure};
use clap::Args;
use fileroach::HistoryQuery;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Args)]
pub struct Target {
    #[command(flatten)]
    pub selection: Selection,
    #[arg(default_value = ".")]
    path: String,
}

impl Target {
    fn scope(&self) -> String {
        self.path.trim_end_matches('/').to_owned()
    }

    fn run(self, config: &Path, mut roots: Config, query: HistoryQuery) -> Result<ExitCode> {
        let root = roots.history_root(self.selection.root.as_deref(), &query)?;
        let request = Request::History {
            root: root.clone(),
            query: query.clone(),
        };
        let reply = match control::request(config, &request) {
            Err(e) if e.is::<control::NoSession>() => roots.history_offline(&root, query)?,
            result => result?,
        };
        print_reply(reply, self.selection.json)
    }
}

#[derive(Args)]
pub struct Log {
    #[command(flatten)]
    pub target: Target,
    #[arg(long)]
    after: Option<String>,
}
impl Log {
    pub fn run(self, path: &Path, config: Config) -> Result<ExitCode> {
        let query = HistoryQuery::Log {
            path: self.target.scope(),
            after: self.after,
        };
        self.target.run(path, config, query)
    }
}

#[derive(Args)]
pub struct Undo {
    #[command(flatten)]
    pub target: Target,
    #[arg(long)]
    change: Option<String>,
}
impl Undo {
    pub fn run(self, path: &Path, config: Config) -> Result<ExitCode> {
        let query = HistoryQuery::Undo {
            path: self.target.scope(),
            change: self.change,
        };
        self.target.run(path, config, query)
    }
}

#[derive(Args)]
pub struct Restore {
    #[command(flatten)]
    pub target: Target,
    #[arg(long)]
    deleted: bool,
    #[arg(long)]
    revision: Option<String>,
    /// Relative duration such as "10 minutes ago", or Unix milliseconds.
    #[arg(long)]
    at: Option<String>,
    /// Extract into a fresh directory.
    #[arg(long)]
    to: Option<PathBuf>,
    #[arg(long,conflicts_with_all=["deleted","at","revision","to"])]
    apply: Option<String>,
    /// Inspect the next page of a saved restore plan.
    #[arg(long,conflicts_with_all=["apply","deleted","at","revision","to"])]
    review: Option<String>,
    #[arg(long, requires = "review")]
    offset: Option<usize>,
}
impl Restore {
    pub fn run(self, path: &Path, config: Config) -> Result<ExitCode> {
        let query = if let Some(plan) = self.review {
            ensure!(self.target.path == ".", "review takes a plan ID only");
            HistoryQuery::Review {
                plan,
                offset: self.offset.unwrap_or(0),
            }
        } else if let Some(plan) = self.apply {
            ensure!(self.target.path == ".", "apply takes a plan ID only");
            HistoryQuery::Apply { plan }
        } else {
            let to = self.to.map(std::path::absolute).transpose()?;
            HistoryQuery::Restore {
                path: self.target.scope(),
                revision: self.revision,
                at: self.at,
                deleted: self.deleted,
                to,
            }
        };
        self.target.run(path, config, query)
    }
}

#[derive(Args)]
pub struct Admin {
    #[command(flatten)]
    pub target: Target,
    /// Preview removing retained history for this path or root.
    #[arg(long)]
    purge: bool,
    #[arg(long, requires = "purge")]
    apply: Option<String>,
}
impl Admin {
    pub fn run(self, path: &Path, config: Config) -> Result<ExitCode> {
        let query = if self.purge {
            HistoryQuery::Purge {
                path: self.target.scope(),
                apply: self.apply,
            }
        } else {
            HistoryQuery::Status
        };
        self.target.run(path, config, query)
    }
}

pub fn print(report: &Value) {
    if let Some(rows) = report["changes"].as_array() {
        for row in rows {
            if let Some(action) = row["action"].as_str() {
                println!(
                    "{}  {}  {}  {}  {:?}  {}  {}",
                    row["change"].as_str().unwrap_or_default(),
                    row["time_unix_ms"],
                    row["origin"].as_str().unwrap_or_default(),
                    action,
                    row["path"].as_str().unwrap_or_default(),
                    row["before"].as_str().unwrap_or_default(),
                    row["revision"].as_str().unwrap_or_default()
                );
            } else {
                let action = if row["after"].is_null() {
                    "remove"
                } else if row["before"].is_null() {
                    "create"
                } else {
                    "replace"
                };
                println!("{action}  {:?}", row["path"].as_str().unwrap_or_default());
            }
        }
        if let Some(id) = report["plan"].as_str() {
            if let Some(offset) = report["next_offset"].as_u64() {
                println!("More changes with fileroach restore --review {id} --offset {offset}");
            }
            println!(
                "Review {} changes. Apply with fileroach restore --apply {id}",
                report["count"]
            );
        } else if let Some(next) = report["next"].as_str() {
            println!("More changes with --after {next}");
        } else if rows.is_empty() {
            println!("No recorded changes.");
        }
    } else if let Some(count) = report["applied"].as_u64() {
        println!("Restored {count} entries locally.")
    } else {
        println!("{report:#}");
    }
}
