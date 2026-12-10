use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use semver::Version;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const MANIFEST: &str = "SHA256SUMS";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;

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
        .join("peer-binaries")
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
    download_assets(&release_agent(), Some(tag), &[MANIFEST, &archive], stage.path())
        .with_context(|| {
            format!("fetch Fileroach {tag} for {platform}. For a development build, supply --peer-binary FILE")
        })?;
    let mut output = tempfile::NamedTempFile::new_in(&directory)?;
    verified_binary(stage.path(), &archive, output.as_file_mut())?;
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
    download_assets(&agent, None, &[MANIFEST], stage.path())
        .context("fetch the latest Fileroach release")?;
    let manifest = read_manifest(stage.path())?;
    let (available, archive) = platform_release(&manifest, platform)?;
    let updated = available > current;
    if updated {
        let tag = format!("v{available}");
        download_assets(&agent, Some(&tag), &[archive], stage.path())
            .with_context(|| format!("fetch Fileroach {tag} for {platform}"))?;
        replace_executable(&executable, &original, stage.path(), archive)?;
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
    stage: &Path,
    archive: &str,
) -> Result<()> {
    let directory = path
        .parent()
        .context("the executable has no parent directory")?;
    let mut output = tempfile::NamedTempFile::new_in(directory)
        .with_context(|| format!("stage the update in {}", directory.display()))?;
    verified_binary(stage, archive, output.as_file_mut())?;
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
        .timeout_global(Some(Duration::from_secs(60)))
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
    for (index, &asset) in assets.iter().enumerate() {
        let limit = if asset == MANIFEST {
            MAX_MANIFEST
        } else {
            MAX_ARCHIVE
        };
        match agent.get(format!("{base}/{asset}")).call() {
            Ok(response) => save_download(
                response.into_body().into_reader(),
                &target.join(asset),
                limit,
            )?,
            Err(ureq::Error::StatusCode(404)) => {
                return download_private_assets(tag, &assets[index..], target);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn download_private_assets(tag: Option<&str>, assets: &[&str], target: &Path) -> Result<()> {
    let mut command = Command::new("gh");
    command.args(["release", "download"]).args(tag);
    command.args(["--repo", REPOSITORY, "--dir"]).arg(target);
    for asset in assets {
        command.args(["--pattern", asset]);
    }
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    ensure!(
        status.is_ok_and(|status| status.success()),
        "release assets are unavailable. For a private release, sign in with gh"
    );
    Ok(())
}

fn save_download(input: impl Read, path: &Path, limit: u64) -> Result<()> {
    let written = io::copy(&mut input.take(limit + 1), &mut File::create(path)?)?;
    ensure!(written <= limit, "release asset exceeds the download limit");
    Ok(())
}

fn read_manifest(directory: &Path) -> Result<String> {
    let mut manifest = String::new();
    File::open(directory.join(MANIFEST))?
        .take(MAX_MANIFEST + 1)
        .read_to_string(&mut manifest)?;
    ensure!(
        manifest.len() as u64 <= MAX_MANIFEST,
        "release checksum manifest is too large"
    );
    Ok(manifest)
}

fn verified_binary(directory: &Path, archive: &str, mut destination: impl io::Write) -> Result<()> {
    let manifest = read_manifest(directory)?;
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

        let mut installed = Vec::new();
        verified_binary(directory.path(), name, &mut installed)?;
        assert_eq!(installed, binary);

        fs::write(directory.path().join(name), b"corrupted download")?;
        let mut installed = Vec::new();
        let error = verified_binary(directory.path(), name, &mut installed).unwrap_err();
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

        fs::write(directory.path().join(name), b"corrupt")?;
        assert!(replace_executable(&executable, &original, directory.path(), name).is_err());
        assert_eq!(fs::read(&executable)?, b"old executable");
        ensure_same_executable(&executable, &original)?;

        stage_release(directory.path(), name, b"new executable")?;
        replace_executable(&executable, &original, directory.path(), name)?;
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
}
