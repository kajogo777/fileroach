use crate::{
    config_edit,
    events::Events,
    identity::{Identity, encode_public_key},
    native::{self, enrollment_config},
    network, peer_release, transport,
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    thread,
    time::Duration,
};

#[derive(Args)]
pub struct Roots {
    /// Local directory to share.
    #[arg(long, value_name = "DIR", default_value = ".")]
    local_dir: PathBuf,
    /// Shared root name in both configurations.
    #[arg(long, default_value = "project")]
    root: String,
    /// Name the peer and add it to an existing --config, without starting local sync.
    #[arg(long, value_name = "NAME")]
    peer: Option<String>,
    /// Write the enrolled configuration and endpoint as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Pair and start sync through an already trusted OpenSSH host.
    Ssh {
        /// Existing directory on the peer, such as user@buildbox:/work/project.
        remote: String,
        #[command(flatten)]
        roots: Roots,
        /// Override the automatically selected peer executable with a local file.
        #[arg(long, value_name = "FILE")]
        peer_binary: Option<PathBuf>,
    },
    /// Approve a root in an existing disposable Vercel Sandbox.
    Vercel {
        /// Sandbox name or ID.
        sandbox: String,
        #[arg(long)]
        scope: String,
        #[arg(long)]
        project: String,
        /// Published Sandbox port.
        #[arg(long, default_value_t = 8080)]
        port: u16,
        /// Override the automatically selected Linux release executable.
        #[arg(long, value_name = "FILE")]
        peer_binary: Option<PathBuf>,
        /// Existing absolute directory to share in the sandbox.
        #[arg(long, value_name = "DIR")]
        remote_dir: PathBuf,
        #[command(flatten)]
        roots: Roots,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    root: String,
    directory: PathBuf,
    public_key: String,
}

impl Command {
    pub fn json(&self) -> bool {
        match self {
            Self::Ssh { roots, .. } | Self::Vercel { roots, .. } => roots.json,
        }
    }

    pub fn run(self, explicit: Option<&Path>) -> Result<()> {
        let roots = match &self {
            Self::Ssh { roots, .. } | Self::Vercel { roots, .. } => roots,
        };
        let local = directory(&roots.local_dir)?;
        let config = target_config(explicit, &local)?;
        let lock = config_edit::lock_directory(&config)?;
        let original = match fs::symlink_metadata(&config) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
            Ok(metadata) => {
                ensure!(
                    roots.peer.is_some() && explicit.is_some(),
                    "{} already exists. Use --config and --peer to add to it",
                    config.display()
                );
                ensure!(metadata.is_file(), "config must be a regular file");
                let original = native::read_config(&config)?;
                native::Config::parse(&config, &original, true)?;
                match crate::control::request(
                    &config,
                    &crate::control::Request::Status { root: None },
                ) {
                    Err(error) if error.is::<crate::control::NoSession>() => {}
                    Err(error) => return Err(error),
                    Ok(_) => bail!("stop sync for {} before adding a peer", config.display()),
                }
                Some(original)
            }
        };
        let peer = roots.peer.as_deref().unwrap_or("other");
        let candidate = |key: &str, endpoint: Option<String>| -> Result<String> {
            let addition =
                native::named_enrollment_config(&roots.root, peer, &local, key, None, endpoint)?;
            match &original {
                Some(original) => {
                    config_edit::append_enrollment(&config, original, &addition, true)
                }
                None => {
                    native::Config::parse(&config, &addition, explicit.is_some())?;
                    Ok(addition)
                }
            }
        };
        // Validate names, collisions, and local paths before changing any remote state.
        candidate(&encode_public_key(Identity::generate()?.public()), None)?;
        let publish = |key: &str, endpoint: &str| -> Result<()> {
            let contents = candidate(key, Some(endpoint.to_owned()))?;
            match &original {
                Some(original) => config_edit::replace(&config, original, &contents),
                None => write_config(&config, contents.as_bytes()),
            }
        };
        let identity = Identity::for_session()?;
        let public = encode_public_key(identity.public());
        let (key, endpoint, remote_config) = match &self {
            Self::Ssh {
                remote,
                peer_binary,
                ..
            } => {
                let (key, endpoint, remote_config) =
                    enroll_ssh(remote, &local, roots, &public, peer_binary.as_deref())?;
                publish(&key, &endpoint)?;
                (key, endpoint, remote_config)
            }
            Self::Vercel {
                sandbox,
                scope,
                project,
                port,
                peer_binary,
                remote_dir,
                ..
            } => {
                let sandbox = Sandbox {
                    name: sandbox,
                    scope,
                    project,
                };
                let (key, endpoint) = sandbox.start(
                    &roots.root,
                    remote_dir,
                    &public,
                    *port,
                    peer_binary.as_deref(),
                    publish,
                )?;
                (key, endpoint, None)
            }
        };
        drop(lock);
        let start = remote_config.is_some() && roots.peer.is_none();
        if roots.json {
            println!(
                "{}",
                serde_json::json!({"type":"enrolled", "root":roots.root,
                "peer":peer, "endpoint":endpoint, "config":config, "remote_config":remote_config, "public_key":key})
            );
        } else {
            println!(
                "Enrolled root {} with peer {peer} over {endpoint}",
                roots.root
            );
            println!("Local config {}", config.display());
            if !start {
                println!("Run fileroach sync with this config to connect.");
            }
        }
        if start {
            let peers =
                native::Config::load(&config, true).context("load the enrolled SSH peer")?;
            native::sync_as(
                &config,
                peers,
                Events::new(roots.json, true),
                false,
                identity,
            )?;
        }
        Ok(())
    }
}

