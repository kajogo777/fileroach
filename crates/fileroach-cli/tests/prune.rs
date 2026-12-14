use anyhow::Result;
use redb::{Database, TableDefinition};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    process::{Command, Stdio},
    time::Duration,
};

const CONFIG: &str = r#"
[peers.remote]
public_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="
[roots.project]
local = "checkout"
peer = "remote"
"#;
const BINDING: &[u8] = br#"{"peer":"11111111111111111111111111111111","ignore":[]}"#;

fn cli(state: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fileroach"));
    command
        .current_dir(state)
        .env("FILEROACH_STATE_DIR", state)
        .args(["state", "prune"]);
    command
}

#[test]
fn retired_journal_requires_an_exact_selection_and_apply() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = dir.path();
    let checkout = state.join("checkout");
    fs::create_dir(&checkout)?;
    let config = state.join("fileroach.toml");
    fs::write(&config, CONFIG)?;
    let legacy = "aa".repeat(16);
    let current = "bb".repeat(16);
    let future = "cc".repeat(16);
    let malformed = "ee".repeat(16);
    let incomplete = "ff".repeat(16);
    let path = |id: &str| state.join(format!("replica-{id}.redb"));
    for (id, version) in [
        (&legacy, None),
        (&current, Some("2")),
        (&future, Some("3")),
        (&malformed, None),
        (&incomplete, None),
    ] {
        let db = Database::create(path(id))?;
        let txn = db.begin_write()?;
        {
            let mut meta = txn.open_table(TableDefinition::<&str, &[u8]>::new("meta"))?;
            meta.insert(
                "binding",
                if id == &malformed {
                    b"{}".as_slice()
                } else {
                    BINDING
                },
            )?;
            if let Some(format) = version {
                meta.insert("format", format.as_bytes())?;
                meta.insert("replica", id.as_bytes())?;
            }
        }
        txn.open_table(TableDefinition::<&str, &[u8]>::new("baseline"))?;
        if id != &incomplete {
            txn.open_table(TableDefinition::<&str, &[u8]>::new("pending"))?;
        }
        txn.commit()?;
    }
    let prune = |args: &[&str]| -> Result<serde_json::Value> {
        let out = cli(state).arg("--json").args(args).output()?;
        let result: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(out.status.success(), result["type"] == "state_prune");
        Ok(result)
    };
    assert_eq!(prune(&["--apply"])?["kept_journals"], 5);
    for id in ["aa", "../other"] {
        let error = prune(&["--journal", id, "--apply"])?;
        assert!(error["message"].as_str().unwrap().contains("32-digit"));
    }
    let missing = prune(&["--journal", &"dd".repeat(16), "--apply"])?;
    assert!(missing["message"].as_str().unwrap().contains("not found"));
    for id in [&future, &malformed, &incomplete] {
        let error = prune(&["--journal", id, "--apply"])?;
        assert!(error["message"].as_str().unwrap().contains("unreadable"));
        assert!(path(id).exists());
    }

    let named = "team's config.toml";
    fs::write(state.join(named), CONFIG)?;
    let preview = cli(state)
        .args(["--config", named, "--journal", &legacy])
        .output()?;
    let message = String::from_utf8(preview.stdout)?;
    assert!(
        message.contains(r#"--config 'team'"'"'s config.toml' --journal"#),
        "{message}"
    );
    assert!(message.contains("Stop all legacy sync processes"));

    let physical = checkout.metadata()?;
    let full = format!("{legacy}\n{}:{}", physical.dev(), physical.ino());
    for (directory, contents) in [
        (".bento", &full),
        (".bento", &legacy),
        (".fileroach", &legacy),
    ] {
        let dir = checkout.join(directory);
        fs::create_dir(&dir)?;
        let marker = dir.join("replica");
        fs::write(&marker, contents)?;
        for action in [vec![], vec!["--apply"]] {
            let mut args = vec!["--config", named, "--journal", &legacy];
            args.extend(action);
            let error = prune(&args)?;
            assert!(error["message"].as_str().unwrap().contains("still belongs"));
        }
        assert_eq!(fs::read_to_string(&marker)?, *contents);
        assert!(path(&legacy).exists());
        fs::remove_file(marker)?;
        fs::remove_dir(dir)?;
    }
    // A config writer holding the bootstrap lock can publish a new owner.
    // Pruning must wait and inspect the new config before touching its journal.
    let claimed = state.join("claimed/.fileroach");
    fs::create_dir_all(&claimed)?;
    fs::write(claimed.join("replica"), &legacy)?;
    let writer = fs::File::open(state)?;
    writer.lock()?;
    let mut child = cli(state)
        .args(["--journal", &legacy, "--apply"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    std::thread::sleep(Duration::from_millis(150));
    assert!(child.try_wait()?.is_none());
    fs::write(&config, CONFIG.replace("checkout", "claimed"))?;
    drop(writer);
    let out = child.wait_with_output()?;
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stderr)?.contains("still belongs"));
    assert!(path(&legacy).exists());
    fs::write(&config, CONFIG)?;
    fs::remove_file(claimed.join("replica"))?;
    let binary = state
        .join("verified-peer-binaries")
        .join("ab".repeat(32))
        .join("v0.0.1/linux-x86_64/fileroach");
    fs::create_dir_all(binary.parent().unwrap())?;
    fs::write(&binary, b"old peer")?;
    // Opening redb for writing can allocate additional blocks on Linux.
    let locked = Database::open(path(&legacy))?;
    assert_eq!(prune(&["--journal", &legacy, "--apply"])?["type"], "error");
    drop(locked);
    let preview = prune(&["--journal", &legacy])?;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["journal"], legacy);
    assert_eq!(preview["kept_journals"], 0);
    assert_eq!(preview["workspace_removal_verified"], false);
    assert_eq!(preview["info"]["current_format"], false);
    assert_eq!(preview["journals"]["count"], 1);
    assert!(path(&legacy).exists());
    let applied = prune(&["--journal", &legacy, "--apply"])?;
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["journals"], preview["journals"]);
    assert_eq!(applied["cached_binaries"]["count"], 0);
    assert!(!path(&legacy).exists() && path(&current).exists() && binary.exists());
    assert_eq!(
        prune(&["--journal", &current, "--apply"])?["journals"]["count"],
        1
    );
    assert!(!path(&current).exists() && path(&future).exists() && binary.exists());
    Ok(())
}
