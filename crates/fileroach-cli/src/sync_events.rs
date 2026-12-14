use crate::conflict_cli::rename_version;
use anyhow::Result;
use fileroach::{
    Action, Event, SyncStatus,
    cli_support::native::skipped_text,
    service::SyncService,
    subscription::{LatestStatus, LiveEvents},
};
use serde_json::json;
use std::io::{self, Write};

pub(super) fn run(service: SyncService, once: bool, json: bool, progress: bool) -> Result<bool> {
    let output = service
        .subscribe(LiveEvents)?
        .dispatch(move |event| render(json, event));
    let display = progress.then(|| {
        service
            .subscribe(LatestStatus)
            .sample(std::time::Duration::from_millis(250), render_progress)
    });
    if once {
        let result = service.sync_once();
        for worker in display.into_iter().chain([output]) {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("sync output failed"))??;
        }
        return result;
    }
    let stop = service.shutdown_handle();
    ctrlc::set_handler(move || {
        if !stop.shutdown() {
            std::process::exit(130);
        }
    })?;
    service.sync_live()?;
    Ok(false)
}

/// Render the same ordered events that an embedded client receives.
fn render(json: bool, event: Event) -> Result<()> {
    let write = |value: serde_json::Value| -> Result<()> { Ok(writeln!(io::stdout(), "{value}")?) };
    match event {
        Event::Listening {
            address,
            public_key,
        } => {
            if json {
                return write(
                    json!({"type":"listening", "address":address, "public_key":fileroach::encode_public_key(public_key)}),
                );
            }
            writeln!(io::stdout(), "Listening on {address}")?;
        }
        Event::ConfigReloaded {
            address,
            affected_roots,
        } => {
            if json {
                return write(
                    json!({"type":"config_reloaded", "address":address, "affected_roots":affected_roots}),
                );
            }
            eprintln!("Configuration reloaded. Affected roots {affected_roots:?}");
            if let Some(address) = address {
                eprintln!("Listening on {address}");
            }
        }
        Event::Barrier { root } if json => {
            return write(json!({"type":"barrier", "root":root, "durable":true}));
        }
        Event::Gap { dropped } => {
            if json {
                return write(json!({"type":"gap", "dropped":dropped}));
            }
            eprintln!("Skipped {dropped} sync notifications. Check fileroach status.");
        }
        Event::Change { root, change } => {
            if json {
                let mut event = json!({"type":"change", "root":root, "change":change});
                if change.conflict.is_some() {
                    rename_version(&mut event["change"]["conflict"]);
                }
                return write(event);
            }
            let operation = match (change.action, change.delete) {
                (Action::Send, false) => "send",
                (Action::Receive, false) => "receive",
                (Action::Send, true) => "delete remotely",
                (Action::Receive, true) => "delete locally",
                (Action::Conflict, _) => "conflict",
            };
            writeln!(
                io::stdout(),
                "{operation} {:?}",
                format!("{root}:{}", change.path)
            )?;
        }
        Event::Ready(s) => {
            if json {
                return write(json!({"type":"root_ready","root":s.root,"conflicts":s.conflicts}));
            }
            writeln!(io::stdout(), "{}  Connected. Syncing changes.", s.root)?;
        }
        Event::Conflicts(s) => {
            if json {
                return write(json!({"type":"conflicts","root":s.root,"count":s.conflicts}));
            }
            if s.conflicts > 0 {
                writeln!(
                    io::stdout(),
                    "{}  {} unresolved conflicts. Run fileroach conflict list.",
                    s.root,
                    s.conflicts
                )?;
            }
        }
        Event::Completed(s) => {
            let Some(skipped) = &s.skipped else {
                return Ok(());
            };
            if json {
                return write(json!({"type":"skipped","root":s.root,"skipped":skipped}));
            }
            writeln!(io::stdout(), "{}  {}", s.root, skipped_text(skipped))?;
        }
        _ => return Ok(()),
    }
    Ok(())
}

fn render_progress(s: &SyncStatus) -> Result<()> {
    let remaining = s
        .remaining_bytes
        .map(|n| format!(" · {n} B left in stage"))
        .unwrap_or_default();
    let line = format!(
        "{}  {:?} · {} entries · {} B staged locally{remaining}\n",
        s.root, s.phase, s.entries_processed, s.staged_bytes
    );
    io::stderr().write_all(line.as_bytes())?;
    Ok(())
}
