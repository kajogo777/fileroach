use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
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

pub fn connect(endpoint: &str) -> Result<Connection> {
    let mut command = if let Some(address) = endpoint.strip_prefix("ssh://") {
        ssh(address)?
    } else if let Some(address) = endpoint.strip_prefix("docker:") {
        docker(address)?
    } else if endpoint.starts_with("https://")
        || endpoint.starts_with("wss://")
        || endpoint.starts_with("ws://")
    {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["dial", endpoint]);
        command
    } else if let Some(root) = endpoint.strip_prefix("local:") {
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["agent", "--stdio", "--root", root]);
        command
    } else {
        bail!("use ssh://HOST/absolute/path, docker:CONTAINER[/absolute/path], or local:PATH");
    };
    spawn(&mut command).with_context(|| format!("start peer at {endpoint:?}"))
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
        .context("SSH peer requires an absolute workspace path")?;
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
        "ServerAliveCountMax=3",
    ]);
    if let Some(port) = port {
        command.args(["-p", &port.to_string()]);
    }
    // OpenSSH passes this argument through the peer's login shell.
    let command_line = format!(
        "bento agent --stdio --root '{}'",
        root.replace('\'', "'\"'\"'")
    );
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
    command.args([
        "exec", "-i", container, "bento", "agent", "--stdio", "--root", &root,
    ]);
    Ok(command)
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
        "peer workspace must be an absolute directory path"
    );
    Ok(())
}
