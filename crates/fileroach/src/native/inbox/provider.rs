//! Only the owner accesses the credential chain. Peers receive exact-key PUT URLs.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use std::{
    env,
    process::{Command, Stdio},
};

const BLOB: &str = "https://vercel.com/api/blob/";
const MAX_WIRE: usize = fileroach_core::MAX_DELIVERY + 65536;

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(20)))
        .tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(
                    rustls::ClientConfig::builder().crypto_provider().clone(),
                )
                .build(),
        )
        .build()
        .into()
}

fn encode(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            result.push(byte as char);
        } else {
            result.push_str(&format!("%{byte:02X}"));
        }
    }
    result
}
fn mac(key: &[u8], value: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), value.as_bytes())
        .as_ref()
        .to_vec()
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Session {
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
    expiration: String,
}

fn timestamp(seconds: u64) -> Result<String> {
    let time = seconds.try_into()?;
    // Both pointers reference stack storage for the duration of the call.
    let mut tm = std::mem::MaybeUninit::uninit();
    ensure!(
        !unsafe { libc::gmtime_r(&time, tm.as_mut_ptr()) }.is_null(),
        "invalid session time"
    );
    let tm = unsafe { tm.assume_init() };
    Ok(format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    ))
}
fn expiration(s: &str) -> Result<u64> {
    let utc = s
        .strip_suffix('Z')
        .or_else(|| s.strip_suffix("+00:00"))
        .context("expected UTC session expiration")?;
    let utc = utc.split('.').next().unwrap();
    ensure!(utc.len() == 19, "invalid session expiration");
    let value = std::ffi::CString::new(utc)?;
    // strptime populates a zero-initialized tm; timegm interprets it in UTC.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    ensure!(
        !unsafe { libc::strptime(value.as_ptr(), c"%Y-%m-%dT%H:%M:%S".as_ptr(), &mut tm) }
            .is_null(),
        "invalid session expiration"
    );
    Ok(unsafe { libc::timegm(&mut tm) }.try_into()?)
}
impl Session {
    fn load() -> Result<Self> {
        // A blocked profile helper must not hold the root lock indefinitely.
        // Credential output is small and never forwarded to diagnostics.
        let mut child = Command::new("aws")
            .args(["configure", "export-credentials", "--format", "process"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("run AWS CLI v2 credential chain")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait()?.is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("AWS credential chain timed out");
            }
            thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output()?;
        ensure!(out.status.success(), "AWS credential chain unavailable");
        let session: Self = serde_json::from_slice(&out.stdout)
            .map_err(|_| anyhow::anyhow!("S3 inbox requires expiring AWS session credentials"))?;
        ensure!(
            !session.session_token.is_empty(),
            "AWS session token required"
        );
        Ok(session)
    }

    fn presign(
        &self,
        host: &str,
        region: &str,
        key: &str,
        method: &str,
        now: u64,
        ttl: u64,
    ) -> Result<String> {
        let stamp = timestamp(now)?;
        let day = &stamp[..8];
        let scope = format!("{day}/{region}/s3/aws4_request");
        let (headers, names) = if method == "PUT" {
            (
                format!("host:{host}\nif-none-match:*\n"),
                "host%3Bif-none-match",
            )
        } else {
            (format!("host:{host}\n"), "host")
        };
        let query = format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={stamp}&X-Amz-Expires={ttl}&X-Amz-Security-Token={}&X-Amz-SignedHeaders={names}",
            encode(&format!("{}/{scope}", self.access_key_id)),
            encode(&self.session_token)
        );
        let request = format!(
            "{method}\n/{key}\n{query}\n{headers}\n{}\nUNSIGNED-PAYLOAD",
            names.replace("%3B", ";")
        );
        let message = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(request))
        );
        let mut signing = format!("AWS4{}", self.secret_access_key).into_bytes();
        for component in [day, region, "s3", "aws4_request"] {
            signing = mac(&signing, component);
        }
        Ok(format!(
            "https://{host}/{key}?{query}&X-Amz-Signature={}",
            hex::encode(mac(&signing, &message))
        ))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Delegation {
    delegation_token: String,
    client_signing_token: String,
    valid_until: u64,
}
impl Delegation {
    fn url(&self, key: &str) -> String {
        let canonical = format!(
            "operation=put\npathname={key}\nvercel-blob-add-random-suffix=false\nvercel-blob-allow-overwrite=false"
        );
        let sig = URL_SAFE_NO_PAD.encode(mac(self.client_signing_token.as_bytes(), &canonical));
        format!(
            "{BLOB}?pathname={key}&vercel-blob-add-random-suffix=false&vercel-blob-allow-overwrite=false&vercel-blob-delegation={}&vercel-blob-signature={sig}",
            encode(&self.delegation_token)
        )
    }
}

