use anyhow::{Context, Result};
use fileroach::{
    Action, Client, Direction, Event, Identity, SyncPhase, SyncStatus, encode_public_key,
    subscription::{ConfirmedChanges, LatestStatus, LiveEvents},
};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

struct Listener(Child);

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Use disposable identities and separate state so tests never touch the OS key store.
fn listen(dir: &Path, local: &Identity, remote: &Identity) -> Result<(Listener, String)> {
    let state = dir.join("server-state");
    fs::create_dir(&state)?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700))?;
    fs::write(state.join("sandbox.key"), remote.private())?;
    fs::set_permissions(state.join("sandbox.key"), fs::Permissions::from_mode(0o600))?;
    let config = dir.join("server.toml");
    fs::write(
        &config,
        format!(
            r#"
listen = "127.0.0.1:0"
[peers.app]
public_key = "{}"
[roots.server]
local = "server"
peer = "app"
remote = "project"
ignore = ["private"]
"#,
            encode_public_key(local.public())
        ),
    )?;
    let mut child = Listener(
        Command::new(env!("CARGO_BIN_EXE_fileroach"))
            .env("FILEROACH_STATE_DIR", state)
            .env("FILEROACH_SANDBOX_PEER", "1")
            .args(["--config", config.to_str().unwrap(), "sync", "--json"])
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.as_mut().unwrap()).read_line(&mut line)?;
    let event: serde_json::Value = serde_json::from_str(&line)?;
    let address = event["address"].as_str().context("listener address")?;
    Ok((child, format!("fileroach://{address}")))
}