pub fn accept(explicit: Option<&Path>) -> Result<()> {
    let mut input = Vec::new();
    io::stdin().take(16_385).read_to_end(&mut input)?;
    ensure!(
        input.len() <= 16_384,
        "enrollment request exceeds the size limit"
    );
    let approval: Approval = serde_json::from_slice(&input)?;
    ensure!(
        approval.directory.is_absolute(),
        "invalid enrollment directory"
    );
    let root = directory(&approval.directory)?;
    let config = target_config(explicit, &root)?;
    ensure!(
        config == root.join("fileroach.toml"),
        "SSH enrollment config must be inside the approved root"
    );
    let contents = enrollment_config(&approval.root, &root, &approval.public_key, None, None)?;
    let identity = Identity::load()?;
    write_config(&config, contents.as_bytes())?;
    println!("{}", encode_public_key(identity.public()));
    Ok(())
}

const INSTALL_SSH_PEER: &str = r#"
set -eu
umask 077
bin=${FILEROACH_STATE_DIR:-$HOME/.fileroach}/ssh-bin
mkdir -p "$bin"
candidate=$(mktemp "$bin/.install.XXXXXXXX")
trap 'rm -f -- "$candidate"' EXIT HUP INT TERM
cat > "$candidate"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum < "$candidate")
else
    actual=$(shasum -a 256 < "$candidate")
fi
test "${actual%% *}" = "$2" || {
    printf '%s\n' 'SSH binary checksum changed during copy.' >&2
    exit 1
}
chmod 700 "$candidate"
"$candidate" install-ssh "$1" "$2"
"#;

pub(crate) fn install_ssh(version: &str, checksum: &str) -> Result<()> {
    ensure!(
        version == env!("CARGO_PKG_VERSION"),
        "use matching Fileroach versions on both peers"
    );
    let staged = std::env::current_exe()?;
    let parent = staged
        .parent()
        .context("SSH executable requires a parent directory")?;
    let target = parent.join(format!("fileroach-{version}"));
    ensure!(
        file_digest(&staged)? == checksum,
        "SSH binary checksum changed before installation"
    );
    File::open(&staged)?.sync_all()?;
    match fs::hard_link(&staged, &target) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&target)?.is_file() && file_digest(&target)? == checksum,
                "a different binary is already pinned for Fileroach {version}"
            );
        }
        Err(error) => return Err(error).context("publish the SSH executable"),
    }
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn file_digest(path: &Path) -> Result<String> {
    let mut digest = Sha256::new();
    io::copy(&mut File::open(path)?, &mut digest)?;
    Ok(hex::encode(digest.finalize()))
}

