use crate::{identity::Identity, native::enrollment_config, network, peer_release, transport};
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
    #[arg(long, value_name = "DIR")]
    local_dir: PathBuf,
    /// Existing absolute directory to share on the other peer.
    #[arg(long, value_name = "DIR")]
    remote_dir: PathBuf,
    /// Shared root name in both configurations.
    #[arg(long, default_value = "project")]
    root: String,
    /// Write the enrolled configuration and endpoint as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Exchange public keys through an already trusted OpenSSH host.
    Ssh {
        /// SSH route and Fileroach listener port, such as ssh://buildbox/40441.
        endpoint: String,
        #[command(flatten)]
        roots: Roots,
        /// Fileroach executable on the SSH peer.
        #[arg(long, default_value = "fileroach")]
        peer_binary: String,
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
    port: u16,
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
        ensure!(
            roots.remote_dir.is_absolute(),
            "use an absolute remote directory"
        );
        let local = directory(&roots.local_dir)?;
        let config = target_config(explicit, &local)?;
        match fs::symlink_metadata(&config) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => bail!(
                "{} already exists. Select a new --config file for this enrollment",
                config.display()
            ),
        }
        let public = hex::encode(Identity::load()?.public());
        enrollment_config(&roots.root, &local, &public, None, None)?;
        let (key, endpoint, remote_config) = match &self {
            Self::Ssh {
                endpoint,
                peer_binary,
                ..
            } => {
                let address = endpoint
                    .strip_prefix("ssh://")
                    .context("use ssh://HOST/PEER_PORT")?;
                let (_, _, port) = transport::ssh_forward_target(address)?;
                let remote_config = roots.remote_dir.join("fileroach.toml");
                let config_name = remote_config
                    .to_str()
                    .context("config path must be UTF-8")?;
                let mut process = transport::ssh_enrollment(
                    endpoint,
                    &[peer_binary, "accept-enrollment", "--config", config_name],
                )?;
                let request = Approval {
                    root: roots.root.clone(),
                    directory: roots.remote_dir.clone(),
                    public_key: public,
                    port,
                };
                let mut child = process
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?;
                let sent = child
                    .stdin
                    .take()
                    .context("SSH input unavailable")?
                    .write_all(&serde_json::to_vec(&request)?);
                let output = child.wait_with_output()?;
                ensure!(
                    output.status.success(),
                    "SSH enrollment failed. Check the verified login and the peer executable"
                );
                sent?;
                (
                    String::from_utf8(output.stdout)?.trim().to_owned(),
                    endpoint.clone(),
                    Some(remote_config),
                )
            }
            Self::Vercel {
                sandbox,
                scope,
                project,
                port,
                peer_binary,
                ..
            } => {
                let sandbox = Sandbox {
                    name: sandbox,
                    scope,
                    project,
                };
                let (key, endpoint) =
                    sandbox.start(roots, &public, *port, peer_binary.as_deref())?;
                (key, endpoint, None)
            }
        };
        let contents = enrollment_config(&roots.root, &local, &key, None, Some(endpoint.clone()))?;
        write_config(&config, contents.as_bytes())?;
        if roots.json {
            println!(
                "{}",
                serde_json::json!({"type":"enrolled", "root":roots.root,
                "endpoint":endpoint, "config":config, "remote_config":remote_config, "public_key":key})
            );
        } else {
            println!("Enrolled {} over {}", roots.root, endpoint);
            println!("Local config {}", config.display());
            if let Some(path) = remote_config {
                println!(
                    "On the SSH peer, run fileroach sync from {}",
                    path.parent().unwrap().display()
                );
            }
            println!("Run fileroach sync with this config to connect.");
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
        approval.directory.is_absolute() && approval.port != 0,
        "invalid enrollment directory or port"
    );
    let root = directory(&approval.directory)?;
    let config = target_config(explicit, &root)?;
    ensure!(
        config == root.join("fileroach.toml"),
        "SSH enrollment config must be inside the approved root"
    );
    let contents = enrollment_config(
        &approval.root,
        &root,
        &approval.public_key,
        Some(SocketAddr::from(([127, 0, 0, 1], approval.port))),
        None,
    )?;
    let identity = Identity::load()?;
    write_config(&config, contents.as_bytes())?;
    println!("{}", hex::encode(identity.public()));
    Ok(())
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
        roots: &Roots,
        public: &str,
        port: u16,
        binary: Option<&Path>,
    ) -> Result<(String, String)> {
        ensure!(
            port != 0 && !self.name.starts_with('-'),
            "invalid Sandbox name or port"
        );
        self.run_guest(&[
            "test",
            "-d",
            roots
                .remote_dir
                .to_str()
                .context("directory must be UTF-8")?,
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
            None => peer_release::resolve_linux(&self.run_guest(&["uname", "-m"])?)?,
        };
        ensure!(
            binary.is_file(),
            "the Sandbox binary must be a regular file"
        );
        let binary_name = binary
            .to_str()
            .context("Sandbox binary path must be UTF-8")?;
        let mut binary_file = File::open(&binary)?;
        let mut hash = Sha256::new();
        io::copy(&mut binary_file, &mut hash)?;
        let expected = hex::encode(hash.finalize());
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
            &roots.root,
            &roots.remote_dir,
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
