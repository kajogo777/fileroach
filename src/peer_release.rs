use anyhow::{Context, Result, bail, ensure};
use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const MANIFEST: &str = "SHA256SUMS";
const MAX_MANIFEST: u64 = 64 * 1024;
const MAX_ARCHIVE: u64 = 64 * 1024 * 1024;

pub fn resolve(os: &str, architecture: &str) -> Result<PathBuf> {
    let platform = match (os, architecture) {
        ("Linux", "x86_64") => "linux-x86_64",
        ("Linux", "aarch64") => "linux-aarch64",
        ("Darwin", "x86_64") => "macos-x86_64",
        ("Darwin", "arm64") => "macos-aarch64",
        _ => {
            bail!("no official Fileroach binary for {os} {architecture}. Supply --peer-binary FILE")
        }
    };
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
    download_release(tag, &archive, stage.path()).with_context(|| {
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

fn download_release(tag: &str, archive: &str, target: &Path) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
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
        .into();
    let base = format!("{REPOSITORY}/releases/download/{tag}");
    match agent.get(format!("{base}/{MANIFEST}")).call() {
        Ok(response) => {
            save_download(
                response.into_body().into_reader(),
                &target.join(MANIFEST),
                MAX_MANIFEST,
            )?;
            let response = agent.get(format!("{base}/{archive}")).call()?;
            save_download(
                response.into_body().into_reader(),
                &target.join(archive),
                MAX_ARCHIVE,
            )
        }
        Err(ureq::Error::StatusCode(404)) => {
            // A private release is available through the user's existing gh login.
            let status = Command::new("gh")
                .args([
                    "release",
                    "download",
                    tag,
                    "--repo",
                    REPOSITORY,
                    "--pattern",
                    MANIFEST,
                    "--pattern",
                    archive,
                ])
                .arg("--dir")
                .arg(target)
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
        Err(error) => Err(error.into()),
    }
}

fn save_download(input: impl Read, path: &Path, limit: u64) -> Result<()> {
    let written = io::copy(&mut input.take(limit + 1), &mut File::create(path)?)?;
    ensure!(written <= limit, "release asset exceeds the download limit");
    Ok(())
}

fn verified_binary(directory: &Path, archive: &str, mut destination: impl io::Write) -> Result<()> {
    let mut manifest = String::new();
    File::open(directory.join(MANIFEST))?
        .take(MAX_MANIFEST + 1)
        .read_to_string(&mut manifest)?;
    ensure!(
        manifest.len() as u64 <= MAX_MANIFEST,
        "release checksum manifest is too large"
    );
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

    #[test]
    fn verifies_release_before_extracting_executable() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let name = "fileroach-v0.2.0-linux-aarch64.tar.gz";
        let binary = b"platform executable";
        let mut archive = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        archive.append_data(&mut header, "fileroach", &binary[..])?;
        let contents = archive.into_inner()?.finish()?;
        fs::write(directory.path().join(name), &contents)?;
        fs::write(
            directory.path().join(MANIFEST),
            format!("{}  {name}\n", hex::encode(Sha256::digest(&contents))),
        )?;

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
}