fn enroll_ssh(
    remote: &str,
    local: &Path,
    roots: &Roots,
    public: &str,
    binary: Option<&Path>,
) -> Result<(String, String, Option<PathBuf>)> {
    let (host, directory) = remote
        .split_once(":/")
        .context("use [USER@]HOST:/absolute/path")?;
    let address = format!("{host}/{directory}");
    let (_, _, requested) = transport::ssh_target(&address)?;
    let mut command = transport::ssh_command(
        &address,
        &[
            "sh",
            "-ec",
            r#"cd "$1"; pwd -P; uname -sm"#,
            "--",
            &requested,
        ],
    )?;
    command.stdin(Stdio::null());
    let probe =
        ssh_output(&mut command, None).context("verify SSH access and the remote directory")?;
    let (directory, platform) = probe
        .split_once('\n')
        .context("SSH peer did not report its directory and platform")?;
    let (os, architecture) = platform
        .split_once(' ')
        .context("SSH peer did not report its platform")?;
    ensure!(
        directory.starts_with('/'),
        "SSH peer returned a non-absolute directory"
    );
    let managed = format!("{host}/{directory}");
    transport::validate_ssh_route(&managed)?;
    let version = env!("CARGO_PKG_VERSION");
    if !roots.json {
        println!("Pairing {} with {host}:{directory}", local.display());
    }
    let binary = match binary {
        Some(path) => path.canonicalize().context("open the SSH peer binary")?,
        None => peer_release::resolve(os, architecture)?,
    };
    ensure!(
        binary.is_file(),
        "the SSH peer binary must be a regular file"
    );
    let expected = file_digest(&binary)?;
    let mut install = transport::ssh_command(
        &address,
        &["sh", "-c", INSTALL_SSH_PEER, "--", version, &expected],
    )?;
    install.stdin(File::open(binary)?);
    ssh_output(&mut install, None)
        .context("install the verified Fileroach binary on the SSH peer")?;
    let remote_config = Path::new(directory).join("fileroach.toml");
    let approval = Approval {
        root: roots.root.clone(),
        directory: PathBuf::from(directory),
        public_key: public.into(),
    };
    let mut accept = transport::ssh_command(
        &address,
        &[
            "sh",
            "-c",
            r#"exec "${FILEROACH_STATE_DIR:-$HOME/.fileroach}/ssh-bin/fileroach-$1" accept-enrollment --config "$2""#,
            "--",
            version,
            remote_config
                .to_str()
                .context("config path must be UTF-8")?,
        ],
    )?;
    let key = ssh_output(&mut accept, Some(&serde_json::to_vec(&approval)?))
        .context("approve the two workspace roots on the SSH peer")?;
    Ok((key, format!("ssh://{managed}"), Some(remote_config)))
}

fn ssh_output(command: &mut Process, input: Option<&[u8]>) -> Result<String> {
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .spawn()
        .context("start OpenSSH")?;
    let sent = input.map(|input| {
        child
            .stdin
            .take()
            .expect("SSH input is piped")
            .write_all(input)
    });
    let output = child.wait_with_output()?;
    ensure!(
        output.status.success(),
        "OpenSSH command exited with {}",
        output.status
    );
    if let Some(sent) = sent {
        sent?;
    }
    Ok(String::from_utf8(output.stdout)?
        .trim_end_matches(['\r', '\n'])
        .to_owned())
}

fn directory(path: &Path) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .with_context(|| format!("open directory {}", path.display()))?;
    ensure!(path.is_dir(), "{} must be a directory", path.display());
    Ok(path)
}

fn target_config(explicit: Option<&Path>, root: &Path) -> Result<PathBuf> {
    let Some(path) = explicit else {
        return Ok(root.join("fileroach.toml"));
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(directory(parent)?.join(path.file_name().context("provide a config filename")?))
}

fn temp_suffix() -> Result<String> {
    let mut random = [0; 16];
    getrandom::getrandom(&mut random)
        .map_err(|error| anyhow::anyhow!("generate enrollment filename: {error}"))?;
    Ok(hex::encode(random))
}

fn write_config(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("config requires a parent directory")?;
    let stage = parent.join(format!(".fileroach-enroll-{}", temp_suffix()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&stage)?;
    let result = (|| -> Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        match fs::hard_link(&stage, path) {
            Ok(()) => File::open(parent)?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                ensure!(
                    fs::symlink_metadata(path)?.is_file() && fs::read(path)? == contents,
                    "{} already contains a different configuration",
                    path.display()
                );
            }
            Err(error) => return Err(error).context("publish the enrolled configuration"),
        }
        Ok(())
    })();
    let removed = fs::remove_file(stage);
    result?;
    removed?;
    Ok(())
}

struct Sandbox<'a> {
    name: &'a str,
    scope: &'a str,
    project: &'a str,
}