fn oidc() -> Result<String> {
    let token = if let Some(path) = env::var_os("VERCEL_OIDC_TOKEN_FILE") {
        fs::read_to_string(path)?
    } else {
        env::var("VERCEL_OIDC_TOKEN").context("Vercel OIDC token required")?
    };
    ensure!(
        token.trim().split('.').count() == 3,
        "expected Vercel OIDC token"
    );
    Ok(format!("Bearer {}", token.trim()))
}

impl Store {
    fn s3(&self, bucket: &str) -> Result<(String, String)> {
        let region = self
            .region
            .clone()
            .or_else(|| env::var("AWS_REGION").ok())
            .or_else(|| env::var("AWS_DEFAULT_REGION").ok())
            .context("set region for S3 inbox")?;
        ensure!(
            !region.is_empty()
                && region
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "invalid AWS region"
        );
        Ok((format!("{bucket}.s3.{region}.amazonaws.com"), region))
    }

    fn delegate(&self, until: u64, limit: usize) -> Result<Delegation> {
        let id = self
            .url
            .trim_start_matches("vercel-blob://")
            .trim_start_matches("store_");
        let body = serde_json::to_vec(
            &serde_json::json!({"operations":["put"],"validUntil":until*1000,"maximumSizeInBytes":limit}),
        )?;
        let mut response = client()
            .post(format!("{BLOB}signed-token"))
            .header("authorization", oidc()?)
            .header("x-vercel-blob-store-id", id)
            .header("x-api-version", "12")
            .header("content-type", "application/json")
            .send(&body)
            .map_err(|_| anyhow::anyhow!("Vercel delegation request failed"))?;
        ensure!(
            response.status().is_success(),
            "Vercel delegation returned {}",
            response.status()
        );
        let delegation: Delegation = serde_json::from_slice(
            &response
                .body_mut()
                .with_config()
                .limit(16384)
                .read_to_vec()?,
        )
        .map_err(|_| anyhow::anyhow!("invalid Vercel delegation"))?;
        ensure!(
            delegation.valid_until <= until * 1000,
            "Vercel grant exceeds requested lifetime"
        );
        Ok(delegation)
    }

    pub(super) fn issue(&self, prefix: &str) -> Result<Grant> {
        #[cfg(any(test, feature = "fault-injection"))]
        if std::env::var_os("FILEROACH_TEST_INBOX").is_some() {
            return Ok(Grant {
                prefix: prefix.into(),
                until: now()? + 86400,
                urls: vec!["test".into(); COUNT],
            });
        }
        let now = now()?;
        let mut until = now + 86400;
        let urls: Vec<String> = if let Some(bucket) = self.url.strip_prefix("s3://") {
            let (host, region) = self.s3(bucket)?;
            let session = Session::load()?;
            until = until.min(expiration(&session.expiration)?);
            ensure!(until > now + 120, "AWS session expires too soon");
            (0..COUNT)
                .map(|i| {
                    session.presign(&host, &region, &object(prefix, i), "PUT", now, until - now)
                })
                .collect::<Result<_>>()?
        } else {
            let delegation = self.delegate(until, MAX_WIRE)?;
            until = delegation.valid_until / 1000;
            ensure!(until > now + 120, "Vercel grant expires too soon");
            (0..COUNT)
                .map(|i| delegation.url(&object(prefix, i)))
                .collect()
        };
        ensure!(
            urls.iter().all(|s: &String| s.len() <= 8192),
            "provider issued oversized grants"
        );
        Ok(Grant {
            prefix: prefix.into(),
            until,
            urls,
        })
    }
}

