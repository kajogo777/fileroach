use super::*;

#[test]
fn interrupted_offer_does_not_enable_offline_publish() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cursor");
    let cursor = Cursor {
        prefix: random()?,
        ..Default::default()
    };
    let prefix = cursor.prefix.clone();
    let mut delivery = Delivery {
        pending: Some((cursor, path.clone())),
        offered_until: Some(u64::MAX),
        ..Default::default()
    };
    delivery.persist_offer()?;
    let saved: Cursor = serde_json::from_reader(fs::File::open(&path)?)?;
    assert_eq!(saved.prefix, prefix);
    assert!(!delivery.established);
    assert_eq!(delivery.report().unwrap()["state"], "negotiating");

    delivery.acknowledge_offer()?;
    assert!(delivery.established);
    assert_eq!(delivery.report().unwrap()["state"], "ready");

    // Later progress must not reset an advanced receiver cursor.
    Cursor { next: 1, ..saved }.save(&path)?;
    delivery.persist_offer()?;
    let saved: Cursor = serde_json::from_reader(fs::File::open(path)?)?;
    assert_eq!(saved.next, 1);
    Ok(())
}

#[test]
fn failed_persistence_keeps_offer_pending() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut delivery = Delivery {
        pending: Some((Cursor::default(), dir.path().join("missing/cursor"))),
        ..Default::default()
    };
    assert!(delivery.persist_offer().is_err());
    assert!(delivery.pending.is_some());
    assert!(!delivery.established);
    Ok(())
}

#[test]
fn full_disk_during_cursor_write_preserves_last_checkpoint() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cursor");
    let mut cursor = Cursor {
        prefix: random()?,
        next: 2,
        ..Default::default()
    };
    cursor.save(&path)?;
    let err = Cursor::replace(&path, |writer| {
        writer.write_all(&[0; 16384])?;
        Err(io::Error::from_raw_os_error(libc::ENOSPC).into())
    })
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(libc::ENOSPC)
    );
    assert_eq!(fs::read_dir(dir.path())?.count(), 1);
    assert_eq!(Cursor::load(&path)?.unwrap().next, 2);
    cursor.next += 1;
    cursor.save(&path)?;
    assert_eq!(Cursor::load(&path)?.unwrap().next, 3);
    Ok(())
}

#[test]
fn atomic_replacement_does_not_release_the_stream_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cursor.sender");
    let lock = Cursor::lock(&path)?;
    Cursor::default().save(&path)?;
    assert!(Cursor::lock(&path).is_err());
    drop(lock);
    let _next = Cursor::lock(&path)?;
    Ok(())
}

#[test]
fn rejects_public_cursor_and_unavailable_resume() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cursor");
    let prefix = random()?;
    let unavailable = Grant {
        issued: 0,
        prefix: prefix.clone(),
        until: 0,
        urls: vec![],
        blob: None,
    };
    unavailable.validate(&prefix)?;
    assert!(unavailable.active(&prefix).is_err());
    for kind in [0, 1] {
        assert!(provider::upload(&unavailable, kind, b"test").is_err());
    }
    let cursor = Cursor {
        prefix,
        ..Default::default()
    };
    cursor.save(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert!(Cursor::load(&path).is_err());
    Ok(())
}

#[test]
fn renewal_requires_a_durable_sender_acknowledgment() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("receiver");
    let sender_file = dir.path().join("sender");
    let prefix = random()?;
    let before = now()? + 100;
    let until = before + 100;
    let cursor = || Cursor {
        prefix: prefix.clone(),
        until: before,
        ..Default::default()
    };
    cursor().save(&path)?;
    let mut receiver = Delivery {
        receiver_file: Some(path.clone()),
        prefix: Some(prefix.clone()),
        awaiting: Some(until),
        offered_until: Some(before),
        established: true,
        renewal: Some(Renewal::Offer(Grant {
            issued: now()?,
            prefix: prefix.clone(),
            until,
            urls: vec!["test".into(); 2],
            blob: None,
        })),
        ..Default::default()
    };
    let mut sender = Delivery {
        sender_file: Some(dir.path().join("missing/sender")),
        send: Some(cursor()),
        established: true,
        ..Default::default()
    };
    let grant = receiver.take_renewal()?;
    assert!(sender.accept(grant.clone()).is_err());
    assert!(sender.take_renewal()?.is_none());
    assert_eq!(sender.report().unwrap()["expires"], before);
    sender.sender_file = Some(sender_file.clone());
    sender.accept(grant)?;
    let reply = sender.take_renewal()?;
    assert_eq!(Cursor::load(&sender_file)?.unwrap().until, until);
    assert_eq!(Cursor::load(&path)?.unwrap().until, before);
    assert_eq!(receiver.report().unwrap()["expires"], before);
    receiver.accept(reply.clone())?;
    assert_eq!(Cursor::load(&path)?.unwrap().until, until);
    assert_eq!(receiver.report().unwrap()["expires"], until);
    assert!(receiver.accept(reply).is_err());
    Ok(())
}

#[test]
fn skewed_clocks_never_extend_a_grant_or_break_reloads() -> Result<()> {
    let prefix = random()?;
    let local = now()?;
    let grant = |issued, ttl| Grant {
        prefix: prefix.clone(),
        issued,
        until: issued + ttl,
        urls: vec!["test".into(); 2],
        blob: None,
    };
    let ahead = grant(local + 30, 86400).received(&prefix, local)?;
    assert_eq!(ahead.until, local + 86400);
    assert_eq!(
        grant(local - 30, 86400).received(&prefix, local)?.until,
        local + 86370
    );
    assert!(grant(local, 86401).received(&prefix, local).is_err());
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cursor");
    let future = grant(local + 600, 86400);
    let expires = future.until;
    Cursor {
        prefix,
        grant: Some(future),
        until: expires,
        ..Default::default()
    }
    .save(&path)?;
    assert_eq!(Cursor::load(&path)?.unwrap().until, expires);
    Ok(())
}