impl Sandbox<'_> {
    fn run(&self, subcommand: &str, args: &[&str]) -> Result<String> {
        let output = Process::new("npx")
            .args([
                "--yes",
                "sandbox@5.0.0",
                subcommand,
                "--scope",
                self.scope,
                "--project",
                self.project,
            ])
            .args(args)
            .output()
            .context("start the authenticated Vercel Sandbox CLI")?;
        ensure!(
            output.status.success(),
            "Vercel Sandbox {subcommand} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn run_guest(&self, args: &[&str]) -> Result<String> {
        let params: Vec<_> = [self.name, "--"]
            .into_iter()
            .chain(args.iter().copied())
            .collect();
        self.run("exec", &params)
    }

    fn start(
        &self,
        root: &str,
        remote_dir: &Path,
        public: &str,
        port: u16,
        binary: Option<&Path>,
        publish: impl FnOnce(&str, &str) -> Result<()>,
    ) -> Result<(String, String)> {
        ensure!(remote_dir.is_absolute(), "use an absolute remote directory");
        ensure!(
            port != 0 && !self.name.starts_with('-'),
            "invalid Sandbox name or port"
        );
        self.run_guest(&[
            "test",
            "-d",
            remote_dir.to_str().context("directory must be UTF-8")?,
        ])?;
        let domain = self.run("domain", &[self.name, &port.to_string()])?;
        let endpoint = if domain.starts_with("https://") {
            domain
        } else {
            format!("https://{domain}")
        };
        ensure!(
            endpoint.ends_with(".vercel.run"),
            "unexpected Sandbox domain"
        );
        network::validate_peer_websocket(&endpoint)?;
        let automatic = binary.is_none();
        let binary = match binary {
            Some(path) => path.canonicalize().context("open the Sandbox binary")?,
            None => peer_release::resolve("Linux", &self.run_guest(&["uname", "-m"])?)?,
        };
        ensure!(
            binary.is_file(),
            "the Sandbox binary must be a regular file"
        );
        let binary_name = binary
            .to_str()
            .context("Sandbox binary path must be UTF-8")?;
        let expected = file_digest(&binary)?;
        let directory = self.run_guest(&["mktemp", "-d", "/tmp/fileroach-peer.XXXXXXXX"])?;
        ensure!(
            directory
                .strip_prefix("/tmp/fileroach-peer.")
                .is_some_and(|value| value.len() == 8
                    && value.bytes().all(|byte| byte.is_ascii_alphanumeric())),
            "unexpected Sandbox staging directory"
        );
        let config = std::env::temp_dir().join(format!("fileroach-enroll-{}.toml", temp_suffix()?));
        let data = enrollment_config(
            root,
            remote_dir,
            public,
            Some(SocketAddr::from(([0, 0, 0, 0], port))),
            None,
        )?;
        write_config(&config, data.as_bytes())?;
        let result = (|| {
            let remote_bin = format!("{directory}/fileroach");
            let remote_config = format!("{directory}/fileroach.toml");
            let log = format!("{directory}/events");
            self.run(
                "copy",
                &[binary_name, &format!("{}:{remote_bin}", self.name)],
            )?;
            self.run(
                "copy",
                &[
                    config.to_str().context("config path must be UTF-8")?,
                    &format!("{}:{remote_config}", self.name),
                ],
            )?;
            let observed = self.run_guest(&["sha256sum", &remote_bin])?;
            ensure!(
                observed.split_whitespace().next() == Some(&expected),
                "Sandbox binary checksum changed during copy"
            );
            self.run_guest(&["chmod", "700", &remote_bin])?;
            if automatic {
                self.run_guest(&[&remote_bin, "identity", "--help"]).context(
                    "the selected release lacks symmetric peer setup. Use --peer-binary FILE for a development build",
                )?;
            }
            self.run("exec", &["--detach", self.name, "--", "sh", "-c",
                r#"echo "$$" > "$1/pid"; export FILEROACH_EPHEMERAL_PEER=1 FILEROACH_STATE_DIR="$1/state"; exec "$2" sync --config "$3" --json > "$4" 2>&1"#,
                "--", &directory, &remote_bin, &remote_config, &log])?;
            for _ in 0..10 {
                let output = self
                    .run_guest(&["head", "-c", "32768", &log])
                    .unwrap_or_default();
                for line in output.lines() {
                    if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                        && event["type"] == "listening"
                        && let Some(key) = event["public_key"].as_str()
                    {
                        publish(key, &endpoint)?;
                        return Ok((key.to_owned(), endpoint));
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
            bail!("the approved Sandbox peer did not start listening");
        })();
        let _ = fs::remove_file(config);
        if result.is_err() {
            let _ = self.run_guest(&["sh", "-c", r#"if test -f "$1/pid"; then pid=$(cat "$1/pid"); if test "$(readlink "/proc/$pid/exe")" = "$1/fileroach"; then kill -TERM "$pid"; fi; fi; rm -rf -- "$1""#, "--", &directory]);
        }
        result
    }
}
