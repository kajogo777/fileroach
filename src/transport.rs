use anyhow::{Context, Result, ensure};
use std::{
    io,
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Child, Command, Stdio},
    thread,
};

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
