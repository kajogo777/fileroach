use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

pub struct Connection(Child);

impl Connection {
    pub fn pipes(&mut self) -> Result<(ChildStdout, ChildStdin)> {
        Ok((
            self.0.stdout.take().context("peer stdout unavailable")?,
            self.0.stdin.take().context("peer stdin unavailable")?,
        ))
    }

    pub fn finish(&mut self) -> Result<()> {
        let status = self.0.wait()?;
        ensure!(status.success(), "peer process exited with {status}");
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

pub fn is_network_peer(endpoint: &str) -> bool {
    ["https://", "wss://", "ws://"]
        .iter()
        .any(|scheme| endpoint.starts_with(scheme))
}

pub fn connect(endpoint: &str) -> Result<Connection> {
    let bootstrap = endpoint.starts_with("ssh://") || endpoint.starts_with("docker:");
    let mut command = if let Some(address) = endpoint.strip_prefix("ssh://") {
        ssh(address)?
    } else if let Some(address) = endpoint.strip_prefix("docker:") {
        docker(address)?
    } else if is_network_peer(endpoint) {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["dial", endpoint]);
        command
    } else if let Some(root) = endpoint.strip_prefix("local:") {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["agent", "--stdio", "--root", root]);
        command
    } else {
        bail!(
            "use ssh://HOST/absolute/path, docker:CONTAINER[/absolute/path], local:PATH, or https://HOST"
        );
    };
    let mut connection = spawn(&mut command).context("start peer transport")?;
    if bootstrap {
        provision(&mut connection)
            .with_context(|| format!("launch Fileroach agent at {endpoint:?}"))?;
    }
    Ok(connection)
}

const BOOTSTRAP: &str = r#"
set -eu
root=$1
if command -v fileroach >/dev/null 2>&1; then
    printf 'fileroach ready
'
    exec fileroach agent --stdio --root "$root"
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
"$dir/fileroach" agent --stdio --root "$root"
"#;

fn provision(connection: &mut Connection) -> Result<()> {
    let stdout = connection
        .0
        .stdout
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
    let path = if os == std::env::consts::OS && arch == std::env::consts::ARCH {
        std::env::current_exe()?
    } else {
        let (directory, name) = std::env::var_os("FILEROACH_AGENT_DIR")
            .map(|directory| (directory, "fileroach"))
            .or_else(|| std::env::var_os("BENTO_AGENT_DIR").map(|directory| (directory, "bento")))
            .context(
                "install Fileroach on the remote or set FILEROACH_AGENT_DIR to compatible builds",
            )?;
        PathBuf::from(directory).join(format!("{name}-{os}-{arch}"))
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
        .0
        .stdin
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

pub fn external(argv: &[OsString]) -> Result<Connection> {
    let (program, args) = argv
        .split_first()
        .context("provide a program after --exec --")?;
    spawn(Command::new(program).args(args)).context("start process transport")
}

fn spawn(command: &mut Command) -> Result<Connection> {
    Ok(Connection(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    ))
}

fn ssh(address: &str) -> Result<Command> {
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

fn docker(address: &str) -> Result<Command> {
    let (container, root) = match address.split_once('/') {
        Some((container, path)) => (container, format!("/{path}")),
        None => (address, "/workspace".into()),
    };
    ensure!(valid_name(container), "invalid Docker container name or ID");
    validate_root(&root)?;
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
