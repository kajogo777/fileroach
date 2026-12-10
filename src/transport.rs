use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use crate::settings::Endpoint;

#[derive(Clone, Default)]
pub struct Process(Arc<ProcessState>);

#[derive(Default)]
struct ProcessState {
    child: Mutex<Option<Child>>,
    stopped: AtomicBool,
}

impl Process {
    pub fn terminate(&self) {
        self.0.stopped.store(true, Ordering::Relaxed);
        if let Some(child) = self.0.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
}

pub struct Connection {
    process: Process,
    output: Option<ChildStdout>,
    input: Option<ChildStdin>,
}

impl Connection {
    pub fn pipes(&mut self) -> Result<(ChildStdout, ChildStdin)> {
        Ok((
            self.output.take().context("remote stdout unavailable")?,
            self.input.take().context("remote stdin unavailable")?,
        ))
    }

    pub fn finish(&mut self) -> Result<()> {
        loop {
            let status = self
                .process
                .0
                .child
                .lock()
                .unwrap()
                .as_mut()
                .expect("running process")
                .try_wait()?;
            if let Some(status) = status {
                ensure!(status.success(), "remote process exited with {status}");
                return Ok(());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let child = self.process.0.child.lock().unwrap().take();
        if let Some(mut child) = child
            && matches!(child.try_wait(), Ok(None))
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn is_network_peer(endpoint: &str) -> bool {
    ["https://", "wss://", "ws://"]
        .iter()
        .any(|scheme| endpoint.starts_with(scheme))
}

pub fn validate_endpoint(endpoint: &str) -> Result<()> {
    if let Some(address) = endpoint.strip_prefix("ssh://") {
        ssh(address)?;
    } else if let Some(address) = endpoint.strip_prefix("docker:") {
        docker(address)?;
    } else if let Some(path) = endpoint.strip_prefix("local:") {
        ensure!(
            Path::new(path).is_absolute(),
            "local: endpoint needs an absolute directory"
        );
    } else {
        ensure!(
            is_network_peer(endpoint),
            "use ssh://HOST/path, docker:CONTAINER/path, local:/path, or https://HOST"
        );
    }
    Ok(())
}

pub fn destination(endpoint: &Endpoint, child: Option<&str>) -> Result<(String, PathBuf)> {
    let child = child.unwrap_or("");
    match endpoint {
        Endpoint::Command(argv) => Ok((serde_json::to_string(argv)?, PathBuf::from(child))),
        Endpoint::Address(endpoint) => {
            if let Some(address) = endpoint.strip_prefix("ssh://") {
                let (host, port, root) = ssh_target(address)?;
                let (user, name) = host.split_once('@').unwrap_or(("", host));
                Ok((
                    format!(
                        "ssh://{user}@{}:{}",
                        name.to_ascii_lowercase(),
                        port.unwrap_or(22)
                    ),
                    Path::new(&root).join(child),
                ))
            } else if let Some(address) = endpoint.strip_prefix("docker:") {
                let (container, root) = docker_target(address)?;
                Ok((format!("docker:{container}"), Path::new(&root).join(child)))
            } else if let Some(base) = endpoint.strip_prefix("local:") {
                let base = Path::new(base);
                ensure!(
                    !base
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir)),
                    "local: endpoint cannot contain .."
                );
                let base = base
                    .canonicalize()
                    .unwrap_or_else(|_| base.components().collect());
                let path = base.join(child);
                Ok(("local:".into(), path.canonicalize().unwrap_or(path)))
            } else {
                Ok((endpoint.clone(), PathBuf::from(child)))
            }
        }
    }
}

pub fn connect(
    endpoint: &Endpoint,
    token_env: Option<&str>,
    base: &Path,
    process: &Process,
) -> Result<Connection> {
    let Endpoint::Address(endpoint) = endpoint else {
        let Endpoint::Command(argv) = endpoint else {
            unreachable!()
        };
        let (program, args) = argv.split_first().context("empty process transport")?;
        return spawn(Command::new(program).args(args).current_dir(base), process)
            .context("start process transport");
    };
    let bootstrap = endpoint.starts_with("ssh://") || endpoint.starts_with("docker:");
    let mut command = if let Some(address) = endpoint.strip_prefix("ssh://") {
        ssh(address)?
    } else if let Some(address) = endpoint.strip_prefix("docker:") {
        docker(address)?
    } else if is_network_peer(endpoint) {
        let token_env = token_env.context("configure token_env for the network endpoint")?;
        let token = std::env::var_os(token_env)
            .with_context(|| format!("set {token_env} for the network endpoint"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["dial", endpoint])
            .env("FILEROACH_PEER_TOKEN", token);
        command
    } else if let Some(root) = endpoint.strip_prefix("local:") {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["agent", "--stdio", root]);
        command
    } else {
        bail!("invalid remote_endpoint");
    };
    let mut connection = spawn(&mut command, process).context("start remote transport")?;
    if bootstrap {
        provision(&mut connection).with_context(|| format!("launch Fileroach at {endpoint:?}"))?;
    }
    Ok(connection)
}

const BOOTSTRAP: &str = r#"
set -eu
root=$1
if command -v fileroach >/dev/null 2>&1; then
    printf 'fileroach ready
'
    exec fileroach agent --stdio "$root"
fi
dir=$(mktemp -d "${TMPDIR:-/tmp}/fileroach-agent.XXXXXXXX")
trap 'rm -f "$dir/fileroach"; rmdir "$dir"' EXIT
printf 'fileroach install %s %s
' "$(uname -s)" "$(uname -m)"
IFS=' ' read -r size digest
head -c "$size" > "$dir/fileroach"
if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$dir/fileroach")
else
    actual=$(shasum -a 256 "$dir/fileroach")
fi
test "${actual%% *}" = "$digest"
chmod 700 "$dir/fileroach"
printf 'fileroach ready
'
"$dir/fileroach" agent --stdio "$root"
"#;

fn provision(connection: &mut Connection) -> Result<()> {
    let stdout = connection
        .output
        .as_mut()
        .context("agent stdout unavailable")?;
    let status = preamble(stdout)?;
    if status == "fileroach ready" {
        return Ok(());
    }
    let parts: Vec<_> = status.split_ascii_whitespace().collect();
    let ["fileroach", "install", os, arch] = parts.as_slice() else {
        bail!("peer did not return a Fileroach bootstrap response");
    };
    let os = match *os {
        "Darwin" => "darwin",
        "Linux" => "linux",
        _ => bail!("unsupported agent operating system"),
    };
    let arch = match *arch {
        "arm64" | "aarch64" => "aarch64",
        "x86_64" | "amd64" => "x86_64",
        _ => bail!("unsupported agent architecture"),
    };
    let local_os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let path = if os == local_os && arch == std::env::consts::ARCH {
        std::env::current_exe()?
    } else {
        let directory = std::env::var_os("FILEROACH_AGENT_DIR").context(
            "install Fileroach on the remote or set FILEROACH_AGENT_DIR to compatible builds",
        )?;
        PathBuf::from(directory).join(format!("fileroach-{os}-{arch}"))
    };
    let mut binary =
        File::open(&path).with_context(|| format!("open agent executable {}", path.display()))?;
    let size = binary.metadata()?.len();
    ensure!(
        (1..=32 * 1024 * 1024).contains(&size),
        "invalid Fileroach agent executable size"
    );
    let mut digest = Sha256::new();
    ensure!(
        io::copy(&mut (&mut binary).take(size), &mut digest)? == size,
        "read incomplete Fileroach agent"
    );
    binary.seek(SeekFrom::Start(0))?;
    let input = connection
        .input
        .as_mut()
        .context("agent stdin unavailable")?;
    writeln!(input, "{size} {}", hex::encode(digest.finalize()))?;
    ensure!(
        io::copy(&mut binary.take(size), input)? == size,
        "upload incomplete Fileroach agent"
    );
    input.flush()?;
    ensure!(
        preamble(stdout)? == "fileroach ready",
        "agent could not verify its installation"
    );
    Ok(())
}

fn preamble(input: &mut impl Read) -> Result<String> {
    let mut line = Vec::new();
    // Consume exactly the preamble. Buffered read-ahead could take bytes
    // that belong to the framed protocol and cannot be put back on the pipe.
    for _ in 0..512 {
        let mut byte = [0];
        input.read_exact(&mut byte)?;
        if byte[0] == b'\n' {
            return Ok(String::from_utf8(line)?);
        }
        line.push(byte[0]);
    }
    bail!("missing or oversized Fileroach bootstrap response")
}

fn spawn(command: &mut Command, process: &Process) -> Result<Connection> {
    let mut slot = process.0.child.lock().unwrap();
    ensure!(
        !process.0.stopped.load(Ordering::Relaxed),
        "session is stopping"
    );
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let input = child.stdin.take();
    let output = child.stdout.take();
    *slot = Some(child);
    Ok(Connection {
        process: process.clone(),
        output,
        input,
    })
}

pub(crate) fn ssh_target(address: &str) -> Result<(&str, Option<u16>, String)> {
    let (host, path) = address
        .split_once('/')
        .context("SSH remote requires an absolute workspace path")?;
    let (host, port) = match host.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse::<u16>().context("invalid SSH port")?)),
        None => (host, None),
    };
    ensure!(valid_host(host), "invalid SSH host");
    let root = format!("/{path}");
    validate_root(&root)?;
    Ok((host, port, root))
}

