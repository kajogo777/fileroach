//! Print one confirmed batch from a running local service and acknowledge it.
use anyhow::{Context, Result, ensure};
use fileroach::{service::SyncService, subscription::ConfirmedChanges};
use std::io::{self, Write};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let config = args.next().context("provide an explicit config path")?;
    let root = args.next().context("provide the root name")?;
    let path = args.next().context("provide a root-relative file path")?;
    ensure!(args.next().is_none(), "unexpected argument");

    let service = SyncService::new(config, true);
    let request = ConfirmedChanges::new().path(path).consumer("rust-example");
    let mut changes = service.root(&root)?.subscribe(request)?;
    let batch = changes.recv()?;
    let mut out = io::stdout().lock();
    for change in batch.changes {
        writeln!(out, "{} {:?}", change.action, change.path)?;
    }
    // A failed write or flush leaves the batch available for replay.
    out.flush()?;
    service.ack(&batch.token)
}