#[test]
fn embedded_client_and_cli_share_checkpoints() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("app");
    let server = dir.path().join("server");
    let journal = dir.path().join("journal");
    for path in [&app, &server, &journal] {
        fs::create_dir(path)?;
    }
    let local = Identity::generate()?;
    let remote = Identity::generate()?;
    let (_listener, endpoint) = listen(dir.path(), &local, &remote)?;
    fs::write(app.join("out"), "from app")?;
    fs::write(app.join("private"), "never send")?;
    fs::write(server.join("in"), "from server")?;
    fs::write(server.join("ignored"), "never receive")?;
    let builder = || -> Result<_> {
        Ok(Client::builder(
            Identity::from_secret(*local.private())?,
            &endpoint,
            remote.public(),
            "project",
            &app,
        )
        .remote_root("server")
        .journal_directory(&journal)
        .ignore("ignored"))
    };
    let mut wrong_key = Client::builder(
        Identity::from_secret(*local.private())?,
        &endpoint,
        Identity::generate()?.public(),
        "project",
        &app,
    )
    .remote_root("server")
    .journal_directory(&journal)
    .build()?;
    assert!(wrong_key.sync_once().is_err());
    assert!(
        builder()?
            .remote_root("unauthorized")
            .build()?
            .sync_once()
            .is_err()
    );
    assert!(!app.join("in").exists() && !server.join("out").exists());
    assert!(fs::read_dir(&journal)?.next().is_none());

    let (tx, rx) = mpsc::channel();
    let mut client = builder()?
        .on_event(move |event| {
            if let Event::Change { change, .. } = event {
                tx.send((change.path.clone(), change.action)).unwrap();
            }
        })
        .build()?;
    assert_eq!(client.sync_once()?.conflicts, 0);
    // The SDK and the CLI must address the same durable cursor on a running peer.
    let config = dir.path().join("server.toml");
    let service = fileroach::service::SyncService::new(&config, true);
    let root = service.root("server")?;
    assert!(root.subscribe(LatestStatus).recv()?.active);
    let filter = ConfirmedChanges::new().path("in").consumer("sdk-to-cli");
    let batch = root.subscribe(filter.clone())?.recv()?;
    assert_eq!(batch.changes[0].path, "in");
    let replay = Command::new(env!("CARGO_BIN_EXE_fileroach"))
        .env("FILEROACH_STATE_DIR", dir.path().join("server-state"))
        .env("FILEROACH_SANDBOX_PEER", "1")
        .arg("--config")
        .arg(&config)
        .args([
            "watch",
            "--root",
            "server",
            "--path",
            "in",
            "--consumer",
            "sdk-to-cli",
            "--once",
            "--json",
        ])
        .output()?;
    assert!(replay.status.success(), "{:?}", replay.stderr);
    let delivery: serde_json::Value = serde_json::from_slice(&replay.stdout)?;
    assert_eq!(delivery["token"], batch.token);
    service.ack(&batch.token)?;
    root.forget(filter)?;

    let changes = [
        rx.recv_timeout(Duration::from_secs(5))?,
        rx.recv_timeout(Duration::from_secs(5))?,
    ];
    assert!(changes.contains(&("out".into(), Action::Send)));
    assert!(changes.contains(&("in".into(), Action::Receive)));
    assert_eq!(fs::read(app.join("in"))?, b"from server");
    assert_eq!(fs::read(server.join("out"))?, b"from app");
    assert!(!app.join("ignored").exists() && !server.join("private").exists());
    assert!(fs::read_dir(&journal)?.next().is_some());
    drop(client);

    fs::remove_file(app.join("out"))?;
    fs::write(server.join("in"), "updated")?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let mut client = builder()?.build()?.into_async();
    assert_eq!(executor.block_on(client.sync_once())?.conflicts, 0);
    assert!(!server.join("out").exists());
    assert_eq!(fs::read(app.join("in"))?, b"updated");
    fs::write(server.join("in"), "theirs")?;
    fs::write(app.join("in"), "mine")?;
    assert_eq!(executor.block_on(client.sync_once())?.conflicts, 1);
    assert_eq!(fs::read(server.join("in"))?, b"theirs");
    assert_eq!(fs::read(app.join("in"))?, b"mine");
    drop(client);

    for cancel_by_drop in [false, true] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut client = builder()?
            .on_event(move |event| {
                if let Event::Ready(s) = event {
                    let _ = tx.send(s.conflicts);
                }
            })
            .build()?
            .into_async();
        executor.block_on(async {
            let stop = client.stop_handle();
            let control = client.handle();
            let mut live = Box::pin(client.sync_live());
            tokio::select! {
                result = &mut live => panic!("live sync exited early: {result:?}"),
                ready = rx.recv() => assert_eq!(ready, Some(1)),
                _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("live sync timed out"),
            }
            if cancel_by_drop {
                drop(live);
                // The callback owns the only sender until the cancelled worker exits.
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(5), rx.recv())
                        .await
                        .unwrap(),
                    None
                );
                assert!(client.sync_once().await.is_err());
            } else {
                assert!(
                    control
                        .reconfigure()
                        .peer_key([0; 32])
                        .apply()
                        .await
                        .is_err()
                );
                control.reconfigure().history(true).apply().await.unwrap();
                tokio::select! {
                    result = &mut live => panic!("sync exited on reload: {result:?}"),
                    ready = rx.recv() => assert_eq!(ready, Some(1)),
                    _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("reload timed out"),
                }
                stop.stop();
                let _ = tokio::time::timeout(Duration::from_secs(5), live)
                    .await
                    .expect("worker did not stop");
            }
        });
    }
    Ok(())
}

#[test]
fn invalid_configuration_fails_before_connecting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let key = Identity::generate()?.public();
    let make = || {
        Client::builder(
            Identity::generate().unwrap(),
            "fileroach://localhost:1",
            key,
            "app",
            dir.path(),
        )
    };
    assert!(make().remote_root("bad/name").build().is_err());
    assert!(make().journal_directory(dir.path()).build().is_err());
    assert!(make().ignore("[").build().is_err());
    let mut client = make().direction(Direction::Receive).build()?;
    client.stop_handle().stop();
    assert!(
        client
            .sync_once()
            .unwrap_err()
            .to_string()
            .contains("stopped")
    );
    Ok(())
}

// Publish each fixture in one rename. A live scan can otherwise observe the
// empty file between create and write, which correctly aborts a changed upload.
fn save(root: &Path, name: &str, data: impl AsRef<[u8]>) -> Result<()> {
    let staged = root.parent().unwrap().join("staged");
    fs::write(&staged, data)?;
    fs::rename(staged, root.join(name))?;
    Ok(())
}