fn ssh(address: &str) -> Result<Command> {
    let (host, port, root) = ssh_target(address)?;
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ServerAliveCountMax=3",
    ]);
    if let Some(port) = port {
        command.args(["-p", &port.to_string()]);
    }
    // SSH's remote shell sees a fixed script and one separately quoted argument.
    let command_line = format!("sh -c {} -- {}", quote(BOOTSTRAP), quote(&root));
    command.args(["--", host, &command_line]);
    Ok(command)
}

pub(crate) fn ssh_forward_target(address: &str) -> Result<(&str, Option<u16>, u16)> {
    let (host, ssh_port, destination) = ssh_target(address)?;
    let port = destination[1..]
        .parse::<u16>()
        .context("use ssh://HOST/PEER_PORT for a paired listener")?;
    ensure!(port != 0, "paired listener port must be nonzero");
    Ok((host, ssh_port, port))
}

/// Carries opaque peer records to a remote listener through an authenticated SSH hop.
pub(crate) fn forward_ssh(address: &str) -> Result<(UnixStream, Forwarded)> {
    let (host, ssh_port, port) = ssh_forward_target(address)?;
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
    ]);
    if let Some(ssh_port) = ssh_port {
        command.args(["-p", &ssh_port.to_string()]);
    }
    command.args(["-W", &format!("127.0.0.1:{port}"), "--", host]);
    bridge_ssh(command)
}

