//! Only the owner accesses the credential chain. Peers receive exact-key PUT URLs.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::hmac;
use std::{
    env,
    process::{Command, Stdio},
};

const BLOB: &str = "https://vercel.com/api/blob/";
const MAX_WIRE: usize = stream::PART + 65536;

// Only a fault-injection build can use the disposable, loopback-only MinIO fixture.
fn minio() -> Option<String> {
    #[cfg(feature = "fault-injection")]
    if let Ok(port) = env::var("FILEROACH_MINIO_PORT")
        && let Ok(port) = port.parse::<u16>()
    {
        return Some(format!("127.0.0.1:{port}"));
    }
    None
}

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(minio().is_none())
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(90)))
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
impl Drop for Session {
    fn drop(&mut self) {
        self.access_key_id.zeroize();
        self.secret_access_key.zeroize();
        self.session_token.zeroize();
    }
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
        let credentials = Zeroizing::new(out.stdout);
        ensure!(out.status.success(), "AWS credential chain unavailable");
        let session: Self = serde_json::from_slice(&credentials)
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
        let (key, extra) = key.split_once('?').unwrap_or((key, ""));
        let extra = if extra.is_empty() {
            String::new()
        } else {
            format!("&{extra}")
        };
        let local = minio().as_deref() == Some(host);
        let scheme = if local { "http" } else { "https" };
        let key = if local {
            format!("fr-test/{key}")
        } else {
            key.to_owned()
        };
        let query = Zeroizing::new(format!(
            "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={stamp}&X-Amz-Expires={ttl}&X-Amz-Security-Token={}&X-Amz-SignedHeaders=host{extra}",
            encode(&format!("{}/{scope}", self.access_key_id)),
            encode(&self.session_token)
        ));
        let query = query.as_str();
        let request = Zeroizing::new(format!(
            "{method}\n/{key}\n{query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD"
        ));
        let message = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex::encode(Sha256::digest(request.as_bytes()))
        );
        let mut signing = Zeroizing::new(format!("AWS4{}", self.secret_access_key).into_bytes());
        for component in [day, region, "s3", "aws4_request"] {
            signing = Zeroizing::new(mac(&signing, component));
        }
        Ok(format!(
            "{scheme}://{host}/{key}?{query}&X-Amz-Signature={}",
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
impl Drop for Delegation {
    fn drop(&mut self) {
        self.delegation_token.zeroize();
        self.client_signing_token.zeroize();
    }
}
impl Delegation {
    fn url(&self, key: &str) -> String {
        let canonical = format!(
            "operation=put\npathname={key}\nvercel-blob-add-random-suffix=true\nvercel-blob-allow-overwrite=false"
        );
        let sig = URL_SAFE_NO_PAD.encode(mac(self.client_signing_token.as_bytes(), &canonical));
        format!(
            "{BLOB}?pathname={key}&vercel-blob-add-random-suffix=true&vercel-blob-allow-overwrite=false&vercel-blob-delegation={}&vercel-blob-signature={sig}",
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
    let token = Zeroizing::new(token);
    ensure!(
        token.trim().split('.').count() == 3,
        "expected Vercel OIDC token"
    );
    Ok(format!("Bearer {}", token.trim()))
}

impl Store {
    fn id(&self) -> &str {
        self.url
            .trim_start_matches("vercel-blob://")
            .trim_start_matches("store_")
    }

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
        if let Some(host) = minio() {
            ensure!(bucket == "fr-test", "invalid test bucket");
            return Ok((host, region));
        }
        Ok((format!("{bucket}.s3.{region}.amazonaws.com"), region))
    }

    fn delegate(&self, key: &str, until: u64, limit: usize) -> Result<Delegation> {
        let id = self
            .url
            .trim_start_matches("vercel-blob://")
            .trim_start_matches("store_");
        let body = serde_json::to_vec(
            &serde_json::json!({"pathname":key,"operations":["put"],"validUntil":until*1000,"maximumSizeInBytes":limit}),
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
        let delegation: Delegation = serde_json::from_slice(&Zeroizing::new(
            response
                .body_mut()
                .with_config()
                .limit(16384)
                .read_to_vec()?,
        ))
        .map_err(|_| anyhow::anyhow!("invalid Vercel delegation"))?;
        ensure!(
            delegation.valid_until <= until * 1000,
            "Vercel grant exceeds requested lifetime"
        );
        Ok(delegation)
    }

    pub(super) fn issue(&self, prefix: &str) -> Result<Grant> {
        #[cfg(feature = "fault-injection")]
        if let Some(path) = env::var_os("FILEROACH_TEST_PREFIX_LOG") {
            writeln!(
                fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .open(path)?,
                "{prefix}"
            )?;
        }
        #[cfg(any(test, feature = "fault-injection"))]
        if std::env::var_os("FILEROACH_TEST_INBOX").is_some() {
            #[cfg(feature = "fault-injection")]
            if let Ok(delay) = env::var("FILEROACH_TEST_GRANT_DELAY_SECONDS") {
                thread::sleep(Duration::from_secs(delay.parse::<u64>()?.min(60)));
            }
            #[cfg(feature = "fault-injection")]
            if env::var_os("FILEROACH_TEST_GRANT_UNAVAILABLE").is_some() {
                bail!("test grant unavailable");
            }
            let issued = now()?;
            return Ok(Grant {
                prefix: prefix.into(),
                issued,
                until: issued + 86400,
                urls: vec!["test".into(); 2],
                blob: None,
            });
        }
        let now = now()?;
        let mut until = now + 86400;
        let urls: Vec<String> = if let Some(bucket) = self.url.strip_prefix("s3://") {
            let (host, region) = self.s3(bucket)?;
            let session = Session::load()?;
            until = until.min(expiration(&session.expiration)?);
            ensure!(until > now + 120, "AWS session expires too soon");
            (0..2)
                .map(|i| {
                    session.presign(&host, &region, &object(prefix, i), "PUT", now, until - now)
                })
                .collect::<Result<_>>()?
        } else {
            let mut urls = Vec::new();
            for (i, limit) in [MAX_WIRE, stream::MAX_COMMIT].into_iter().enumerate() {
                let key = object(prefix, i);
                let delegation = self.delegate(&key, until, limit)?;
                until = until.min(delegation.valid_until / 1000);
                ensure!(until > now + 120, "Vercel grant expires too soon");
                urls.push(delegation.url(&key));
            }
            urls
        };
        ensure!(
            urls.iter().all(|s: &String| s.len() <= 8192),
            "provider issued oversized grants"
        );
        Ok(Grant {
            prefix: prefix.into(),
            issued: now,
            until,
            urls,
            blob: self
                .url
                .strip_prefix("vercel-blob://")
                .map(|_| self.id().to_ascii_lowercase()),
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
// Brent's cycle detector retains a single complete continuation state.
// Bound time spent waiting for listing responses independently of GETs.
struct Pagination {
    anchor: Option<(String, String)>,
    power: usize,
    distance: usize,
    remaining: Duration,
}
impl Pagination {
    fn new() -> Self {
        Self {
            anchor: None,
            power: 1,
            distance: 0,
            remaining: Duration::from_secs(300),
        }
    }
    fn check(&self, stopped: &AtomicBool) -> Result<()> {
        ensure!(!stopped.load(Ordering::Acquire), "root retired");
        ensure!(!self.remaining.is_zero(), "inbox listing timed out");
        Ok(())
    }
    fn advance(&mut self, key: &str, cursor: &str) -> Result<()> {
        ensure!(
            !cursor.is_empty() && cursor.len() <= 8192,
            "invalid inbox listing cursor"
        );
        self.distance += 1;
        if let Some((k, c)) = &self.anchor {
            ensure!(key != k || cursor != c, "cyclic inbox listing");
        }
        if self.distance == self.power {
            self.anchor = Some((key.to_owned(), cursor.to_owned()));
            self.distance = 0;
            self.power = self.power.saturating_mul(2);
        }
        Ok(())
    }
}

impl<'a> Reader<'a> {
    pub(super) fn new(store: &'a Store) -> Self {
        Self {
            store,
            agent: client(),
            session: Mutex::new(None),
        }
    }
    fn signed(&self, bucket: &str, key: &str) -> Result<String> {
        let (host, region) = self.store.s3(bucket)?;
        let now = now()?;
        let mut session = self.session.lock().unwrap();
        if session
            .as_ref()
            .is_none_or(|s| expiration(&s.expiration).unwrap_or_default() <= now + 60)
        {
            *session = Some(Session::load()?);
        }
        session
            .as_ref()
            .unwrap()
            .presign(&host, &region, key, "GET", now, 60)
    }

    fn blob(&self, url: String) -> Result<ureq::RequestBuilder<ureq::typestate::WithoutBody>> {
        Ok(self
            .agent
            .get(url)
            .header("authorization", oidc()?)
            .header("x-vercel-blob-store-id", self.store.id())
            .header("x-api-version", "12")
            .header("cache-control", "no-cache"))
    }

    pub(super) fn read(&self, key: &str, receipt: &str, limit: usize) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.read_into(key, receipt, limit, &mut bytes)?;
        Ok(bytes)
    }
    pub(super) fn read_into(
        &self,
        key: &str,
        receipt: &str,
        limit: usize,
        bytes: &mut Vec<u8>,
    ) -> Result<()> {
        bytes.clear();
        let mut read = |source: &mut dyn Read| -> Result<()> {
            bytes.reserve_exact(limit + 1);
            source.take(limit as u64 + 1).read_to_end(bytes)?;
            ensure!(bytes.len() <= limit, "oversized object");
            Ok(())
        };
        #[cfg(any(test, feature = "fault-injection"))]
        if let Some(dir) = env::var_os("FILEROACH_TEST_INBOX") {
            validate_path(key, receipt)?;
            let file = fs::File::open(PathBuf::from(dir).join(receipt))?;
            ensure!(file.metadata()?.len() <= limit as u64, "oversized object");
            return read(&mut &file);
        }
        let req = if let Some(bucket) = self.store.url.strip_prefix("s3://") {
            version(receipt)?;
            self.agent
                .get(self.signed(bucket, &format!("{key}?versionId={}", encode(receipt)))?)
        } else {
            validate_path(key, receipt)?;
            self.blob(format!(
                "https://{}.private.blob.vercel-storage.com/{receipt}?cache=0",
                self.store.id().to_ascii_lowercase()
            ))?
        };
        let mut res = req
            .call()
            .map_err(|_| anyhow::anyhow!("inbox download failed"))?;
        ensure!(res.status() == 200, "inbox GET returned {}", res.status());
        if self.store.url.starts_with("s3://") {
            ensure!(
                res.headers()
                    .get("x-amz-version-id")
                    .is_some_and(|h| h == receipt),
                "wrong S3 version"
            );
        }
        read(&mut res.body_mut().as_reader())
    }

    // A cursor is scoped to this pass. Concurrent Blob writes can land before it.
    pub(super) fn list(
        &self,
        key: &str,
        stopped: &AtomicBool,
        mut visit: impl FnMut(&str) -> Result<()>,
    ) -> Result<()> {
        #[cfg(any(test, feature = "fault-injection"))]
        if let Some(dir) = env::var_os("FILEROACH_TEST_INBOX") {
            for entry in fs::read_dir(dir)? {
                ensure!(!stopped.load(Ordering::Acquire), "root retired");
                let name = entry?.file_name();
                if let Some(path) = name.to_str().filter(|p| p.starts_with(key)) {
                    validate_path(key, path)?;
                    visit(path)?;
                }
            }
            return Ok(());
        }
        let mut cursor = String::new();
        let mut key_marker = String::new();
        let mut pages = Pagination::new();
        loop {
            pages.check(stopped)?;
            let started = Instant::now();
            let bucket = self.store.url.strip_prefix("s3://");
            let req = if let Some(bucket) = bucket {
                // Query parameters follow the uppercase SigV4 fields in byte order.
                let marker = if cursor.is_empty() {
                    String::new()
                } else {
                    format!("key-marker={}&", encode(&key_marker))
                };
                let version = if cursor.is_empty() {
                    String::new()
                } else {
                    format!("version-id-marker={}&", encode(&cursor))
                };
                let query = format!("?{marker}max-keys=128&prefix={key}&{version}versions=");
                self.agent.get(self.signed(bucket, &query)?)
            } else {
                let more = if cursor.is_empty() {
                    String::new()
                } else {
                    format!("&cursor={}", encode(&cursor))
                };
                self.blob(format!("{BLOB}?prefix={key}&limit=128{more}"))?
            };
            let mut res = req
                .call()
                .map_err(|_| anyhow::anyhow!("inbox listing failed"))?;
            ensure!(res.status() == 200, "inbox list returned {}", res.status());
            let bytes = res
                .body_mut()
                .with_config()
                .limit(1024 * 1024)
                .read_to_vec()?;
            pages.remaining = pages.remaining.saturating_sub(started.elapsed());
            pages.check(stopped)?;
            let next = if bucket.is_some() {
                let page: Versions = quick_xml::de::from_reader(bytes.as_slice())
                    .context("invalid S3 version listing")?;
                for item in page.version {
                    ensure!(item.key == key, "unexpected S3 key");
                    version(&item.version_id)?;
                    visit(&item.version_id)?;
                }
                if !page.is_truncated {
                    return Ok(());
                }
                // Continuation markers are opaque. MinIO may append cache metadata.
                // Keep the signed prefix fixed and validate every returned object.
                key_marker = page.next_key_marker.context("missing S3 key marker")?;
                ensure!(
                    !key_marker.is_empty() && key_marker.len() <= 8192,
                    "invalid S3 key marker"
                );
                page.next_version_id_marker
            } else {
                let page: Blobs = serde_json::from_slice(&bytes)?;
                for item in page.blobs {
                    validate_path(key, &item.pathname)?;
                    visit(&item.pathname)?;
                }
                if !page.has_more {
                    return Ok(());
                }
                page.cursor
            }
            .context("missing inbox listing cursor")?;
            pages.advance(&key_marker, &next)?;
            cursor = next;
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Versions {
    #[serde(default)]
    version: Vec<Version>,
    is_truncated: bool,
    next_key_marker: Option<String>,
    next_version_id_marker: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Version {
    key: String,
    version_id: String,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Blobs {
    blobs: Vec<Blob>,
    has_more: bool,
    cursor: Option<String>,
}
#[derive(Deserialize)]
struct Blob {
    pathname: String,
    url: String,
}

fn validate_path(key: &str, path: &str) -> Result<()> {
    ensure!(
        path.strip_prefix(key)
            .and_then(|s| s.strip_prefix('-'))
            .is_some_and(|r| !r.is_empty()
                && r.len() <= 128
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))),
        "invalid private object path"
    );
    Ok(())
}
fn version(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty() && id != "null" && id.len() <= 1024,
        "S3 bucket must have versioning enabled"
    );
    Ok(())
}

pub(super) fn upload(grant: &Grant, kind: usize, data: &[u8]) -> Result<String> {
    let key = object(&grant.prefix, kind);
    ensure!(now()? < grant.until, "inbox grant expired");
    let url = grant.urls.get(kind).context("missing inbox upload URL")?;
    ensure!(
        data.len()
            <= if kind == 0 {
                MAX_WIRE
            } else {
                stream::MAX_COMMIT
            },
        "oversized upload"
    );
    #[cfg(any(test, feature = "fault-injection"))]
    if matches!(url.as_str(), "test" | "test-timeout")
        && let Some(path) = env::var_os("FILEROACH_TEST_INBOX")
    {
        let receipt = format!("{key}-{}", random()?);
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(PathBuf::from(path).join(&receipt))?;
        file.write_all(data)?;
        file.sync_all()?;
        ensure!(url != "test-timeout", "lost upload response");
        return Ok(receipt);
    }
    let request = client()
        .put(url)
        .header("content-type", "application/octet-stream");
    let request = if grant.blob.is_some() {
        ensure!(
            url.starts_with(&format!("{BLOB}?pathname={key}&")),
            "invalid Vercel grant"
        );
        request
            .header("x-vercel-blob-access", "private")
            .header("x-api-version", "12")
    } else {
        let local =
            minio().is_some_and(|host| url.starts_with(&format!("http://{host}/fr-test/{key}?")));
        ensure!(
            local
                || url
                    .strip_prefix("https://")
                    .and_then(|s| s.split_once('/'))
                    .is_some_and(|(host, path)| {
                        host.strip_suffix(".amazonaws.com")
                            .and_then(|h| h.split_once(".s3."))
                            .is_some_and(|(bucket, region)| {
                                !bucket.is_empty() && !region.is_empty() && !region.contains('.')
                            })
                            && host.bytes().all(|b| {
                                b.is_ascii_lowercase() || b.is_ascii_digit() || b".-".contains(&b)
                            })
                            && path.starts_with(&format!("{key}?"))
                    }),
            "invalid S3 grant"
        );
        request
    };
    let mut res = request
        .send(data)
        .map_err(|_| anyhow::anyhow!("inbox upload failed"))?;
    ensure!(
        matches!(res.status().as_u16(), 200 | 201),
        "inbox PUT returned {}",
        res.status()
    );
    if let Some(id) = &grant.blob {
        let item: Blob =
            serde_json::from_slice(&res.body_mut().with_config().limit(16384).read_to_vec()?)?;
        validate_path(&key, &item.pathname)?;
        ensure!(
            item.url
                == format!(
                    "https://{id}.private.blob.vercel-storage.com/{}",
                    item.pathname
                ),
            "wrong private store"
        );
        Ok(item.pathname)
    } else {
        let id = res
            .headers()
            .get("x-amz-version-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        version(id)?;
        Ok(id.into())
    }
}

#[cfg(test)]
mod interop;
