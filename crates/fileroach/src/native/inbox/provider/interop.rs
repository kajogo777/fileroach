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
    let sender = Identity::generate()?;
    let owner = Identity::generate()?;
    let key = object(&random()?, 0);
    let (host, path) = match port {
        Some(port) => (format!("127.0.0.1:{port}"), format!("fr-test/{key}")),
        None => ("fr-test.s3.us-east-1.amazonaws.com".into(), key.clone()),
    };
    let time = now()?;
    let sign = |method| session.presign(&host, "us-east-1", &path, method, time, 120);
    let plain = b"fileroach temporary test data";
    let sealed = envelope(&sender, &owner.public(), &key, plain, true)?;
    let mut input = server.stdin.take().unwrap();
    serde_json::to_writer(
        &mut input,
        &(
            sign("PUT")?,
            sign("GET")?,
            session.presign(&host, "us-east-1", &path, "PUT", time - 180, 120)?,
            hex::encode(sealed),
        ),
    )?;
    drop(input);
    let mut received = Vec::new();
    output.read_to_end(&mut received)?;
    ensure!(server.wait()?.success(), "S3 interoperability failed");
    assert_eq!(
        envelope(&owner, &sender.public(), &key, &received, false)?,
        plain
    );
    Ok(())
}

#[test]
#[ignore = "writes one encrypted object to an explicitly selected private test store"]
fn vercel_private_roundtrip() -> Result<()> {
    ensure!(
        env::var_os("FILEROACH_TEST_INBOX").is_none(),
        "local fixture enabled"
    );
    let id = env::var("FILEROACH_VERCEL_TEST_STORE")?;
    let store = Store {
        url: format!("vercel-blob://{id}"),
        region: None,
    };
    store.validate()?;
    let prefix = random()?;
    let key = object(&prefix, 0);
    let owner = Identity::generate()?;
    let sender = Identity::generate()?;
    let grant = store.issue(&prefix)?;
    let reader = Reader::new(&store);
    ensure!(reader.read(&key)?.is_none(), "unexpected existing object");
    let data = b"fileroach private temporary fixture";
    let wire = envelope(&sender, &owner.public(), &key, data, true)?;
    eprintln!("Temporary test key {key}");
    let result = (|| -> Result<()> {
        // Use the signature for slot 1 against the still-empty slot 0.
        // Even an unexpected success is confined to the cleanup key.
        let wrong = grant.urls[1].replace(&object(&prefix, 1), &key);
        let put = |url: &str| {
            client()
                .put(url)
                .header("content-type", "application/octet-stream")
                .header("x-vercel-blob-access", "private")
                .header("x-api-version", "12")
                .send(&wire)
                .map_err(|_| anyhow::anyhow!("test PUT request failed"))
        };
        let refusal = put(&wrong)?.status().as_u16();
        ensure!(
            matches!(refusal, 401 | 403),
            "unexpected wrong-key status {refusal}"
        );
        let short = store.delegate(now()? + 4, MAX_WIRE)?;
        let small = store.delegate(now()? + 120, wire.len() - 1)?;
        let check_denial = |url: &str, reason: &str| -> Result<()> {
            let mut response = put(url)?;
            let status = response.status().as_u16();
            let body: serde_json::Value = serde_json::from_slice(
                &response
                    .body_mut()
                    .with_config()
                    .limit(8192)
                    .read_to_vec()?,
            )
            .map_err(|_| anyhow::anyhow!("unexpected {reason} response ({status})"))?;
            let message = body
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            ensure!(
                status == 403 && message.contains(reason),
                "unconfirmed {reason} denial ({status})"
            );
            Ok(())
        };
        check_denial(&small.url(&key), "length")?;
        let expires = short.valid_until / 1000;
        thread::sleep(Duration::from_secs((expires + 2).saturating_sub(now()?)));
        check_denial(&short.url(&key), "expired")?;
        let renewed = store.issue(&prefix)?;
        ensure!(
            renewed.until > grant.until,
            "grant lifetime did not advance"
        );
        // Cut the connection after half the ciphertext. The receiver must
        // never observe a partial object or lose the slot to an aborted PUT.
        let mut interrupted = Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../tests/inbox_interrupted.py"
            ))
            .stdin(Stdio::piped())
            .spawn()?;
        serde_json::to_writer(
            interrupted.stdin.take().unwrap(),
            &(&renewed.urls[0], hex::encode(&wire)),
        )?;
        ensure!(
            interrupted.wait()?.success(),
            "interrupted upload fixture failed"
        );
        ensure!(
            reader.read(&key)?.is_none(),
            "partial upload became visible"
        );
        upload(&renewed.urls[0], &key, &wire)?;
        let mut duplicate = put(&grant.urls[0])?;
        let status = duplicate.status().as_u16();
        let body: serde_json::Value = serde_json::from_slice(
            &duplicate
                .body_mut()
                .with_config()
                .limit(8192)
                .read_to_vec()?,
        )
        .map_err(|_| anyhow::anyhow!("unexpected duplicate response ({status})"))?;
        ensure!(
            status == 400
                && body.pointer("/error/code").and_then(|v| v.as_str()) == Some("bad_request")
                && body
                    .pointer("/error/message")
                    .and_then(|v| v.as_str())
                    .is_some_and(|m| m.to_ascii_lowercase().contains("already exists")),
            "unconfirmed duplicate refusal ({status})"
        );
        let read = client()
            .get(&grant.urls[0])
            .call()
            .map_err(|_| anyhow::anyhow!("test GET request failed"))?;
        ensure!(
            matches!(read.status().as_u16(), 401 | 403 | 405),
            "unexpected PUT-only GET status {}",
            read.status()
        );
        ensure!(reader.latest(&prefix, 0)? == Some(0), "incorrect head");
        let bytes = reader.read(&key)?.context("missing test object")?;
        ensure!(bytes == wire, "object changed");
        ensure!(
            envelope(&owner, &sender.public(), &key, &bytes, false)? == data,
            "unexpected decrypted payload"
        );
        Ok(())
    })();
    // Only delete this run's unique key, even after a lost upload response.
    if result.is_err() && reader.read(&key).is_ok_and(|item| item.is_none()) {
        return result;
    }
    let store_id = id.trim_start_matches("store_");
    let url = format!(
        "https://{}.private.blob.vercel-storage.com/{key}",
        store_id.to_ascii_lowercase()
    );
    let response = client()
        .post(format!("{BLOB}delete"))
        .header("authorization", oidc()?)
        .header("x-vercel-blob-store-id", store_id)
        .header("x-api-version", "12")
        .header("content-type", "application/json")
        .send(serde_json::to_vec(&serde_json::json!({"urls":[url]}))?)
        .map_err(|_| anyhow::anyhow!("cleanup failed for {key}"))?;
    ensure!(
        response.status().is_success() && reader.read(&key)?.is_none(),
        "check cleanup for {key}"
    );
    result
}
