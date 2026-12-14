use crate::Reply;
use anyhow::{Context, Result};
use clap::Args;
use fileroach::{
    ChangeOrigin,
    service::SyncService,
    subscription::{ConfirmedChanges, LatestStatus},
};
use std::io::{self, Write};
#[derive(Args)]
pub(crate) struct Options {
    #[arg(long)]
    root: String,
    /// Watch this exact root-relative path. Initially return its confirmed version if present.
    #[arg(long)]
    path: Option<String>,
    /// Use an independent cursor for another consumer of this filter.
    #[arg(long)]
    consumer: Option<String>,
    /// On first registration start at the current checkpoint, even for an existing path.
    #[arg(long)]
    from_now: bool,
    /// Exit after one delivery, leaving it available until acknowledged.
    #[arg(long)]
    once: bool,
    /// Follow live root status transitions. This latest-state view needs no ack.
    #[arg(long, conflicts_with_all=["path","consumer","from_now","forget","ready"])]
    status: bool,
    /// Discard this reader cursor and its pending deliveries.
    #[arg(long, conflicts_with_all=["from_now","once","ready"])]
    forget: bool,
    /// Print a registration receipt before waiting.
    #[arg(long)]
    ready: bool,
    #[arg(long)]
    pub json: bool,
}

impl Options {
    pub fn run(self, service: SyncService) -> Result<()> {
        let root = service.root(&self.root)?;
        if self.status {
            let mut status = root.subscribe(LatestStatus);
            loop {
                crate::print_reply(Reply::Status(status.recv()?), self.json)?;
                io::stdout().flush()?;
                if self.once {
                    return Ok(());
                }
            }
        }

        let mut request = ConfirmedChanges::new();
        if let Some(path) = self.path {
            request = request.path(path);
        }
        if let Some(name) = self.consumer {
            request = request.consumer(name);
        }
        if self.from_now {
            request = request.from_now();
        }
        if self.forget {
            return root.forget(request);
        }
        let mut changes = root.subscribe(request)?;
        if self.ready {
            if self.json {
                println!("{}", serde_json::json!({"type":"ready","root":self.root}));
            } else {
                println!("ready  {}", self.root);
            }
            io::stdout().flush()?;
        }
        loop {
            let batch = changes.recv()?;
            if self.json {
                println!(
                    "{}",
                    serde_json::json!({"type":"changes","root":self.root,"token":batch.token,"changes":batch.changes})
                );
            } else {
                let first = batch.changes.first().context("empty watch delivery")?;
                let origin = match first.origin {
                    ChangeOrigin::Local => "local",
                    ChangeOrigin::Peer => "peer",
                    ChangeOrigin::Both => "both",
                    ChangeOrigin::Unknown => "unknown",
                };
                print!(
                    "{}  {}  {} {:?} · {}",
                    batch.token, self.root, first.action, first.path, origin
                );
                if batch.changes.len() > 1 {
                    print!("  +{} more", batch.changes.len() - 1);
                }
                println!();
            }
            io::stdout().flush()?;
            if self.once {
                return Ok(());
            }
        }
    }
}
