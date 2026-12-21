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

    delivery.acknowledge_offer();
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