#[test]
fn live_reconfiguration_keeps_the_worker_and_replaces_policy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("app");
    let server = dir.path().join("server");
    let journal = dir.path().join("journal");
    for path in [&app, &server, &journal] {
        fs::create_dir(path)?;
    }
    let local = Identity::generate()?;
    let remote = Identity::generate()?;
    let (_listener, endpoint) = listen(dir.path(), &local, &remote)?;
    let (tx, rx) = mpsc::channel();
    let mut client = Client::builder(local, &endpoint, remote.public(), "project", &app)
        .remote_root("server")
        .journal_directory(&journal)
        .ignore("hidden")
        .history(false)
        .on_event(move |event| {
            if let Event::Ready(_) = event {
                let _ = tx.send(());
            }
        })
        .build()?;
    let handle = client.handle();
    let stop = client.stop_handle();
    let worker = std::thread::spawn(move || client.sync_live());
    let ready = || rx.recv_timeout(Duration::from_secs(8));
    ready()?;
    handle
        .reconfigure()
        .direction(Direction::Both)
        .history(false)
        .apply()?;
    assert!(
        handle
            .reconfigure()
            .direction(Direction::Receive)
            .peer_key([0; 32])
            .apply()
            .is_err()
    );
    assert!(
        handle
            .reconfigure()
            .journal_directory(&app)
            .apply()
            .is_err()
    );
    assert!(handle.reconfigure().endpoint("invalid").apply().is_err());
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    handle
        .reconfigure()
        .ignore("more")
        .direction(Direction::Send)
        .history(true)
        .apply()?;
    ready()?;
    assert!(app.join(".fileroach/history").exists());
    save(&server, "incoming", "later")?;
    save(&app, "hidden", "hidden")?;
    save(&app, "more", "more")?;
    save(&app, "outgoing", "now")?;
    for _ in 0..200 {
        if server.join("outgoing").exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read(server.join("outgoing"))?, b"now");
    assert!(!app.join("incoming").exists());
    assert!(!server.join("hidden").exists() && !server.join("more").exists());
    handle
        .reconfigure()
        .ignore_rules(["more"])
        .history(false)
        .direction(Direction::Both)
        .apply()?;
    ready()?;
    assert_eq!(fs::read(app.join("incoming"))?, b"later");
    assert_eq!(fs::read(server.join("hidden"))?, b"hidden");
    assert!(!server.join("more").exists());
    // Swap endpoint, identity, trusted peer, directory and journal in one transaction.
    let next = tempfile::tempdir()?;
    let other = next.path().join("app");
    let archive = next.path().join("journal");
    for path in [&other, &archive, &next.path().join("server")] {
        fs::create_dir(path)?;
    }
    let local = Identity::generate()?;
    let peer = Identity::generate()?;
    let (_second, address) = listen(next.path(), &local, &peer)?;
    fs::write(other.join("second"), "second")?;
    handle
        .reconfigure()
        .endpoint(address)
        .identity(local)
        .peer_key(peer.public())
        .local(other)
        .journal_directory(&archive)
        .apply()?;
    ready()?;
    assert_eq!(fs::read(next.path().join("server/second"))?, b"second");
    assert!(fs::read_dir(archive)?.next().is_some());
    assert!(!server.join("second").exists());
    let history = fileroach::History::open(&app, &[])?;
    assert!(history.status()?["last_revision"].is_string());
    drop(history);
    // A burst of edits can supersede connections still in setup. The final
    // callback must see the final policy without restarting the worker.
    let (last, applied) = mpsc::channel();
    for i in 0..8 {
        handle
            .reconfigure()
            .ignore(format!("intermediate-{i}").as_str())
            .apply()?;
    }
    handle
        .reconfigure()
        .ignore_rules(["last"])
        .on_event(move |event| {
            if let Event::Ready(_) = event {
                let _ = last.send(());
            }
        })
        .apply()?;
    applied.recv_timeout(Duration::from_secs(8))?;
    let racing = handle.clone();
    let change = std::thread::spawn(move || racing.reconfigure().history(true).apply());
    stop.stop();
    let _ = change.join().unwrap();
    let _ = worker.join().unwrap();
    assert!(handle.reconfigure().history(true).apply().is_err());
    Ok(())
}