// Reuse the TLS pool and AWS session for one catch-up pass. A long offline
// interval can leave hundreds of consecutive objects ready at once.
pub(super) struct Reader<'a> {
    store: &'a Store,
    agent: ureq::Agent,
    session: Mutex<Option<Session>>,
}
impl<'a> Reader<'a> {
    pub(super) fn new(store: &'a Store) -> Self {
        Self {
            store,
            agent: client(),
            session: Mutex::new(None),
        }
    }
    // A grant is an append-only sequence. Probe metadata without fetching
    // superseded file contents, without fetching object listings.
    pub(super) fn latest(&self, prefix: &str, start: usize) -> Result<Option<usize>> {
        if self.get(&object(prefix, start), true)?.is_none() {
            return Ok(None);
        }
        // A single pending save is common while a peer is intermittently connected.
        if start + 1 == COUNT || self.get(&object(prefix, start + 1), true)?.is_none() {
            return Ok(Some(start));
        }
        let (mut low, mut high) = (start + 1, COUNT);
        while high - low > 1 {
            let mid = (low + high) / 2;
            if self.get(&object(prefix, mid), true)?.is_some() {
                low = mid;
            } else {
                high = mid;
            }
        }
        Ok(Some(low))
    }

    pub(super) fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.get(key, false)
    }

    fn get(&self, key: &str, probe: bool) -> Result<Option<Vec<u8>>> {
        #[cfg(any(test, feature = "fault-injection"))]
        if let Some(path) = std::env::var_os("FILEROACH_TEST_INBOX") {
            let path = PathBuf::from(path).join(key);
            if probe {
                return Ok(path.try_exists()?.then(Vec::new));
            }
            #[cfg(test)]
            if let Ok(delay) = env::var("FR_INBOX_BENCH_GET_MS") {
                thread::sleep(Duration::from_millis(delay.parse()?));
            }
            return match fs::read(path) {
                Ok(data) => Ok(Some(data)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            };
        }
        let agent = &self.agent;
        let req = if let Some(bucket) = self.store.url.strip_prefix("s3://") {
            let (host, region) = self.store.s3(bucket)?;
            let now = now()?;
            let mut session = self.session.lock().unwrap();
            if session
                .as_ref()
                .is_none_or(|s| expiration(&s.expiration).unwrap_or_default() <= now + 60)
            {
                *session = Some(Session::load()?);
            }
            let url = session
                .as_ref()
                .unwrap()
                .presign(&host, &region, key, "GET", now, 60)?;
            agent.get(url)
        } else {
            let id = self
                .store
                .url
                .trim_start_matches("vercel-blob://")
                .trim_start_matches("store_");
            agent
                .get(format!(
                    "https://{}.private.blob.vercel-storage.com/{key}?cache=0",
                    id.to_ascii_lowercase()
                ))
                .header("authorization", oidc()?)
                .header("x-vercel-blob-store-id", id)
                .header("cache-control", "no-cache")
        };
        let req = if probe {
            req.header("range", "bytes=0-0")
        } else {
            req
        };
        let mut res = req
            .call()
            .map_err(|_| anyhow::anyhow!("inbox download failed"))?;
        if res.status() == 404 {
            return Ok(None);
        }
        if probe && (res.status() == 200 || res.status() == 206) {
            if res.status() == 206 {
                res.body_mut().with_config().limit(1).read_to_vec()?;
            }
            return Ok(Some(Vec::new()));
        }
        ensure!(res.status() == 200, "inbox GET returned {}", res.status());
        Ok(Some(
            res.body_mut()
                .with_config()
                .limit(MAX_WIRE as u64)
                .read_to_vec()?,
        ))
    }
}

