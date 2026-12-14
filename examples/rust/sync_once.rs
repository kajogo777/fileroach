//! Reconcile a directory once with the peer's "project" root.
use anyhow::{Context, Result, ensure};
use fileroach::{Client, Identity, decode_public_key};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let endpoint = args.next().context("provide the peer endpoint")?;
    let key = decode_public_key(
        &args
            .next()
            .context("provide the verified peer public key")?,
    )?;
    let directory = args.next().context("provide a local directory")?;
    ensure!(args.next().is_none(), "unexpected argument");

    let mut client = Client::builder(Identity::load()?, endpoint, key, "project", directory)
        .ignore(".git")
        .ignore(".env")
        .ignore(".env.*")
        .build()?;
    let report = client.sync_once()?;
    if let Some(skipped) = report.skipped {
        eprintln!(
            "Skipped {} entries, starting with {:?}",
            skipped.count, skipped.first_path
        );
    }
    ensure!(
        report.conflicts == 0,
        "{} unresolved conflicts",
        report.conflicts
    );
    Ok(())
}
