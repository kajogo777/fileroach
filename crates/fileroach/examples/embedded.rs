//! cargo run --no-default-features --example embedded -- ENDPOINT PUBLIC_KEY DIRECTORY
use anyhow::{Context, Result, ensure};
use fileroach::{Client, Event, Identity, decode_public_key, encode_public_key};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let identity = Identity::load()?;
    println!("Local public key  {}", encode_public_key(identity.public()));
    let Some(endpoint) = args.next() else {
        return Ok(());
    };
    let key = decode_public_key(&args.next().context("provide the approved public key")?)?;
    let directory = args.next().context("provide a local project directory")?;
    ensure!(args.next().is_none(), "unexpected argument");
    let mut client = Client::builder(identity, endpoint, key, "project", directory)
        .ignore(".git")
        .ignore(".env")
        .ignore(".env.*")
        .on_event(|event| {
            if let Event::Change(change) = event {
                println!("{:?} {:?}", change.action, change.path);
            }
        })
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
