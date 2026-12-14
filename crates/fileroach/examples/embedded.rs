//! cargo run --no-default-features --example embedded -- ENDPOINT PUBLIC_KEY DIRECTORY
use anyhow::{Context, Result, ensure};
use fileroach::{
    Client, Event, Identity, decode_public_key, encode_public_key, subscription::LiveEvents,
};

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
    let client = Client::builder(identity, endpoint, key, "project", directory)
        .ignore(".git")
        .ignore(".env")
        .ignore(".env.*")
        .build()?;
    let mut events = client.subscribe(LiveEvents)?;
    let mut client = client.into_async();
    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let report = runtime.block_on(async {
        let sync = async move { client.sync_once().await };
        let print = async {
            while let Some(event) = events.next().await {
                match event {
                    Event::Change { change, .. } => {
                        println!("{:?} {:?}", change.action, change.path)
                    }
                    Event::Gap { dropped } => eprintln!("Missed {dropped} notifications"),
                    _ => {}
                }
            }
        };
        // Dropping the client closes the stream after the final queued event.
        let (result, ()) = tokio::join!(sync, print);
        result
    })?;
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
