use anyhow::Result;
use redb::{Database, TableDefinition};
use std::{fs, process::Command};

#[test]
fn retired_journal_requires_an_exact_selection_and_apply() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = dir.path();
    let legacy = "aa".repeat(16);
    let current = "bb".repeat(16);
    let future = "cc".repeat(16);
    let path = |id: &str| state.join(format!("replica-{id}.redb"));
    for (id, version) in [(&legacy, None), (&current, Some("2")), (&future, Some("3"))] {
        let db = Database::create(path(id))?;
        let txn = db.begin_write()?;
        {
            let mut meta = txn.open_table(TableDefinition::<&str, &[u8]>::new("meta"))?;
            meta.insert("binding", b"{}".as_slice())?;
            if let Some(format) = version {
                meta.insert("format", format.as_bytes())?;
                meta.insert("replica", id.as_bytes())?;
            }
        }
        txn.open_table(TableDefinition::<&str, &[u8]>::new("baseline"))?;
        txn.commit()?;
    }
    let prune = |args: &[&str]| -> Result<serde_json::Value> {
        let out = Command::new(env!("CARGO_BIN_EXE_fileroach"))
            .current_dir(state)
            .env("FILEROACH_STATE_DIR", state)
            .args(["state", "prune", "--json"])
            .args(args)
            .output()?;
        let result: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(out.status.success(), result["type"] == "state_prune");
        Ok(result)
    };
    assert_eq!(prune(&["--apply"])?["kept_journals"], 3);
    for id in ["aa", "../other", &"dd".repeat(16), &future] {
        assert_eq!(prune(&["--journal", id, "--apply"])?["type"], "error");
    }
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
