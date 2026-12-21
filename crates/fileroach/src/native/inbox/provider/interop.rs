//! Opt-in provider checks. Production endpoint validation stays unchanged.
use super::*;
use std::process::Stdio;

#[test]
#[ignore = "requires Python botocore, optionally a disposable MinIO container"]
fn s3_interop() -> Result<()> {
    let mut server = Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/inbox_s3.py"
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = io::BufReader::new(server.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line)?;
    let (port, session): (Option<u16>, Session) =
        serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("local S3 setup failed"))?;
    let key = object(&random()?, 0);
    let (host, path) = match port {
        Some(port) => (format!("127.0.0.1:{port}"), format!("fr-test/{key}")),
        None => ("fr-test.s3.us-east-1.amazonaws.com".into(), key.clone()),
    };
    let time = now()?;
    let sign = |method| session.presign(&host, "us-east-1", &path, method, time, 120);
    let plain = b"fileroach temporary test data";

    let mut input = server.stdin.take().unwrap();
    serde_json::to_writer(
        &mut input,
        &(
            sign("PUT")?,
            sign("GET")?,
            session.presign(&host, "us-east-1", &path, "PUT", time - 180, 120)?,
            hex::encode(plain),
        ),
    )?;
    drop(input);
    let mut received = Vec::new();
    output.read_to_end(&mut received)?;
    ensure!(server.wait()?.success(), "S3 interoperability failed");
    assert_eq!(received, plain);
    Ok(())
}
#[test]
fn require_immutable_receipts() {
    for bad in ["", "null"] {
        assert!(version(bad).is_err());
    }
    for bad in ["fr2-other-x", "a-../b", "a-", "a-x?y"] {
        assert!(validate_path("a", bad).is_err());
    }
    assert!(validate_path("a", "a-xyz012").is_ok());
}

#[test]
fn pagination_checks_empty_pages_and_full_continuation_state() -> Result<()> {
    let mut pages = Pagination::new();
    let stopped = AtomicBool::new(false);
    pages.check(&stopped)?;
    pages.advance("first", "same-version")?;
    pages.advance("second", "same-version")?;
    assert!((0..12).any(|i| pages.advance("", ["a", "b", "c"][i % 3]).is_err()));
    stopped.store(true, Ordering::Release);
    assert!(pages.check(&stopped).is_err());
    pages.remaining = Duration::ZERO;
    assert!(pages.check(&AtomicBool::new(false)).is_err());
    Ok(())
}
