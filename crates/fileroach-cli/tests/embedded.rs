use anyhow::{Context, Result};
use fileroach::{Action, Client, Direction, Event, Identity, encode_public_key};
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
            if let Event::Change(change) = event {
                tx.send((change.path.clone(), change.action)).unwrap();
            }
        })
        .build()?;
    assert_eq!(client.sync_once()?.conflicts, 0);
    let changes = rx.try_iter().collect::<Vec<_>>();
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
                if let Event::Ready { conflicts } = event {
                    let _ = tx.send(conflicts);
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
            if let Event::Ready { .. } = event {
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
    fs::write(server.join("incoming"), "later")?;
    fs::write(app.join("hidden"), "hidden")?;
    fs::write(app.join("more"), "more")?;
    fs::write(app.join("outgoing"), "now")?;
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
            if let Event::Ready { .. } = event {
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