#[test]
fn sdk_events_distinguish_checkpoints_initial_conflicts_and_live_updates() -> Result<()> {
    use SyncPhase::*;
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("app");
    let server = dir.path().join("server");
    let journal = dir.path().join("journal");
    for path in [&app, &server, &journal] {
        fs::create_dir(path)?;
    }
    let local = Identity::generate()?;
    let remote = Identity::generate()?;
    let (mut listener, endpoint) = listen(dir.path(), &local, &remote)?;
    let output = listener.0.stdout.take().unwrap();
    let (lines, cli) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let next_cli = |kind: &str| -> Result<serde_json::Value> {
        loop {
            let line = cli.recv_timeout(Duration::from_secs(5))?;
            let event: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(event["root"], "server");
            if event["type"] != "change" || kind == "change" {
                assert_eq!(event["type"], kind);
                return Ok(event);
            }
        }
    };
    fs::write(app.join("conflict"), "local")?;
    fs::write(server.join("conflict"), "remote")?;
    fs::write(server.join("data"), vec![42u8; 2_100_000])?;
    std::os::unix::fs::symlink("/outside", server.join("link"))?;

    let mut client = Client::builder(local, endpoint, [1; 32], "project", &app)
        .remote_root("server")
        .journal_directory(&journal)
        .build()?;
    let mut status = client.subscribe(LatestStatus)?;
    let mut events = client.subscribe(LiveEvents)?;
    assert!(client.subscribe(LiveEvents).is_err());
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let next_event = |events: &mut fileroach::EventSubscription| {
        executor.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap()
        })
    };
    assert_eq!(status.latest().phase, Connecting);
    assert!(client.sync_once().is_err());
    let failed = status.latest();
    assert_eq!(failed.root, "project");
    assert_eq!(failed.phase, Failed);
    assert!(failed.error.is_some());
    let control = client.handle();
    control.reconfigure().peer_key(remote.public()).apply()?;
    let report = client.sync_once()?;
    let idle = status.latest();
    assert!(idle.error.is_none());
    assert!(idle.staged_bytes >= 1_048_576);
    let mut ops = Vec::new();
    loop {
        match next_event(&mut events) {
            Event::Completed(s) => {
                assert_eq!(*idle, s);
                break;
            }
            Event::Change { root, change } if root == "project" && change.path == "data" => {
                ops.push("received")
            }
            Event::Checkpoint { root, .. } if root == "project" => ops.push("checkpoint"),
            Event::Ready(_) | Event::Gap { .. } => panic!("unexpected one-shot event"),
            _ => {}
        }
    }
    assert!(ops.contains(&"received") && ops.contains(&"checkpoint"));
    assert_eq!(idle.phase, Idle);
    assert_eq!(idle.conflicts, 1);
    assert_eq!(idle.blocker, report.blocker);
    assert_eq!(idle.skipped, report.skipped);
    assert_eq!(idle.blocker.as_ref().unwrap().path, "conflict");
    assert_eq!(idle.skipped.as_ref().unwrap().first_path, "link");

    let skipped = next_cli("skipped")?;
    assert_eq!(skipped["skipped"], serde_json::to_value(&idle.skipped)?);

    // Only the listener retains a checkpoint, so the SDK now receives progress
    // from its peer instead of coordinating the round itself.
    let fresh = dir.path().join("fresh-journal");
    fs::create_dir(&fresh)?;
    control.reconfigure().journal_directory(fresh).apply()?;
    let worker = std::thread::spawn(move || client.sync_live());
    let mut until = |matches: fn(&SyncStatus) -> bool| -> Result<_> {
        executor.block_on(async {
            Ok(tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let next = status.changed().await.expect("status closed");
                    assert_ne!(next.phase, Failed, "{next:?}");
                    if matches(&next) {
                        return next;
                    }
                }
            })
            .await?)
        })
    };
    let mut transition = || loop {
        match next_event(&mut events) {
            Event::Change { .. } | Event::Checkpoint { .. } => (),
            event => break event,
        }
    };
    let initial = until(|s| s.phase == Idle)?;
    assert_eq!(initial.conflicts, 1);
    assert_eq!(next_cli("root_ready")?["conflicts"], initial.conflicts);
    assert!(initial.skipped.is_some() && initial.blocker.is_some());
    fs::remove_file(server.join("link"))?;
    until(|s| s.phase == Idle && s.skipped.is_none())?;
    save(&app, "conflict", "remote")?;
    let resolved = until(|s| s.phase == Idle && s.conflicts == 0)?;
    assert_eq!(next_cli("conflicts")?["count"], resolved.conflicts);
    assert!(resolved.blocker.is_none() && resolved.skipped.is_none());
    assert!(matches!(transition(), Event::Ready(s) if s.conflicts == 1));
    assert!(matches!(transition(), Event::Conflicts(s) if s.conflicts == 0));
    // Short transfers can skip directly to the settled status.
    save(&server, "another", vec![7; 4096])?;
    until(|s| s.phase == Idle && s.staged_bytes >= 4096)?;
    control.reconfigure().history(true).apply()?;
    let history = until(|s| s.phase == Idle && s.history_revision.is_some())?;
    assert!(history.history_error.is_none());
    assert_eq!(next_cli("root_ready")?["conflicts"], history.conflicts);
    assert!(matches!(transition(), Event::Ready(_)));
    control.stop();
    let _ = worker.join().unwrap();
    until(|s| s.phase == Stopped)?;
    Ok(())
}

