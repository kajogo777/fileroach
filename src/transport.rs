use anyhow::{Context, Result, ensure};
use std::{
    io,
    net::Shutdown,
    os::unix::{net::UnixStream, process::CommandExt},
    process::{Child, Command, Stdio},
    thread,
};

fn ssh_host(authority: &str) -> Result<(&str, Option<u16>)> {
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse::<u16>().context("invalid SSH port")?)),
        None => (authority, None),
    };
    ensure!(valid_host(host), "invalid SSH host");
    Ok((host, port))
}

pub(crate) fn ssh_forward_target(address: &str) -> Result<(&str, Option<u16>, u16)> {
    let (authority, destination) = address
        .split_once('/')
        .context("use ssh://HOST/PEER_PORT for a paired listener")?;
    let (host, ssh_port) = ssh_host(authority)?;
    let port = destination
        .parse::<u16>()
        .context("use ssh://HOST/PEER_PORT for a paired listener")?;
    ensure!(port != 0, "paired listener port must be nonzero");
    Ok((host, ssh_port, port))
}

/// Carries opaque peer records to a remote listener through an authenticated SSH hop.
pub(crate) fn forward_ssh(address: &str) -> Result<(UnixStream, Forwarded)> {
    let (host, ssh_port, port) = ssh_forward_target(address)?;
    let mut command = openssh(ssh_port, "ConnectTimeout=5");
    command.args(["-W", &format!("127.0.0.1:{port}"), "--", host]);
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

fn openssh(port: Option<u16>, timeout: &str) -> Command {
    let mut command = Command::new("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        timeout,
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
    ]);
    if let Some(port) = port {
        command.args(["-p", &port.to_string()]);
    }
    command
}

#[cfg(feature = "cli")]
pub(crate) fn ssh_command(authority: &str, arguments: &[&str]) -> Result<Command> {
    let (host, port) = ssh_host(authority)?;
    let mut command = openssh(port, "ConnectTimeout=10");
    let remote = arguments
        .iter()
        .map(|value| quote(value))
        .collect::<Vec<_>>()
        .join(" ");
    command.args(["--", host, &remote]);
    Ok(command)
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

#[cfg(feature = "cli")]
pub(crate) fn quote(value: &str) -> String {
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

#[cfg(feature = "cli")]
pub(crate) fn validate_ssh_root(root: &str) -> Result<()> {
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