// Never forward local credentials, follow redirects, or accept an arbitrary peer-selected host.
pub(super) fn upload(url: &str, key: &str, data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_WIRE, "delivery too large");
    #[cfg(any(test, feature = "fault-injection"))]
    if matches!(url, "test" | "test-timeout")
        && let Some(path) = std::env::var_os("FILEROACH_TEST_INBOX")
    {
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(PathBuf::from(path).join(key))?;
        file.write_all(data)?;
        file.sync_all()?;
        ensure!(url != "test-timeout", "lost upload response");
        return Ok(());
    }
    let request = client()
        .put(url)
        .header("content-type", "application/octet-stream");
    let request = if url.starts_with(&format!("{BLOB}?pathname={key}&")) {
        request
            .header("x-vercel-blob-access", "private")
            .header("x-api-version", "12")
    } else {
        let (host, path) = url
            .strip_prefix("https://")
            .and_then(|s| s.split_once('/'))
            .context("invalid grant")?;
        ensure!(
            host.strip_suffix(".amazonaws.com")
                .and_then(|name| name.split_once(".s3."))
                .is_some_and(|(bucket, region)| !bucket.is_empty()
                    && !region.is_empty()
                    && !region.contains('.'))
                && host
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b))
                && path.starts_with(&format!("{key}?")),
            "invalid S3 grant"
        );
        request.header("if-none-match", "*")
    };
    let res = request
        .send(data)
        .map_err(|_| anyhow::anyhow!("inbox upload failed"))?;
    ensure!(
        matches!(res.status().as_u16(), 200 | 201),
        "inbox PUT returned {}",
        res.status()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aws_cli_session_fixture() -> Result<()> {
        // AWS CLI v2 s3 presign with synthetic temporary credentials.
        let fake = Session {
            access_key_id: "EXAMPLE".into(),
            secret_access_key: "fictional".into(),
            session_token: "temporary+/".into(),
            expiration: "2026-12-20T21:26:15+00:00".into(),
        };
        let now = expiration(&fake.expiration)? - 3600;
        assert_eq!(timestamp(now)?, "20261220T202615Z");
        let sign = |method| {
            fake.presign(
                "fr-example.s3.us-west-2.amazonaws.com",
                "us-west-2",
                "fr1-sample-0000",
                method,
                now,
                3600,
            )
        };
        assert!(sign("GET")?.ends_with(
            "X-Amz-Signature=afce8ee72e5731e7444299ab1bcd8a653607bdce04c850621b8da4567e1f3c54"
        ));
        let grant = sign("PUT")?;
        assert!(grant.contains("X-Amz-SignedHeaders=host%3Bif-none-match"));
        assert!(!grant.contains("fictional"));
        assert!(
            serde_json::from_str::<Session>(r#"{"AccessKeyId":"a","SecretAccessKey":"b"}"#)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn vercel_sdk_fixture() {
        // @vercel/blob 2.4.0 presignUrl for a private, create-only PUT.
        let auth=Delegation{
            delegation_token:"eyJzdG9yZUlkIjoic3RvcmVfdGVzdCIsIm9wZXJhdGlvbnMiOlsicHV0Il0sInZhbGlkVW50aWwiOjIyMDAwMDAwMDAwMDB9.fixture".into(),
            client_signing_token:"fictional".into(),valid_until:2200000000000,
        };
        let url = auth.url("fr1-test-0000");
        assert!(url.ends_with("vercel-blob-signature=8ppEnhienJ__-gEnypAhqZhk4y2dPxLq6EuzkH_DgEM"));
        assert!(!url.contains("fictional"));
        assert!(url.contains("vercel-blob-allow-overwrite=false"));
    }
}

#[cfg(test)]
mod interop;