fn bridge_ssh(mut command: Command) -> Result<(UnixStream, Forwarded)> {
    let (channel, bridge) = UnixStream::pair()?;
    let mut send = bridge.try_clone()?;
    let mut receive = bridge;
    let mut child = command
        // Keep terminal interrupts from closing the tunnel before Fileroach flushes.
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().expect("SSH tunnel stdin");
    let mut output = child.stdout.take().expect("SSH tunnel stdout");
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut send, &mut input);
    });
    let download = thread::spawn(move || {
        let _ = io::copy(&mut output, &mut receive);
        let _ = receive.shutdown(Shutdown::Write);
    });
    Ok((
        channel,
        Forwarded {
            child,
            upload: Some(upload),
            download: Some(download),
        },
    ))
}

pub(crate) fn ssh_command(address: &str, arguments: &[&str]) -> Result<Command> {
    let (host, port, _) = ssh_target(address)?;
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
    ]);
    if let Some(port) = port {
        command.args(["-p", &port.to_string()]);
    }
    let remote = arguments
        .iter()
        .map(|value| quote(value))
        .collect::<Vec<_>>()
        .join(" ");
    command.args(["--", host, &remote]);
    Ok(command)
}

fn managed_address(address: &str) -> Option<String> {
    let (host, destination) = address.split_once('/')?;
    destination
        .starts_with('/')
        .then(|| format!("{host}{destination}"))
}

pub(crate) fn is_managed_ssh(endpoint: &str) -> bool {
    endpoint
        .strip_prefix("ssh://")
        .and_then(|address| address.split_once('/'))
        .is_some_and(|(_, destination)| destination.starts_with('/'))
}

pub(crate) fn validate_ssh_route(address: &str) -> Result<()> {
    match managed_address(address) {
        Some(address) => ssh_target(&address).map(|_| ()),
        None => ssh_forward_target(address).map(|_| ()),
    }
}

pub(crate) fn ssh_socket(address: &str) -> Result<(UnixStream, Forwarded)> {
    match managed_address(address) {
        Some(address) => {
            let (_, _, root) = ssh_target(&address)?;
            bridge_ssh(ssh_command(
                &address,
                &[
                    "sh",
                    "-c",
                    r#"exec "${FILEROACH_STATE_DIR:-$HOME/.fileroach}/ssh-bin/fileroach-$2" serve-ssh --config "$1/fileroach.toml""#,
                    "--",
                    &root,
                    env!("CARGO_PKG_VERSION"),
                ],
            )?)
        }
        None => forward_ssh(address),
    }
}

pub(crate) struct Forwarded {
    child: Child,
    upload: Option<thread::JoinHandle<()>>,
    download: Option<thread::JoinHandle<()>>,
}

impl Drop for Forwarded {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for worker in [self.upload.take(), self.download.take()]
            .into_iter()
            .flatten()
        {
            let _ = worker.join();
        }
    }
}

fn docker_target(address: &str) -> Result<(&str, String)> {
    let (container, root) = match address.split_once('/') {
        Some((container, path)) => (container, format!("/{path}")),
        None => (address, "/workspace".into()),
    };
    ensure!(valid_name(container), "invalid Docker container name or ID");
    validate_root(&root)?;
    Ok((container, root))
}

fn docker(address: &str) -> Result<Command> {
    let (container, root) = docker_target(address)?;
    let mut command = Command::new("docker");
    command.args(["exec", "-i", container, "sh", "-c", BOOTSTRAP, "--", &root]);
    Ok(command)
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn valid_host(host: &str) -> bool {
    match host.split_once('@') {
        Some((user, host)) => valid_name(user) && valid_name(host),
        None => valid_name(host),
    }
}

fn valid_name(part: &str) -> bool {
    part.as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn validate_root(root: &str) -> Result<()> {
    ensure!(
        root.starts_with('/')
            && root != "/"
            && !root.contains(['\n', '\r', '\0'])
            && root[1..]
                .split('/')
                .all(|part| !matches!(part, "" | "." | "..")),
        "remote workspace must be an absolute directory path"
    );
    Ok(())
}
