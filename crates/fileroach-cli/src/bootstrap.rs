use crate::{config_edit, native, peer_release};
use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use fileroach::{
    Identity, cli_support as transport, cli_support::validate_peer_websocket, encode_public_key,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
};

mod policy;

const DEFAULT_ROOT_IGNORES: &[&str] = &[".git", ".env", ".env.*"];

#[derive(Args)]
pub struct Roots {
    /// Local directory to share.
    #[arg(long, value_name = "DIR", default_value = ".")]
    local_dir: PathBuf,
    /// Shared root name in both configurations.
    #[arg(long, default_value = "project")]
    root: String,
    /// Name the peer and allow adding it to an existing --config.
    #[arg(long, value_name = "NAME")]
    peer: Option<String>,
    #[command(flatten)]
    ignores: IgnoreOptions,
    /// Write the bootstrap result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Default)]
struct IgnoreOptions {
    /// Exclude a glob, even for tracked files. Repeat for more patterns.
    #[arg(long, value_name = "PATTERN")]
    ignore: Vec<String>,
    /// Drop a bootstrap default (.git, .env or .env.*). Repeat for more defaults.
    #[arg(long, value_name = "PATTERN", value_parser = clap::builder::PossibleValuesParser::new(DEFAULT_ROOT_IGNORES.iter().copied()))]
    no_ignore: Vec<String>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Provision and pair a peer through an already trusted OpenSSH host.
    Ssh {
        /// Existing directory on the peer, such as user@buildbox:/work/project.
        remote: String,
        /// Loopback port for Fileroach on the peer, forwarded through SSH.
        #[arg(long, default_value_t = 40441)]
        port: u16,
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

struct Provisioned {
    key: String,
    endpoint: String,
    remote_config: PathBuf,
    remote_start: Vec<String>,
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
        let config_path = config.to_str().context("local config path must be UTF-8")?;
        let local_start = ["fileroach", "sync", "--config", config_path];
        let lock = config_edit::lock_directory(&config)?;
        let mut running = false;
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
                running = fileroach::service::SyncService::new(&config, true)
                    .status(None)?
                    .active;
                Some(original)
            }
        };
        let peer = roots.peer.as_deref().unwrap_or("other");
        let policy = policy::initial(&local, original.as_deref(), &roots.ignores)?;
        let candidate = |key: &str, endpoint: Option<String>| -> Result<String> {
            // Both peers apply these rules. Store them only in the local config.
            let addition = native::bootstrap_config(
                &roots.root,
                peer,
                &local,
                key,
                None,
                endpoint,
                &policy.ignore,
            )?;
            match &original {
                Some(original) => config_edit::append_bootstrap(&config, original, &addition, true),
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
        let public = encode_public_key(Identity::load()?.public());
        let provisioned = match &self {
            Self::Ssh {
                remote,
                port,
                peer_binary,
                ..
            } => {
                let provisioned = bootstrap_ssh(
                    remote,
                    *port,
                    &local,
                    roots,
                    &public,
                    peer_binary.as_deref(),
                )?;
                publish(&provisioned.key, &provisioned.endpoint)?;
                provisioned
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
                sandbox.provision(
                    &roots.root,
                    remote_dir,
                    &public,
                    *port,
                    peer_binary.as_deref(),
                    publish,
                )?
            }
        };
        drop(lock);
        let Provisioned {
            key,
            endpoint,
            remote_config,
            remote_start,
        } = provisioned;
        if roots.json {
            println!(
                "{}",
                serde_json::json!({"type":"bootstrapped", "root":roots.root,
                "peer":peer, "endpoint":endpoint, "config":config, "remote_config":remote_config,
                "ignore_policy":policy, "public_key":key, "remote_start":remote_start, "local_start":local_start})
            );
        } else {
            println!(
                "Bootstrapped root {} with peer {peer} over {endpoint}",
                roots.root
            );
            policy.print();
            println!("Local config {}", config.display());
            println!("Start the peer.\n{}", shell_command(&remote_start));
            if running {
                println!("Local sync is running and will reload the config.");
            } else {
                println!("Start local sync.\n{}", shell_command(&local_start));
            }
        }
        Ok(())
    }
}

pub fn accept(explicit: Option<&Path>, port: u16, sandbox: bool) -> Result<()> {
    let mut input = Vec::new();
    io::stdin().take(16_385).read_to_end(&mut input)?;
    ensure!(
        input.len() <= 16_384,
        "bootstrap request exceeds the size limit"
    );
    let approval: Approval = serde_json::from_slice(&input)?;
    ensure!(
        approval.directory.is_absolute(),
        "invalid bootstrap directory"
    );
    let root = directory(&approval.directory)?;
    let config = target_config(explicit, &root)?;
    ensure!(port != 0, "peer listener port must be nonzero");
    let (host, identity) = if sandbox {
        ensure!(
            explicit.is_some(),
            "sandbox bootstrapping requires a config path"
        );
        ([0, 0, 0, 0], Identity::provision_sandbox()?)
    } else {
        ensure!(
            config == root.join("fileroach.toml"),
            "SSH bootstrap config must be inside the approved root"
        );
        ([127, 0, 0, 1], Identity::load()?)
    };
    let contents = native::bootstrap_config(
        &approval.root,
        "other",
        &root,
        &approval.public_key,
        Some(SocketAddr::from((host, port))),
        None,
        &[],
    )?;
    write_config(&config, contents.as_bytes())?;
    println!("{}", encode_public_key(identity.public()));
    Ok(())
}

const INSTALL_SSH_PEER: &str = r#"
set -eu
umask 077
cd "$2"
directory=$(pwd -P)
printf '%s\n' "$directory"
uname -sm
IFS= read -r expected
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
test "${actual%% *}" = "$expected" || {
    printf '%s\n' 'SSH binary checksum changed during copy.' >&2
    exit 1
}
chmod 700 "$candidate"
"$candidate" install-ssh "$1" "$expected"
printf '%s' "$3" | "$bin/fileroach-$1" accept-bootstrap --config "$directory/fileroach.toml" --port "$4"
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

fn bootstrap_ssh(
    remote: &str,
    port: u16,
    local: &Path,
    roots: &Roots,
    public: &str,
    binary: Option<&Path>,
) -> Result<Provisioned> {
    let (host, directory) = remote
        .split_once(":/")
        .context("use [USER@]HOST:/absolute/path")?;
    let requested = format!("/{directory}");
    transport::validate_ssh_root(&requested)?;
    let forward = format!("{host}/{port}");
    transport::ssh_forward_target(&forward)?;
    let approval = Approval {
        root: roots.root.clone(),
        directory: PathBuf::from(&requested),
        public_key: public.into(),
    };
    let approval = serde_json::to_string(&approval)?;
    let mut child = transport::ssh_command(
        host,
        &[
            "sh",
            "-c",
            INSTALL_SSH_PEER,
            "--",
            env!("CARGO_PKG_VERSION"),
            &requested,
            &approval,
            &port.to_string(),
        ],
    )?
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .spawn()
    .context("start OpenSSH")?;
    let result = (|| -> Result<_> {
        let mut output = BufReader::new(child.stdout.take().expect("SSH output is piped"));
        let directory = ssh_line(&mut output).context("verify the SSH peer directory")?;
        let platform = ssh_line(&mut output).context("read the SSH peer platform")?;
        let (os, architecture) = platform
            .split_once(' ')
            .context("invalid SSH peer platform")?;
        transport::validate_ssh_root(&directory)?;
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
        let mut input = child.stdin.take().expect("SSH input is piped");
        writeln!(input, "{expected}")?;
        io::copy(&mut File::open(binary)?, &mut input).context("upload the SSH peer binary")?;
        drop(input);
        let key = ssh_line(&mut output).context("bootstrap the SSH peer identity")?;
        let remote_config = format!("{directory}/fileroach.toml");
        let launch = transport::ssh_command(
            host,
            &[
                "sh",
                "-c",
                r#"exec "${FILEROACH_STATE_DIR:-$HOME/.fileroach}/ssh-bin/fileroach-$1" sync --config "$2""#,
                "--",
                env!("CARGO_PKG_VERSION"),
                &remote_config,
            ],
        )?;
        Ok(Provisioned {
            key,
            endpoint: format!("ssh://{forward}"),
            remote_config: remote_config.into(),
            remote_start: std::iter::once(launch.get_program())
                .chain(launch.get_args())
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect(),
        })
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let provisioned = result?;
    ensure!(status.success(), "OpenSSH bootstrap exited with {status}");
    Ok(provisioned)
}

fn ssh_line(output: &mut impl BufRead) -> Result<String> {
    let mut line = String::new();
    output.take(4097).read_line(&mut line)?;
    ensure!(
        line.pop() == Some('\n') && !line.is_empty(),
        "invalid or missing SSH bootstrap reply"
    );
    Ok(line)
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
        .map_err(|error| anyhow::anyhow!("generate config staging filename: {error}"))?;
    Ok(hex::encode(random))
}

fn write_config(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("config requires a parent directory")?;
    let stage = parent.join(format!(".fileroach-config-{}", temp_suffix()?));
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
            Err(error) => return Err(error).context("publish the bootstrap config"),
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

fn shell_command(command: &[impl AsRef<str>]) -> String {
    command
        .iter()
        .map(|part| {
            let part = part.as_ref();
            if !part.is_empty()
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b'-' | b'_' | b'.' | b'/' | b':' | b'=' | b'@')
                })
            {
                part.to_owned()
            } else {
                transport::quote(part)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl Sandbox<'_> {
    fn command(&self, subcommand: &str, args: &[&str]) -> Vec<String> {
        [
            "npx",
            "--yes",
            "sandbox@5.0.0",
            subcommand,
            "--scope",
            self.scope,
            "--project",
            self.project,
        ]
        .into_iter()
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect()
    }

    fn run(&self, subcommand: &str, args: &[&str]) -> Result<String> {
        let argv = self.command(subcommand, args);
        let output = Process::new(&argv[0])
            .args(&argv[1..])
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

    fn provision(
        &self,
        root: &str,
        remote_dir: &Path,
        public: &str,
        port: u16,
        binary: Option<&Path>,
        publish: impl FnOnce(&str, &str) -> Result<()>,
    ) -> Result<Provisioned> {
        ensure!(remote_dir.is_absolute(), "use an absolute remote directory");
        ensure!(
            port != 0 && !self.name.starts_with('-'),
            "invalid Sandbox name or port"
        );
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
        validate_peer_websocket(&endpoint)?;
        let probe = self.run_guest(&[
            "sh",
            "-ec",
            r#"cd "$1"; uname -m; mktemp -d /tmp/.fileroach-peer.XXXXXXXX"#,
            "--",
            remote_dir.to_str().context("directory must be UTF-8")?,
        ])?;
        let (architecture, directory) = probe
            .split_once('\n')
            .context("invalid Sandbox probe reply")?;
        ensure!(
            directory
                .strip_prefix("/tmp/.fileroach-peer.")
                .is_some_and(|value| value.len() == 8
                    && value.bytes().all(|byte| byte.is_ascii_alphanumeric())),
            "unexpected Sandbox staging directory"
        );
        let result = (|| -> Result<_> {
            let binary = match binary {
                Some(path) => path.canonicalize().context("open the Sandbox binary")?,
                None => peer_release::resolve("Linux", architecture)?,
            };
            ensure!(
                binary.is_file(),
                "the Sandbox binary must be a regular file"
            );
            let binary_name = binary
                .to_str()
                .context("Sandbox binary path must be UTF-8")?;
            let expected = file_digest(&binary)?;
            let remote_bin = format!("{directory}/fileroach");
            let remote_config = format!("{directory}/fileroach.toml");
            let remote_state = format!("FILEROACH_STATE_DIR={directory}/.fileroach");
            let approval = serde_json::to_string(&Approval {
                root: root.into(),
                directory: remote_dir.into(),
                public_key: public.into(),
            })?;
            self.run(
                "copy",
                &[binary_name, &format!("{}:{remote_bin}", self.name)],
            )?;
            let key = self.run_guest(&[
                "sh",
                "-ec",
                r#"actual=$(sha256sum "$1")
test "${actual%% *}" = "$2" || {
    printf '%s\n' 'Sandbox binary checksum changed during copy.' >&2
    exit 1
}
chmod 700 "$1"
printf '%s' "$6" | env "$3" "$1" accept-bootstrap --config "$4" --sandbox --port "$5""#,
                "--",
                &remote_bin,
                &expected,
                &remote_state,
                &remote_config,
                &port.to_string(),
                &approval,
            ])?;
            publish(&key, &endpoint)?;
            let remote_start = self.command(
                "exec",
                &[
                    "--detach",
                    self.name,
                    "--",
                    "env",
                    &remote_state,
                    "FILEROACH_SANDBOX_PEER=1",
                    &remote_bin,
                    "sync",
                    "--config",
                    &remote_config,
                ],
            );
            Ok(Provisioned {
                key,
                endpoint,
                remote_config: remote_config.into(),
                remote_start,
            })
        })();
        if result.is_err() {
            let _ = self.run_guest(&["rm", "-r", "--", directory]);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::shell_command;

    #[test]
    fn start_command_quotes_a_config_path_with_spaces_and_apostrophes() {
        assert_eq!(
            shell_command(&["fileroach", "sync", "--config", "/work/team's config.toml"]),
            r#"fileroach sync --config '/work/team'"'"'s config.toml'"#,
        );
    }
}