#[test]
fn a_blocked_handler_cannot_delay_sync_or_client_drop() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("app");
    let server = dir.path().join("server");
    fs::create_dir(&app)?;
    fs::create_dir(&server)?;
    fs::create_dir(dir.path().join("journal"))?;
    fs::write(app.join("sent"), "hello")?;
    let local = Identity::generate()?;
    let remote = Identity::generate()?;
    let (_listener, endpoint) = listen(dir.path(), &local, &remote)?;
    let (started, waiting) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let (completed, delivery) = mpsc::channel();
    let mut client = Client::builder(local, endpoint, remote.public(), "project", &app)
        .remote_root("server")
        .journal_directory(dir.path().join("journal"))
        .on_event(move |event| match event {
            Event::Change { .. } => {
                started.send(()).unwrap();
                let _ = blocked.recv_timeout(Duration::from_secs(15));
            }
            Event::Completed(s) => completed.send(s).unwrap(),
            _ => {}
        })
        .build()?;
    let (sent, done) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let report = client.sync_once();
        drop(client);
        let _ = sent.send(report);
    });
    waiting.recv_timeout(Duration::from_secs(5))?;
    let report = done.recv_timeout(Duration::from_secs(5))??;
    worker.join().unwrap();
    assert_eq!(fs::read(server.join("sent"))?, b"hello");
    assert!(delivery.try_recv().is_err());
    release.send(())?;
    assert_eq!(
        delivery.recv_timeout(Duration::from_secs(5))?.conflicts,
        report.conflicts
    );
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn watches_resume_confirmed_changes_and_isolate_consumers() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = dir.path().join("app");
    let server = dir.path().join("server");
    let journal = dir.path().join("journal");
    for path in [&app, &server, &journal] {
        fs::create_dir(path)?;
    }
    let local = Identity::generate()?;
    let remote = Identity::generate()?;
    let (_listener, endpoint) = listen(dir.path(), &local, &remote)?;
    let build = || -> Result<_> {
        Ok(Client::builder(
            Identity::from_secret(*local.private())?,
            &endpoint,
            remote.public(),
            "project",
            &app,
        )
        .remote_root("server")
        .journal_directory(&journal)
        .build()?
        .into_async())
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        let mut client = build()?;
        fs::write(server.join("file"), "first")?;
        client.sync_once().await?;
        assert_eq!(
            client.subscribe(LatestStatus)?.latest().phase,
            SyncPhase::Idle
        );
        let mut initial = client
            .subscribe(ConfirmedChanges::new().path("file").consumer("index"))
            .await?;
        let first = initial.next().await?;
        assert_eq!(first.changes.len(), 1);
        assert_eq!(first.changes[0].path, "file");
        let mut later = client
            .subscribe(
                ConfirmedChanges::new()
                    .path("file")
                    .consumer("publish")
                    .from_now(),
            )
            .await?;
        assert!(later.ack(&first.token).await.is_err());
        let mut all = client.handle().subscribe(ConfirmedChanges::new()).await?;
        fs::write(app.join("unrelated"), "other")?;
        client.sync_once().await?;
        assert_eq!(all.next().await?.changes[0].path, "unrelated");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), later.next())
                .await
                .is_err()
        );
        fs::write(server.join("file"), "second")?;
        // Surface a failed sync immediately instead of waiting on a delivery it cannot produce.
        let (_, second) = tokio::try_join!(client.sync_once(), later.next())?;
        assert_eq!(second.changes[0].path, "file");
        later.ack(&second.token).await?;
        later.ack(&second.token).await?;
        later.forget().await?;
        let stale = client.subscribe(ConfirmedChanges::new()).await?;
        all.forget().await?;
        let replacement = client.subscribe(ConfirmedChanges::new()).await?;
        assert!(stale.forget().await.is_err());
        replacement.forget().await?;
        drop(client);
        assert!(initial.next().await.is_err());
        // Reopen the authorized journal before dialing the server again.
        let client = build()?;
        let mut resumed = client
            .subscribe(ConfirmedChanges::new().path("file").consumer("index"))
            .await?;
        assert_eq!(resumed.next().await?.token, first.token);
        resumed.ack(&first.token).await?;
        let pending = resumed.next().await?;
        assert_ne!(pending.token, first.token);
        assert_eq!(pending.changes[0].path, "file");
        resumed.ack(&pending.token).await?;
        let pending = client.subscribe(ConfirmedChanges::new().consumer("late"));
        client.handle().reconfigure().history(true).apply().await?;
        assert!(pending.await.is_err());
        assert!(resumed.next().await.is_err());
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[test]
fn sandbox_approval_validates_all_roots_before_provisioning() -> Result<()> {
    use std::io::Write;
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let config = root.join("peer.toml");
    let state = root.join("state");
    let repo = root.join("repo");
    let reports = root.join("worker reports");
    fs::create_dir(&repo)?;
    fs::create_dir(&reports)?;
    let key = encode_public_key(Identity::generate()?.public());
    let approve = |name: &str, path: &Path| -> Result<_> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_fileroach"))
            .env("FILEROACH_STATE_DIR", &state)
            .args([
                "accept-bootstrap",
                "--port",
                "8080",
                "--sandbox",
                "--config",
            ])
            .arg(&config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let approval = serde_json::json!({
            "root": "repo", "directory": repo, "public_key": key,
            "additional": [{"root":name, "directory":path}]
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(approval.to_string().as_bytes())?;
        Ok(child.wait_with_output()?)
    };
    for (name, path) in [
        ("repo", &reports),
        ("reports", &repo),
        ("reports", &root.join("missing")),
    ] {
        assert!(!approve(name, path)?.status.success());
        assert!(!config.exists() && !state.exists());
    }
    let result = approve("reports", &reports)?;
    assert!(result.status.success(), "{:?}", result.stderr);
    let parsed: toml::Value = toml::from_str(&fs::read_to_string(config)?)?;
    assert_eq!(parsed["peers"].as_table().unwrap().len(), 1);
    assert_eq!(
        parsed["peers"]["other"]["public_key"].as_str(),
        Some(key.as_str())
    );
    for (name, path) in [("repo", repo), ("reports", reports)] {
        assert_eq!(parsed["roots"][name]["peer"].as_str(), Some("other"));
        assert_eq!(parsed["roots"][name]["local"].as_str(), path.to_str());
    }
    Ok(())
}

#[test]
fn multi_root_accepts_global_config_in_either_position() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for placement in ["before", "after", "missing"] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fileroach"));
        command.current_dir(dir.path());
        let config = ["--config", "project.toml"];
        if placement == "before" {
            command.args(config);
        }
        command.args([
            "bootstrap",
            "vercel",
            "sandbox",
            "--scope",
            "team",
            "--project",
            "app",
        ]);
        if placement == "after" {
            command.args(config);
        }
        // Stop at local validation, before any identity or network access.
        let output = command
            .args([
                "--local-dir",
                "missing-checkout",
                "--remote-dir",
                "/work",
                "--add-root",
                "out",
                "reports",
                "/reports",
            ])
            .output()?;
        let message = String::from_utf8(output.stderr)?;
        assert!(!output.status.success());
        if placement == "missing" {
            assert!(message.contains("--config FILE"), "{message}");
        } else {
            assert!(
                message.contains("open directory missing-checkout"),
                "{message}"
            );
        }
    }
    Ok(())
}
