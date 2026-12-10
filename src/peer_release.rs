use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const MANIFEST: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_SIGNATURE: u64 = 1024;
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_KEY: &[u8] = include_bytes!("release-signing-key.der");

fn release_platform(os: &str, architecture: &str) -> Option<&'static str> {
    match (os, architecture) {
        ("Linux" | "linux", "x86_64") => Some("linux-x86_64"),
        ("Linux" | "linux", "aarch64") => Some("linux-aarch64"),
        ("Darwin" | "macos", "x86_64") => Some("macos-x86_64"),
        ("Darwin" | "macos", "arm64" | "aarch64") => Some("macos-aarch64"),
        _ => None,
    }
}

pub fn resolve(os: &str, architecture: &str) -> Result<PathBuf> {
    let platform = release_platform(os, architecture).with_context(|| {
        format!("no official Fileroach binary for {os} {architecture}. Supply --peer-binary FILE")
    })?;
    let tag = concat!("v", env!("CARGO_PKG_VERSION"));
    let directory = fileroach::state_directory()?
        .join("verified-peer-binaries")
        .join(hex::encode(Sha256::digest(RELEASE_KEY)))
        .join(tag)
        .join(platform);
    fs::create_dir_all(&directory)?;
    let executable = directory.join("fileroach");
    match fs::symlink_metadata(&executable) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "invalid cached peer binary at {}",
                executable.display()
            );
            return Ok(executable);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let stage = tempfile::tempdir_in(&directory)?;
    let archive = format!("fileroach-{tag}-{platform}.tar.gz");
    let agent = release_agent();
    let manifest = fetch_manifest(&agent, Some(tag), stage.path())
        .with_context(|| {
            format!("fetch Fileroach {tag} for {platform}. For a development build, supply --peer-binary FILE")
        })?;
    let (version, name) = platform_release(&manifest, platform)?;
    ensure!(
        format!("v{version}") == tag && name == archive,
        "signed release does not match {tag}"
    );
    download_assets(&agent, Some(tag), &[&archive], stage.path())?;
    let mut output = tempfile::NamedTempFile::new_in(&directory)?;
    verified_binary(&manifest, stage.path(), &archive, output.as_file_mut())?;
    output
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o700))?;
    output.as_file().sync_all()?;
    match output.persist_noclobber(&executable) {
        Ok(_) => File::open(&directory)?.sync_all()?,
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&executable)?.is_file(),
                "invalid cached peer binary"
            );
        }
        Err(error) => return Err(error.into()),
    }
    Ok(executable)
}

pub fn update(json: bool) -> Result<()> {
    let os = std::env::consts::OS;
    let architecture = std::env::consts::ARCH;
    let platform = release_platform(os, architecture)
        .with_context(|| format!("no official Fileroach binary for {os} {architecture}"))?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let executable = std::env::current_exe()
        .context("locate the Fileroach executable")?
        .canonicalize()
        .context("resolve the Fileroach executable path")?;
    let installed = File::open(&executable).context("open the installed executable")?;
    installed.lock().context("lock the installed executable")?;
    let original = installed.metadata()?;
    ensure!(
        original.is_file(),
        "the installed executable is not a regular file"
    );
    ensure_same_executable(&executable, &original)?;

    let stage = tempfile::tempdir()?;
    let agent = release_agent();
    let manifest =
        fetch_manifest(&agent, None, stage.path()).context("fetch the latest Fileroach release")?;
    let (available, archive) = platform_release(&manifest, platform)?;
    let updated = available > current;
    if updated {
        let tag = format!("v{available}");
        download_assets(&agent, Some(&tag), &[archive], stage.path())
            .with_context(|| format!("fetch Fileroach {tag} for {platform}"))?;
        replace_executable(&executable, &original, &manifest, stage.path(), archive)?;
    }

    if json {
        let version = if updated { &available } else { &current };
        println!(
            "{}",
            serde_json::json!({
                "type": "update",
                "updated": updated,
                "previous_version": current.to_string(),
                "version": version.to_string(),
                "path": executable,
            })
        );
    } else if updated {
        println!(
            "Updated Fileroach to {available} at {}",
            executable.display()
        );
    } else {
        println!("Fileroach {current} is up to date.");
    }
    Ok(())
}

