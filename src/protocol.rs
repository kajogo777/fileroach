use crate::workspace::{Manifest, Snapshot, Workspace, valid_path};
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufRead, Read, Write},
    path::Path,
};

const VERSION: u8 = 1;
const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
enum Request {
    Hello {
        version: u8,
        ignore: Vec<String>,
    },
    Scan,
    Get {
        path: String,
        file: Snapshot,
    },
    Put {
        path: String,
        file: Snapshot,
        before: Option<Snapshot>,
    },
    Delete {
        path: String,
        before: Snapshot,
    },
}

#[derive(Deserialize, Serialize)]
enum Reply {
    Hello { version: u8, id: String },
    Manifest(Manifest),
    Unchanged,
    Ready,
    Done,
    Error(String),
}

fn send(writer: &mut impl Write, message: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(
        bytes.len() <= MAX_FRAME,
        "protocol frame exceeds size limit"
    );
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn receive<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let size = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&size),
        "invalid protocol frame size"
    );
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn copy_file(reader: &mut dyn Read, writer: &mut impl Write, size: u64) -> Result<()> {
    let transferred = io::copy(&mut reader.take(size), writer)?;
    ensure!(transferred == size, "source shrank during transfer");
    writer.flush()?;
    Ok(())
}

/// Client end of a Bento protocol stream.
pub struct Peer<R, W> {
    reader: R,
    writer: W,
    manifest: Option<Manifest>,
}

impl<R: BufRead, W: Write> Peer<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Self {
            reader,
            writer,
            manifest: None,
        }
    }

    fn request(&mut self, request: Request) -> Result<Reply> {
        send(&mut self.writer, &request)?;
        self.reply()
    }

    fn reply(&mut self) -> Result<Reply> {
        match receive(&mut self.reader)? {
            Reply::Error(error) => bail!("peer: {error}"),
            reply => Ok(reply),
        }
    }

    pub(crate) fn hello(&mut self, ignore: &[String]) -> Result<String> {
        match self.request(Request::Hello {
            version: VERSION,
            ignore: ignore.to_vec(),
        })? {
            Reply::Hello {
                version: VERSION,
                id,
            } => Ok(id),
            _ => bail!("incompatible Bento peer protocol"),
        }
    }

    pub(crate) fn scan(&mut self) -> Result<&Manifest> {
        match self.request(Request::Scan)? {
            Reply::Manifest(tree) => {
                ensure!(
                    tree.keys().all(|p| valid_path(p)),
                    "peer supplied invalid workspace paths"
                );
                self.manifest = Some(tree);
            }
            Reply::Unchanged => {}
            _ => bail!("expected a peer workspace manifest"),
        }
        self.manifest
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("peer skipped the initial manifest"))
    }

    pub(crate) fn get(
        &mut self,
        path: &str,
        file: &Snapshot,
        receive_file: impl FnOnce(&mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        let reply = self.request(Request::Get {
            path: path.into(),
            file: file.clone(),
        })?;
        ensure!(matches!(reply, Reply::Ready), "peer did not start download");
        let mut body = (&mut self.reader).take(file.size);
        receive_file(&mut body)?;
        ensure!(body.limit() == 0, "incomplete download");
        Ok(())
    }

    pub(crate) fn put(
        &mut self,
        path: &str,
        file: &Snapshot,
        before: Option<&Snapshot>,
        mut body: impl Read,
    ) -> Result<()> {
        let reply = self.request(Request::Put {
            path: path.into(),
            file: file.clone(),
            before: before.cloned(),
        })?;
        ensure!(matches!(reply, Reply::Ready), "peer did not accept upload");
        copy_file(&mut body, &mut self.writer, file.size)?;
        ensure!(
            matches!(self.reply()?, Reply::Done),
            "peer did not acknowledge upload"
        );
        Ok(())
    }

    pub(crate) fn delete(&mut self, path: &str, before: &Snapshot) -> Result<()> {
        let reply = self.request(Request::Delete {
            path: path.into(),
            before: before.clone(),
        })?;
        ensure!(
            matches!(reply, Reply::Done),
            "peer did not acknowledge deletion"
        );
        Ok(())
    }
}

