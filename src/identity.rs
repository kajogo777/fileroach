use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use curve25519_dalek::montgomery::MontgomeryPoint;
#[cfg(any(feature = "cli", target_os = "linux"))]
use std::io::Write;
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[cfg(target_os = "macos")]
pub(crate) static JSON_DIAGNOSTICS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub type PublicKey = [u8; 32];

/// Format a public key for a Fileroach peer configuration.
pub fn encode_public_key(key: PublicKey) -> String {
    STANDARD.encode(key)
}

/// Parse a padded Base64 key. Verify its owner over a trusted channel.
pub fn decode_public_key(encoded: &str) -> Result<PublicKey> {
    ensure!(
        encoded.len() == 44,
        "expected a 44-character padded Base64 public key from fileroach identity"
    );
    let mut key = [0; 32];
    let length = STANDARD
        .decode_slice(encoded, &mut key)
        .context("invalid padded Base64 public peer key")?;
    ensure!(
        length == key.len(),
        "public peer key must decode to 32 bytes"
    );
    ensure!(key != [0; 32], "public peer key cannot be all zeros");
    Ok(key)
}

/// A local X25519 key pair. Only share the public key.
pub struct Identity(Zeroizing<[u8; 32]>);

impl Identity {
    #[cfg(feature = "cli")]
    pub(crate) fn for_session() -> Result<Self> {
        if !sandbox_peer()
            && std::env::var_os("FILEROACH_EPHEMERAL_PEER").as_deref() == Some("1".as_ref())
        {
            Self::generate()
        } else {
            Self::load()
        }
    }

    /// Load or create the CLI identity using the configured Fileroach state directory.
    /// Uses Keychain on macOS and systemd-creds on Linux in ordinary desktop sessions.
    pub fn load() -> Result<Self> {
        if sandbox_peer() {
            let directory = sandbox_key_directory()?;
            let mut file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(directory.join("sandbox.key"))
                .context("open the sandbox identity")?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file()
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o077 == 0
                    && metadata.len() == 32,
                "invalid sandbox identity file"
            );
            let mut key = Zeroizing::new([0; 32]);
            file.read_exact(&mut *key)?;
            return Ok(Self(key));
        }
        let directory = identity_directory()?;
        let _lock = lock_identity(&directory)?;
        load_identity(&directory).context("open the protected Fileroach peer identity")
    }

    #[cfg(feature = "cli")]
    pub(crate) fn provision_sandbox() -> Result<Self> {
        let directory = sandbox_key_directory()?;
        let identity = Self::generate()?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("sandbox.key"))
            .context("create the sandbox identity")?;
        file.write_all(identity.private())?;
        file.sync_all()?;
        File::open(directory)?.sync_all()?;
        Ok(identity)
    }

    /// Create an in-memory identity. Persist the secret to reuse this pairing.
    pub fn generate() -> Result<Self> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::getrandom(&mut *key)
            .map_err(|error| anyhow::anyhow!("generate peer identity: {error}"))?;
        Ok(Self(key))
    }

    /// The key to authorize on the other peer.
    pub fn public(&self) -> PublicKey {
        MontgomeryPoint::mul_base_clamped(*self.0).to_bytes()
    }

    /// Restore a secret held by the embedding application's secure storage.
    pub fn from_secret(secret: [u8; 32]) -> Result<Self> {
        let secret = Zeroizing::new(secret);
        ensure!(*secret != [0; 32], "empty peer secret");
        Ok(Self(secret))
    }

    /// Raw secret for secure persistence. Never send this to a peer.
    pub fn private(&self) -> &[u8; 32] {
        &self.0
    }
}

fn identity_directory() -> Result<PathBuf> {
    let directory = fileroach::state_directory()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    let directory = directory.canonicalize()?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
        "peer state directory must be writable only by its owner"
    );
    Ok(directory)
}

fn sandbox_key_directory() -> Result<PathBuf> {
    ensure!(
        std::env::var_os("FILEROACH_STATE_DIR").is_some(),
        "sandbox identity requires an explicit state directory"
    );
    let directory = identity_directory()?;
    ensure!(
        directory.metadata()?.mode() & 0o077 == 0,
        "sandbox state directory must be private"
    );
    Ok(directory)
}

fn sandbox_peer() -> bool {
    std::env::var_os("FILEROACH_SANDBOX_PEER").as_deref() == Some("1".as_ref())
}