fn platform_release<'a>(manifest: &'a str, platform: &str) -> Result<(Version, &'a str)> {
    let suffix = format!("-{platform}.tar.gz");
    let mut releases = manifest.lines().filter_map(|line| {
        let (_, archive) = line.split_once("  ")?;
        let version = archive.strip_prefix("fileroach-v")?.strip_suffix(&suffix)?;
        Some((version, archive))
    });
    let (version, archive) = releases
        .next()
        .with_context(|| format!("the latest release has no executable for {platform}"))?;
    ensure!(
        releases.next().is_none(),
        "the latest release lists multiple archives for {platform}"
    );
    let version = Version::parse(version).context("invalid version in the release manifest")?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "expected a stable release version"
    );
    Ok((version, archive))
}

fn ensure_same_executable(path: &Path, original: &fs::Metadata) -> Result<()> {
    let current = fs::symlink_metadata(path).context("check the installed executable")?;
    ensure!(
        current.dev() == original.dev() && current.ino() == original.ino(),
        "the installed executable changed during the update. Run fileroach update again"
    );
    Ok(())
}

fn replace_executable(
    path: &Path,
    original: &fs::Metadata,
    manifest: &str,
    stage: &Path,
    archive: &str,
) -> Result<()> {
    let directory = path
        .parent()
        .context("the executable has no parent directory")?;
    let mut output = tempfile::NamedTempFile::new_in(directory)
        .with_context(|| format!("stage the update in {}", directory.display()))?;
    verified_binary(manifest, stage, archive, output.as_file_mut())?;
    output
        .as_file()
        .set_permissions(fs::Permissions::from_mode(
            original.permissions().mode() & 0o777,
        ))?;
    output.as_file().sync_all()?;
    ensure_same_executable(path, original)?;
    output
        .persist(path)
        .context("replace the Fileroach executable")?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn release_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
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

fn fetch_manifest(agent: &ureq::Agent, tag: Option<&str>, target: &Path) -> Result<String> {
    download_assets(agent, tag, &[MANIFEST, SIGNATURE], target)
        .context("fetch signed Fileroach release metadata")?;
    read_manifest(target, RELEASE_KEY)
}

fn download_assets(
    agent: &ureq::Agent,
    tag: Option<&str>,
    assets: &[&str],
    target: &Path,
) -> Result<()> {
    let base = match tag {
        Some(tag) => format!("{REPOSITORY}/releases/download/{tag}"),
        None => format!("{REPOSITORY}/releases/latest/download"),
    };
    for &asset in assets {
        let limit = match asset {
            MANIFEST => MAX_MANIFEST,
            SIGNATURE => MAX_SIGNATURE,
            _ => MAX_ARCHIVE,
        };
        let path = target.join(asset);
        match agent.get(format!("{base}/{asset}")).call() {
            Ok(response) => save_download(response.into_body().into_reader(), &path, limit)?,
            Err(ureq::Error::StatusCode(401 | 403 | 404 | 500..=599)) => {
                let mut command = Command::new("gh");
                command.args(["release", "download"]).args(tag);
                command.args(["--repo", REPOSITORY, "--pattern", asset, "--output", "-"]);
                bounded_download(command, &path, limit, DOWNLOAD_TIMEOUT)
                    .with_context(|| format!("download {asset} from the private release. Check GitHub CLI login and release access"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn bounded_download(
    mut command: Command,
    path: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<()> {
    command
        .stdin(Stdio::null())
        .stdout(File::create_new(path)?)
        .stderr(Stdio::null())
        .process_group(0);
    // Apply the limit before exec so even stdout with no Content-Length is bounded.
    // SAFETY: the post-fork callback only calls setrlimit and inspects errno.
    unsafe {
        command.pre_exec(move || {
            let size = libc::rlimit {
                rlim_cur: limit as _,
                rlim_max: limit as _,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &size) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let deadline = Instant::now() + timeout;
    let result = (|| {
        let mut child = command.spawn()?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // The child is still unreaped and owns this process group.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                anyhow::bail!("release asset download timed out");
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    ensure!(
                        status.success(),
                        "release download failed or exceeded its size limit"
                    );
                    return Ok(());
                }
                Ok(None) => thread::sleep(remaining.min(Duration::from_millis(20))),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error.into());
                }
            }
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn save_download(input: impl Read, path: &Path, limit: u64) -> Result<()> {
    let written = io::copy(&mut input.take(limit + 1), &mut File::create(path)?)?;
    ensure!(written <= limit, "release asset exceeds the download limit");
    Ok(())
}

fn read_manifest(directory: &Path, key: &[u8]) -> Result<String> {
    let mut manifest = Vec::new();
    File::open(directory.join(MANIFEST))?
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut manifest)?;
    ensure!(
        manifest.len() as u64 <= MAX_MANIFEST,
        "release checksum manifest is too large"
    );
    let mut signature = Vec::new();
    File::open(directory.join(SIGNATURE))
        .context("release is missing its manifest signature")?
        .take(MAX_SIGNATURE + 1)
        .read_to_end(&mut signature)?;
    ensure!(
        signature.len() as u64 <= MAX_SIGNATURE,
        "release signature is too large"
    );
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key)
        .verify(&manifest, &signature)
        .map_err(|_| {
            anyhow::anyhow!("release manifest signature does not match the trusted Fileroach key")
        })?;
    String::from_utf8(manifest).context("release checksum manifest is not UTF-8")
}

fn verified_binary(
    manifest: &str,
    directory: &Path,
    archive: &str,
    mut destination: impl io::Write,
) -> Result<()> {
    let mut expected = manifest.lines().filter_map(|line| {
        let (hash, file) = line.split_once("  ")?;
        (file == archive).then_some(hash)
    });
    let digest = expected
        .next()
        .context("release checksum manifest is missing the selected archive")?;
    ensure!(
        expected.next().is_none(),
        "release checksum manifest repeats the selected archive"
    );
    let expected: [u8; 32] = hex::decode(digest)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid SHA-256 checksum for {archive}"))?;

    let mut contents = File::open(directory.join(archive))?;
    let mut hash = Sha256::new();
    ensure!(
        io::copy(&mut (&mut contents).take(MAX_ARCHIVE + 1), &mut hash)? <= MAX_ARCHIVE,
        "release archive is too large"
    );
    let actual: [u8; 32] = hash.finalize().into();
    ensure!(
        actual == expected,
        "release checksum mismatch for {archive}"
    );
    contents.rewind()?;
    let mut archive = tar::Archive::new(GzDecoder::new(contents).take(MAX_ARCHIVE + MAX_MANIFEST));
    let mut found = false;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path_bytes().as_ref() == b"fileroach" {
            ensure!(
                !found && entry.header().entry_type().is_file(),
                "invalid Fileroach entry in release archive"
            );
            ensure!(
                (1..=MAX_ARCHIVE).contains(&entry.size()),
                "invalid Fileroach binary size"
            );
            io::copy(&mut entry, &mut destination)?;
            found = true;
        }
    }
    ensure!(found, "release archive is missing the Fileroach executable");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn stage_release(directory: &Path, name: &str, binary: &[u8]) -> Result<()> {
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        archive.append_data(&mut header, "fileroach", binary)?;
        let contents = archive.into_inner()?.finish()?;
        fs::write(directory.join(name), &contents)?;
        fs::write(
            directory.join(MANIFEST),
            format!("{}  {name}\n", hex::encode(Sha256::digest(&contents))),
        )?;
        Ok(())
    }

    #[test]
    fn verifies_release_before_extracting_executable() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let name = "fileroach-v0.2.0-linux-aarch64.tar.gz";
        let binary = b"platform executable";
        stage_release(directory.path(), name, binary)?;
        let manifest = fs::read_to_string(directory.path().join(MANIFEST))?;

        let mut installed = Vec::new();
        verified_binary(&manifest, directory.path(), name, &mut installed)?;
        assert_eq!(installed, binary);

        fs::write(directory.path().join(name), b"corrupted download")?;
        let mut installed = Vec::new();
        let error = verified_binary(&manifest, directory.path(), name, &mut installed).unwrap_err();
        assert!(error.to_string().contains("checksum mismatch"));
        assert!(installed.is_empty());
        Ok(())
    }

    #[test]
    fn update_selects_one_stable_archive_for_its_platform() -> Result<()> {
        let manifest = "hash  fileroach-v0.10.0-linux-aarch64.tar.gz\n\
                        hash  fileroach-v0.10.0-macos-aarch64.tar.gz\n";
        let (version, archive) = platform_release(manifest, "macos-aarch64")?;
        assert!(version > Version::new(0, 9, 2));
        assert_eq!(archive, "fileroach-v0.10.0-macos-aarch64.tar.gz");
        assert!(platform_release(&manifest.repeat(2), "macos-aarch64").is_err());
        assert!(platform_release(manifest, "macos-x86_64").is_err());
        assert!(
            platform_release(
                "hash  fileroach-v0.10.0-rc.1-macos-aarch64.tar.gz",
                "macos-aarch64"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn update_keeps_installed_file_until_replacement_is_verified() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let executable = directory.path().join("fileroach");
        fs::write(&executable, b"old executable")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o751))?;
        let mut running = File::open(&executable)?;
        let original = running.metadata()?;
        let name = "fileroach-v0.2.2-macos-aarch64.tar.gz";
        stage_release(directory.path(), name, b"new executable")?;
        let manifest = fs::read_to_string(directory.path().join(MANIFEST))?;
        let archive = fs::read(directory.path().join(name))?;

        fs::write(directory.path().join(name), b"corrupt")?;
        assert!(
            replace_executable(&executable, &original, &manifest, directory.path(), name).is_err()
        );
        assert_eq!(fs::read(&executable)?, b"old executable");
        ensure_same_executable(&executable, &original)?;

        fs::write(directory.path().join(name), archive)?;
        replace_executable(&executable, &original, &manifest, directory.path(), name)?;
        assert_eq!(fs::read(&executable)?, b"new executable");
        assert_eq!(
            fs::metadata(&executable)?.permissions().mode() & 0o777,
            0o751
        );
        assert!(ensure_same_executable(&executable, &original).is_err());
        let mut old = Vec::new();
        running.read_to_end(&mut old)?;
        assert_eq!(old, b"old executable");
        Ok(())
    }

    #[test]
    fn release_subprocess_stops_at_the_byte_and_time_budgets() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let asset = directory.path().join("asset");
        let mut ok = Command::new("sh");
        ok.args(["-c", "printf release"]);
        bounded_download(ok, &asset, 1024, Duration::from_secs(2))?;
        assert_eq!(fs::read(&asset)?, b"release");
        fs::remove_file(&asset)?;

        let mut oversized = Command::new("dd");
        oversized.args(["if=/dev/zero", "bs=1024", "count=2"]);
        let error = bounded_download(oversized, &asset, 1024, Duration::from_secs(2)).unwrap_err();
        assert!(error.to_string().contains("size limit"));
        assert!(!asset.exists());

        let mut stalled = Command::new("sleep");
        stalled.arg("5");
        let error = bounded_download(stalled, &asset, 1024, Duration::from_millis(50)).unwrap_err();
        assert!(error.to_string().contains("timed out"));
        assert!(!asset.exists());
        Ok(())
    }

    #[test]
    fn authenticates_manifest_before_using_its_contents() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(MANIFEST);
        let signature = directory.path().join(SIGNATURE);
        let key = directory.path().join("fixture-key.pem");
        let contents = b"manifest content to authenticate\n";
        fs::write(&path, contents)?;
        assert!(read_manifest(directory.path(), RELEASE_KEY).is_err());
        let generated = Command::new("openssl")
            .args([
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:2048",
                "-out",
            ])
            .arg(&key)
            .output()?;
        ensure!(
            generated.status.success(),
            "generate disposable release fixture key"
        );
        let public = Command::new("openssl")
            .args(["rsa", "-in"])
            .arg(&key)
            .args(["-RSAPublicKey_out", "-outform", "DER"])
            .output()?;
        ensure!(public.status.success(), "encode release fixture public key");
        let signed = Command::new("openssl")
            .args(["dgst", "-sha256", "-sign"])
            .arg(&key)
            .arg("-out")
            .arg(&signature)
            .arg(&path)
            .output()?;
        ensure!(signed.status.success(), "sign the release fixture");
        assert_eq!(
            read_manifest(directory.path(), &public.stdout)?.as_bytes(),
            contents
        );
        assert!(read_manifest(directory.path(), RELEASE_KEY).is_err());
        fs::write(&path, b"modified manifest")?;
        assert!(read_manifest(directory.path(), &public.stdout).is_err());
        Ok(())
    }
}