/// Serve a single client with access to the specified workspace root.
pub fn serve(root: &Path, mut reader: impl BufRead, mut writer: impl Write) -> Result<()> {
    let Request::Hello {
        version: VERSION,
        ignore,
    } = receive(&mut reader)?
    else {
        send(
            &mut writer,
            &Reply::Error("incompatible Bento peer protocol".into()),
        )?;
        bail!("incompatible Bento peer protocol");
    };
    let mut workspace = match Workspace::open(root, &ignore) {
        Ok(workspace) => workspace,
        Err(error) => {
            send(&mut writer, &Reply::Error(format!("{error:#}")))?;
            return Err(error);
        }
    };
    send(
        &mut writer,
        &Reply::Hello {
            version: VERSION,
            id: workspace.id.clone(),
        },
    )?;
    let mut manifest = None;
    while !reader.fill_buf()?.is_empty() {
        let request = receive(&mut reader)?;
        if let Err(error) = handle(
            &mut workspace,
            request,
            &mut manifest,
            &mut reader,
            &mut writer,
        ) {
            let _ = send(&mut writer, &Reply::Error(format!("{error:#}")));
            return Err(error);
        }
    }
    Ok(())
}

fn handle(
    workspace: &mut Workspace,
    request: Request,
    manifest: &mut Option<Manifest>,
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<()> {
    match request {
        Request::Scan => {
            let current = workspace.scan()?;
            if manifest.as_ref() == Some(&current) {
                send(writer, &Reply::Unchanged)
            } else {
                let reply = Reply::Manifest(current);
                send(writer, &reply)?;
                if let Reply::Manifest(current) = reply {
                    *manifest = Some(current);
                }
                Ok(())
            }
        }
        Request::Get { path, file } => {
            let mut body = workspace.open_file(&path, &file)?;
            send(writer, &Reply::Ready)?;
            copy_file(&mut body, writer, file.size)
        }
        Request::Put { path, file, before } => {
            workspace.check_path(&path)?;
            send(writer, &Reply::Ready)?;
            workspace.put(&path, &file, before.as_ref(), reader)?;
            send(writer, &Reply::Done)
        }
        Request::Delete { path, before } => {
            workspace.delete(&path, &before)?;
            send(writer, &Reply::Done)
        }
        Request::Hello { .. } => bail!("unexpected Bento handshake"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Direction, SyncSession};
    use std::{fs, io::BufReader, os::unix::net::UnixStream, thread};

    struct DropAcknowledgement {
        stream: UnixStream,
        enabled: bool,
        disconnected: bool,
    }

    impl Write for DropAcknowledgement {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.enabled && bytes == b"\"Done\"" {
                self.disconnected = true;
                self.stream.shutdown(std::net::Shutdown::Both)?;
            }
            if self.disconnected {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.stream.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    fn session(
        local: &Path,
        remote: &Path,
        drop_ack: bool,
        run: impl FnOnce(&mut SyncSession<BufReader<UnixStream>, UnixStream>),
    ) {
        let (client, server) = UnixStream::pair().unwrap();
        thread::scope(|scope| {
            let agent = scope.spawn(move || {
                let reader = BufReader::new(server.try_clone().unwrap());
                let writer = DropAcknowledgement {
                    stream: server,
                    enabled: drop_ack,
                    disconnected: false,
                };
                serve(remote, reader, writer)
            });
            let peer = Peer::new(BufReader::new(client.try_clone().unwrap()), client);
            let mut session = SyncSession::new(local, peer, &[], Direction::Both).unwrap();
            run(&mut session);
            drop(session);
            assert_eq!(agent.join().unwrap().is_err(), drop_ack);
        });
    }

    #[test]
    fn a_lost_acknowledgement_cannot_overwrite_a_later_edit() {
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        let left = local.path().join("file");
        let right = remote.path().join("file");
        fs::write(&left, "original").unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });

        fs::write(&left, "uploaded").unwrap();
        session(local.path(), remote.path(), true, |sync| {
            assert!(sync.sync(false).is_err());
        });
        assert_eq!(fs::read_to_string(&right).unwrap(), "uploaded");
        fs::write(&left, "original").unwrap();
        session(local.path(), remote.path(), false, |sync| {
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Conflict);
            assert_eq!(fs::read_to_string(&left).unwrap(), "original");
            fs::write(&right, "original").unwrap();
            assert!(sync.sync(false).unwrap().is_empty());
            fs::write(&left, "resolved").unwrap();
            assert_eq!(sync.sync(false).unwrap()[0].action, Action::Send);
        });
        assert_eq!(fs::read_to_string(&right).unwrap(), "resolved");
    }
}
