use super::*;

#[test]
fn authenticated_recipient_and_slot() -> Result<()> {
    let a = Identity::generate()?;
    let b = Identity::generate()?;
    let other = Identity::generate()?;
    let data = vec![5; 130000];
    let encrypted = envelope(&a, &b.public(), "slot", &data, true)?;
    assert_eq!(envelope(&b, &a.public(), "slot", &encrypted, false)?, data);
    assert!(envelope(&other, &a.public(), "slot", &encrypted, false).is_err());
    assert!(envelope(&b, &other.public(), "slot", &encrypted, false).is_err());
    assert!(envelope(&b, &a.public(), "other", &encrypted, false).is_err());
    assert!(
        envelope(
            &b,
            &a.public(),
            "slot",
            &encrypted[..encrypted.len() - 1],
            false
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn config_inheritance() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for root in ["one", "two", "three"] {
        fs::create_dir(dir.path().join(root))?;
    }
    let config = format!(
        r#"inbox="personal"
[stores.personal]
url="s3://fr-test"
region="us-west-2"
[stores.work]
url="vercel-blob://example"
[peers.agent]
public_key="{}"
[roots.one]
peer="agent"
local="one"
[roots.two]
peer="agent"
local="two"
inbox="work"
[roots.three]
peer="agent"
local="three"
inbox=false
"#,
        crate::identity::encode_public_key(Identity::generate()?.public())
    );
    let parse = |s: &str| Config::parse(&dir.path().join("config"), s, true);
    let c = parse(&config)?;
    assert_eq!(c.store(&c.roots["one"]).unwrap().url, "s3://fr-test");
    assert_eq!(
        c.store(&c.roots["two"]).unwrap().url,
        "vercel-blob://example"
    );
    assert!(c.store(&c.roots["three"]).is_none());
    for bad in ["true", "\"missing\""] {
        assert!(parse(&config.replace("false", bad)).is_err());
    }
    assert!(parse(&config.replace("fr-test", "a/b")).is_err());
    Ok(())
}

#[test]
fn offline_roundtrip() -> Result<()> {
    run_isolated("offline_roundtrip", false)
}

#[test]
fn day_offline() -> Result<()> {
    run_isolated("day_offline", true)
}

fn run_isolated(test: &str, simulate_day: bool) -> Result<()> {
    if std::env::var_os("FR_INBOX_CHILD").is_none() {
        let tmp = tempfile::tempdir()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .arg("--exact")
            .arg(format!("native::inbox::tests::{test}"))
            .arg("--nocapture")
            .env("FR_INBOX_CHILD", "1")
            .env("FILEROACH_STATE_DIR", tmp.path())
            .env("FILEROACH_TEST_INBOX", tmp.path())
            .status()?;
        ensure!(status.success(), "{test} failed");
        return Ok(());
    }
    let bench = std::env::var("FR_INBOX_BENCH")
        .ok()
        .map(|v| v.parse::<u8>())
        .transpose()?;
    for (history, legacy) in [(false, false), (true, false), (false, true)] {
        let tmp = tempfile::tempdir()?;
        let setup =
            |name: &str, local: Arc<Identity>, peer: &Identity, inbox: bool| -> Result<Runtime> {
                let path = tmp.path().join(name);
                fs::create_dir_all(&path)?;
                let config = format!(
                    r#"history={history}
{}
[peers.agent]
public_key="{}"
[roots.test]
peer="agent"
local="{}"
ignore=[".env"]
"#,
                    if inbox {
                        "inbox='mine'\n[stores.mine]\nurl='s3://example'"
                    } else {
                        ""
                    },
                    crate::identity::encode_public_key(peer.public()),
                    name
                );
                Runtime::new(
                    Config::parse(&tmp.path().join("config"), &config, true)?,
                    local,
                    None,
                )
            };
        let a = Arc::new(Identity::generate()?);
        let b = Arc::new(Identity::generate()?);
        let owner = setup("owner", a.clone(), &b, true)?;
        let sender = setup("sender", b.clone(), &a, false)?;
        let src = tmp.path().join("sender");
        let dst = tmp.path().join("owner");
        if bench.is_some() {
            for i in 0..1000 {
                fs::write(src.join(i.to_string()), vec![i as u8; 4096])?;
            }
        }
        if bench.is_none() {
            for name in ["first", "second", "revert", "stable"] {
                fs::write(src.join(name), "before")?;
            }
        }
        fs::write(src.join("old"), "old")?;
        let connect = |owner: &Runtime| -> Result<()> {
            let (x, y) = UnixStream::pair()?;
            let events = Events::default();
            thread::scope(|s| -> Result<()> {
                let _worker = s.spawn(|| -> Result<bool> {
                    let ch = Channel::accept(x, &sender.identity, |k| k == &a.public())?;
                    sender.session(
                        "test",
                        ch,
                        Direction::Both,
                        sender.config.roots["test"].ignore.clone(),
                        SessionMode {
                            dialer: history,
                            once: false,
                        },
                        &events,
                    )
                });
                let _worker2 = s.spawn(|| -> Result<bool> {
                    let ch = Channel::dial(y, &owner.identity, &b.public())?;
                    owner.session(
                        "test",
                        ch,
                        Direction::Both,
                        owner.config.roots["test"].ignore.clone(),
                        SessionMode {
                            dialer: !history,
                            once: false,
                        },
                        &events,
                    )
                });
                struct StopOnExit<'a>(&'a Runtime);
                impl Drop for StopOnExit<'_> {
                    fn drop(&mut self) {
                        self.0.stop();
                    }
                }
                let _stop = StopOnExit(owner);
                let deadline = Instant::now() + Duration::from_secs(60);
                while owner.roots["test"].status.lock().unwrap().state != RootState::Connected
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(20));
                }
                let result = owner.roots["test"]
                    .flush()?
                    .context("not connected")?
                    .recv_timeout(Duration::from_secs(60));
                owner.roots["test"].delivery.lock().unwrap().renew = 1;
                sender.roots["test"]
                    .delivery
                    .lock()
                    .unwrap()
                    .send
                    .as_mut()
                    .unwrap()
                    .0
                    .until = 1;
                owner.inbox_tick("test");
                let deadline = Instant::now() + Duration::from_secs(3);
                while sender.roots["test"]
                    .delivery
                    .lock()
                    .unwrap()
                    .send
                    .as_ref()
                    .unwrap()
                    .0
                    .until
                    == 1
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(
                    sender.roots["test"]
                        .delivery
                        .lock()
                        .unwrap()
                        .send
                        .as_ref()
                        .unwrap()
                        .0
                        .until
                        > 1
                );
                ensure!(
                    matches!(result, Ok(Reply::Flushed { .. })),
                    "no live confirmation"
                );
                Ok(())
            })
        };
        connect(&owner)?;
        drop(owner);
        if simulate_day {
            let mut state = sender.roots["test"].delivery.lock().unwrap();
            let until = state.send.as_ref().unwrap().0.until;
            let start = until - 86400;
            let mut captured = BTreeMap::new();
            let mut live = BTreeMap::new();
            let mut last = 0;
            // Simulate writes every 30 seconds without changing the host clock.
            for elapsed in (0..86400).step_by(30) {
                let n = elapsed / 30;
                let file = format!("save-{}", n % 47);
                if n % 5 == 0 && live.remove(&file).is_some() {
                    fs::remove_file(src.join(&file))?;
                } else {
                    let value = elapsed.to_string();
                    fs::write(src.join(&file), &value)?;
                    live.insert(file, value);
                }
                if sender.publish("test", &mut state, false, start + elapsed)? {
                    captured.clone_from(&live);
                    last = elapsed;
                }
            }
            let used = state.send.as_ref().unwrap().1.next;
            eprintln!("automatic uploads={used}, last capture at {last}s");
            assert!(last >= 86400 - 1200, "automatic delivery stopped too early");
            assert_eq!(used, COUNT - 1);
            assert_eq!(state.report().unwrap()["state"], "flush_only");
            let receiver = setup("owner", a.clone(), &b, true)?;
            let check = |expected: &BTreeMap<String, String>| -> Result<()> {
                for i in 0..47 {
                    let name = format!("save-{i}");
                    let path = dst.join(&name);
                    if let Some(value) = expected.get(&name) {
                        assert_eq!(fs::read_to_string(path)?, *value);
                    } else {
                        assert!(!path.try_exists()?);
                    }
                }
                Ok(())
            };
            assert!(receiver.offline("test", true, true)?);
            check(&captured)?;
            fs::write(src.join("closing"), "finished")?;
            assert!(sender.publish("test", &mut state, true, until - 1)?);
            assert_eq!(state.report().unwrap()["state"], "exhausted");
            let full = sender
                .publish("test", &mut state, true, until - 1)
                .unwrap_err();
            assert_eq!(full.to_string(), "inbox grant exhausted");
            let expired = sender.publish("test", &mut state, true, until).unwrap_err();
            assert_eq!(expired.to_string(), "inbox grant expired");
            drop(state);
            drop(sender);
            fs::remove_dir_all(&src)?;
            assert!(receiver.offline("test", true, true)?);
            check(&live)?;
            assert_eq!(fs::read(dst.join("closing"))?, b"finished");
            return Ok(());
        }
        if let Some(count) = bench {
            ensure!((1..=120).contains(&count), "invalid benchmark file count");
            let mut sample = vec![];
            for i in 1..=120 {
                fs::write(src.join(((i - 1) % count).to_string()), vec![i; 65536])?;
                let start = Instant::now();
                assert!(sender.offline("test", false, true)?);
                sample.push(start.elapsed().as_micros());
            }
            drop(sender);
            fs::remove_dir_all(&src)?;
            let receiver = setup("owner", a.clone(), &b, true)?;
            let state = fileroach_core::state_directory()?;
            fs::write(state.join("ready"), "")?;
            let deadline = Instant::now() + Duration::from_secs(90);
            while !state.join("go").exists() {
                ensure!(Instant::now() < deadline, "benchmark coordinator timed out");
                thread::sleep(Duration::from_millis(10));
            }
            let start = Instant::now();
            assert!(receiver.offline("test", true, true)?);
            let micros = start.elapsed().as_micros();
            for file in 0..count {
                let latest = file + 1 + ((119 - file) / count) * count;
                assert_eq!(fs::read(dst.join(file.to_string()))?, vec![latest; 65536]);
            }
            println!(
                "INBOX_SAMPLE {}",
                serde_json::json!({"drain_us":micros,"capture_us":sample})
            );
            return Ok(());
        }
        let receiver = setup("owner", a.clone(), &b, true)?;
        let cursor_path = receiver.cursor_file("test")?;
        let cursor: Cursor = serde_json::from_slice(&fs::read(&cursor_path)?)?;
        assert!(cursor.indexed);
        let object_path = |slot| {
            fileroach_core::state_directory()
                .unwrap()
                .join(object(&cursor.prefix, slot))
        };
        if legacy {
            // Old cursors predate capability negotiation.
            let mut row: serde_json::Value = serde_json::from_slice(&fs::read(&cursor_path)?)?;
            row.as_object_mut().unwrap().remove("indexed");
            fs::write(&cursor_path, serde_json::to_vec(&row)?)?;
            sender.roots["test"]
                .delivery
                .lock()
                .unwrap()
                .send
                .as_mut()
                .unwrap()
                .1
                .indexed = false;
        }
        fs::write(src.join("first"), "updated")?;
        fs::write(src.join("second"), "updated")?;
        fs::write(src.join("revert"), "temporary")?;
        fs::remove_file(src.join("old"))?;
        fs::write(src.join(".env"), "excluded")?;
        fs::write(src.join("new"), vec![3; 130000])?;
        assert!(sender.inbox_due("test"));
        sender.inbox_tick("test");
        assert_eq!(
            sender.roots["test"]
                .delivery
                .lock()
                .unwrap()
                .send
                .as_ref()
                .unwrap()
                .1
                .next,
            1
        );
        fs::write(src.join("new"), "superseded")?;
        assert!(sender.offline("test", false, true)?);
        fs::write(src.join("revert"), "before")?;
        fs::write(src.join("new"), "final")?;
        let (client, _server) = UnixStream::pair()?;
        assert!(matches!(
            sender.handle(Request::Flush { root: None }, &client),
            Reply::InboxBarrier { drain: false, .. }
        ));
        // A reconnect can update the observed policy without replacing the
        // old inbox cursor or changing the settled manifest.
        let root = &receiver.config.roots["test"];
        let names = ("test", root.remote("test"));
        let source = fileroach_core::WatchSource::restore(
            &dst,
            &a.public(),
            &b.public(),
            names,
            &root.ignore,
            None,
        )?
        .context("missing watch source")?;
        let authorize = |direction, ignore| {
            source.clone().authorize(
                names,
                &root.ignore,
                b.public(),
                &fileroach_core::ObservedPeerPolicy { direction, ignore },
            )
        };
        let saved = fs::read(&cursor_path)?;
        authorize(Direction::Receive, root.ignore.clone())?;
        let error = receiver.offline("test", true, true).unwrap_err();
        assert_eq!(error.to_string(), "inbox receive blocked by peer policy");
        authorize(Direction::Both, vec!["new".into()])?;
        let error = receiver.offline("test", true, true).unwrap_err();
        assert_eq!(error.to_string(), "inbox policy changed");
        assert_eq!(fs::read(&cursor_path)?, saved);
        assert!(!dst.join("new").exists());
        assert_eq!(fs::read(dst.join("old"))?, b"old");
        authorize(Direction::Both, root.ignore.clone())?;
        if !legacy {
            fs::write(dst.join("revert"), "local edit")?;
            // The second slot has no surviving paths. Authenticating it would fail.
            fs::write(object_path(1), b"superseded")?;
            let required = fs::read(object_path(0))?;
            fs::write(object_path(0), b"broken")?;
            assert!(receiver.offline("test", true, true).is_err());
            assert!(!dst.join("new").exists());
            assert_eq!(fs::read(dst.join("old"))?, b"old");
            fs::write(object_path(0), required)?;
        }
        if !legacy && !history {
            assert!(receiver.offline("test", true, true)?);
            let mut interrupted: Cursor = serde_json::from_slice(&fs::read(&cursor_path)?)?;
            fs::write(src.join("new"), "intermediate")?;
            assert!(sender.offline("test", false, true)?);
            assert!(receiver.offline("test", true, true)?);
            assert_eq!(fs::read(dst.join("new"))?, b"intermediate");
            // Crash between installing slot 3 and advancing its cursor.
            interrupted.installing = Some(3);
            interrupted.save(&cursor_path)?;
            fs::write(src.join("new"), "final")?;
            assert!(sender.offline("test", false, true)?);
            receiver.reconcile_inbox("test", &root.ignore)?;
            assert_eq!(fs::read(dst.join("new"))?, b"final");
            // A clean drain followed by a revert to the actual live
            // ancestor. Planning against the intermediate copy would
            // otherwise propagate it back to the sender.
            fs::write(src.join("stable"), "intermediate")?;
            assert!(sender.offline("test", false, true)?);
            assert!(receiver.offline("test", true, true)?);
            assert_eq!(fs::read(dst.join("stable"))?, b"intermediate");
            fs::write(src.join("stable"), "before")?;
            assert!(sender.offline("test", false, true)?);
            // The latest sender edit never reached storage. Its previous
            // version was already installed, so the live ancestor must move.
            fs::write(src.join("first"), "drained")?;
            assert!(sender.offline("test", false, true)?);
            assert!(receiver.offline("test", true, true)?);
            assert_eq!(fs::read(dst.join("first"))?, b"drained");
            fs::write(src.join("first"), "before")?;
            fs::write(dst.join("second"), "receiver edit")?;
            connect(&receiver)?;
            for tree in [&src, &dst] {
                assert_eq!(fs::read(tree.join("first"))?, b"before");
                assert_eq!(fs::read(tree.join("second"))?, b"receiver edit");
            }
            assert_eq!(fs::read(dst.join("stable"))?, b"before");
            assert_eq!(fs::read(src.join("stable"))?, b"before");
            let fresh: Cursor = serde_json::from_slice(&fs::read(&cursor_path)?)?;
            assert_ne!(fresh.prefix, cursor.prefix);
            sender.roots["test"]
                .delivery
                .lock()
                .unwrap()
                .send
                .as_mut()
                .unwrap()
                .0
                .urls[0] = "test-timeout".into();
            fs::write(src.join("new"), "lost receipt")?;
            assert!(sender.offline("test", false, true).is_err());
            assert!(
                fileroach_core::state_directory()?
                    .join(object(&fresh.prefix, 0))
                    .exists()
            );
            fs::write(src.join("new"), "final")?;
            assert!(sender.offline("test", false, true).is_err());
            continue;
        }
        sender.roots["test"]
            .delivery
            .lock()
            .unwrap()
            .send
            .as_mut()
            .unwrap()
            .0
            .until = 1;
        fs::write(src.join("later"), "not delivered")?;
        assert!(sender.offline("test", false, true).is_err());
        drop(sender);
        fs::remove_dir_all(&src)?;
        fs::write(dst.join("old"), "local")?;
        let prior = fs::read(&cursor_path)?;
        assert!(receiver.offline("test", true, true).is_err());
        assert_eq!(fs::read(&cursor_path)?, prior);
        assert_eq!(fs::read(dst.join("old"))?, b"local");
        fs::write(dst.join("old"), "old")?;
        assert!(matches!(
            receiver.handle(Request::Drain { root: None }, &client),
            Reply::InboxBarrier { drain: true, .. }
        ));
        assert!(!dst.join("later").exists());
        assert!(!dst.join("old").exists());
        assert!(!dst.join(".env").exists());
        assert_eq!(fs::read(dst.join("new"))?, b"final");
        for name in ["first", "second"] {
            assert_eq!(fs::read(dst.join(name))?, b"updated");
        }
        if !legacy {
            assert_eq!(fs::read(dst.join("revert"))?, b"local edit");
            // Simulate a crash after installation but before the cursor rename.
            cursor.save(&cursor_path)?;
            assert!(receiver.offline("test", true, true)?);
            let resumed: Cursor = serde_json::from_slice(&fs::read(&cursor_path)?)?;
            assert_eq!(resumed.next, 3);
        }
        assert!(receiver.offline("test", true, true)?);
    }
    Ok(())
}