fn lock_identity(directory: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("identity.lock"))?;
    ensure!(lock.metadata()?.is_file(), "identity lock is not a file");
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock peer identity");
    }
    Ok(lock)
}

fn from_bytes(bytes: Vec<u8>) -> Result<Identity> {
    let bytes = Zeroizing::new(bytes);
    let mut secret = Zeroizing::new([0; 32]);
    ensure!(bytes.len() == secret.len(), "invalid peer identity size");
    secret.copy_from_slice(&bytes);
    Ok(Identity(secret))
}

#[cfg(target_os = "macos")]
fn load_identity(directory: &Path) -> Result<Identity> {
    use security_framework::passwords::{get_generic_password, set_generic_password};

    const SERVICE: &str = "fileroach-peer-identity";
    const ITEM_NOT_FOUND: i32 = -25300;
    let account = directory.to_str().context("invalid peer state directory")?;
    std::thread::scope(|scope| {
        use std::{
            sync::{atomic::Ordering, mpsc},
            time::Duration,
        };
        let (finished, waiting) = mpsc::channel();
        scope.spawn(move || {
            if waiting.recv_timeout(Duration::from_millis(1500)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let message = "macOS Keychain access is taking longer than expected. If prompted, approve access to the Fileroach identity on this Mac.";
                if JSON_DIAGNOSTICS.load(Ordering::Relaxed) {
                    eprintln!("{}", serde_json::json!({"type":"keychain_wait", "message":message}));
                } else {
                    eprintln!("fileroach: {message}");
                }
            }
        });
        #[cfg(feature = "fault-injection")]
        if std::env::var_os("FILEROACH_TEST_SLOW_KEYCHAIN").is_some() {
            std::thread::sleep(Duration::from_secs(2));
        }
        let result = (|| match get_generic_password(SERVICE, account) {
            Ok(secret) => from_bytes(secret),
            Err(error) if error.code() == ITEM_NOT_FOUND => {
                let identity = Identity::generate()?;
                set_generic_password(SERVICE, account, identity.private())?;
                Ok(identity)
            }
            Err(error) => Err(error.into()),
        })();
        let _ = finished.send(());
        result
    })
}

#[cfg(target_os = "linux")]
fn load_identity(directory: &Path) -> Result<Identity> {
    let path = directory.join("peer.cred");
    match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => {
            let meta = file.metadata()?;
            ensure!(
                meta.is_file() && meta.len() <= 4096,
                "invalid peer credential"
            );
            let mut credential = Vec::with_capacity(meta.len() as usize);
            file.take(4097).read_to_end(&mut credential)?;
            from_bytes(systemd_credential("decrypt", &credential)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let identity = Identity::generate()?;
            let credential = systemd_credential("encrypt", identity.private())?;
            let temporary = directory.join(format!(".peer-{}", hex::encode(identity.public())));
            let result = (|| -> Result<()> {
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&temporary)?;
                file.write_all(&credential)?;
                file.sync_all()?;
                fs::rename(&temporary, path)?;
                File::open(directory)?.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(temporary);
            }
            result?;
            Ok(identity)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "linux")]
fn systemd_credential(mode: &str, bytes: &[u8]) -> Result<Vec<u8>> {
    use std::process::{Command, Stdio};

    let mut command = Command::new("systemd-creds");
    if mode == "encrypt" {
        command.arg("--with-key=host");
    }
    let mut process = command
        .args(["--user", "--name=fileroach-peer", mode, "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Linux peer keys require systemd-creds with user credential support")?;
    let written = process.stdin.take().unwrap().write_all(bytes);
    let output = process.wait_with_output()?;
    ensure!(
        output.status.success(),
        "systemd-creds failed to {mode} the peer key"
    );
    written?;
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_keys_use_wireguard_base64() -> Result<()> {
        let key = [0xff; 32];
        let encoded = "//////////////////////////////////////////8=";
        assert_eq!(encode_public_key(key), encoded);
        assert_eq!(decode_public_key(encoded)?, key);

        for invalid in [
            "ff".repeat(32),
            encoded.trim_end_matches('=').to_owned(),
            encoded.replace('/', "_"),
            encoded.replace('8', "9"),
            STANDARD.encode([1; 31]),
            STANDARD.encode([1; 33]),
            encode_public_key([0; 32]),
        ] {
            assert!(decode_public_key(&invalid).is_err(), "{invalid}");
        }
        Ok(())
    }
}
