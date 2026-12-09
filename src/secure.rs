use crate::identity::{Identity, PublicKey};
use anyhow::{Context, Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, HandshakeState, TransportState};
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    net::TcpStream,
    os::fd::{AsFd, BorrowedFd},
    sync::{Arc, Mutex},
    time::Duration,
};

const SUITE: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const DOMAIN: &[u8] = b"fileroach-peer-v1";
const RECORD: usize = 32 * 1024;
const TAG: usize = 16;
const MAX_CONTROL: usize = 256 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(35);

pub struct Channel {
    pub reader: BufReader<Reader>,
    pub writer: BufWriter<Writer>,
    pub remote: PublicKey,
}

impl Channel {
    pub fn dial(mut socket: TcpStream, identity: &Identity, remote: &PublicKey) -> Result<Self> {
        configure(&socket)?;
        let mut state = builder(identity)?
            .remote_public_key(remote)?
            .build_initiator()?;
        let mut frame = [0; 128];
        let n = state.write_message(&[], &mut frame)?;
        write_frame(&mut socket, &frame[..n])?;
        read_handshake(&mut socket, &mut state)?;
        let mut channel = Self::open(socket, state, *remote)?;
        channel.writer.write_all(b"\x01")?;
        channel.writer.flush()?;
        channel.confirm()?;
        Ok(channel)
    }

    pub fn accept(
        mut socket: TcpStream,
        identity: &Identity,
        known: impl Fn(&PublicKey) -> bool,
    ) -> Result<Self> {
        configure(&socket)?;
        let mut state = builder(identity)?.build_responder()?;
        read_handshake(&mut socket, &mut state)?;
        let remote = state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .context("handshake did not identify the remote peer")?;
        ensure!(known(&remote), "peer key is not enrolled");
        let mut frame = [0; 128];
        let n = state.write_message(&[], &mut frame)?;
        write_frame(&mut socket, &frame[..n])?;
        let mut channel = Self::open(socket, state, remote)?;
        channel.confirm()?;
        channel.writer.write_all(b"\x01")?;
        channel.writer.flush()?;
        Ok(channel)
    }

    fn open(socket: TcpStream, state: HandshakeState, remote: PublicKey) -> Result<Self> {
        let cipher = Arc::new(Mutex::new(state.into_transport_mode()?));
        let reader = Reader {
            socket: socket.try_clone()?,
            cipher: Arc::clone(&cipher),
            sealed: vec![0; RECORD + TAG],
            plain: vec![0; RECORD],
            start: 0,
            end: 0,
        };
        let writer = Writer {
            socket,
            cipher,
            frame: vec![0; 2 + RECORD + TAG],
        };
        Ok(Self {
            reader: BufReader::with_capacity(RECORD, reader),
            writer: BufWriter::with_capacity(RECORD, writer),
            remote,
        })
    }

    fn confirm(&mut self) -> Result<()> {
        let mut confirm = [0];
        self.reader.read_exact(&mut confirm)?;
        ensure!(confirm == [1], "invalid peer key confirmation");
        Ok(())
    }

    pub fn exchange<T: Serialize, U: DeserializeOwned>(&mut self, message: &T) -> Result<U> {
        self.send(message)?;
        self.receive()
    }

    pub fn send(&mut self, message: &impl Serialize) -> Result<()> {
        let data = serde_json::to_vec(message)?;
        ensure!(data.len() <= MAX_CONTROL, "peer setup message is too large");
        self.writer.write_all(&(data.len() as u32).to_be_bytes())?;
        self.writer.write_all(&data)?;
        self.writer.flush()?;
        Ok(())
    }

    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut size = [0; 4];
        self.reader.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        ensure!(
            (1..=MAX_CONTROL).contains(&size),
            "invalid peer setup message size"
        );
        let mut data = vec![0; size];
        self.reader.read_exact(&mut data)?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn finish_setup(&self) -> io::Result<()> {
        let socket = &self.reader.get_ref().socket;
        socket.set_read_timeout(Some(IO_TIMEOUT))?;
        socket.set_write_timeout(Some(IO_TIMEOUT))
    }

    pub fn socket(&self) -> &TcpStream {
        &self.reader.get_ref().socket
    }
}

fn configure(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT))
}

fn builder(identity: &Identity) -> Result<Builder<'_>> {
    Ok(Builder::new(SUITE.parse()?)
        .prologue(DOMAIN)?
        .local_private_key(identity.private())?)
}

fn read_handshake(socket: &mut TcpStream, state: &mut HandshakeState) -> Result<()> {
    let mut frame = [0; 128];
    let size = read_frame(socket, &mut frame)?;
    let len = state.read_message(&frame[..size], &mut [0; 128])?;
    ensure!(len == 0, "unexpected Noise handshake payload");
    Ok(())
}

fn read_frame(socket: &mut TcpStream, buffer: &mut [u8]) -> io::Result<usize> {
    let mut header = [0; 2];
    if socket.read(&mut header[..1])? == 0 {
        return Ok(0);
    }
    socket.read_exact(&mut header[1..])?;
    let size = usize::from(u16::from_be_bytes(header));
    if !(TAG..=buffer.len()).contains(&size) {
        return Err(invalid("invalid encrypted record size"));
    }
    socket.read_exact(&mut buffer[..size])?;
    Ok(size)
}

fn write_frame(socket: &mut TcpStream, buffer: &[u8]) -> io::Result<()> {
    socket.write_all(&(buffer.len() as u16).to_be_bytes())?;
    socket.write_all(buffer)
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub struct Reader {
    socket: TcpStream,
    cipher: Arc<Mutex<TransportState>>,
    sealed: Vec<u8>,
    plain: Vec<u8>,
    start: usize,
    end: usize,
}

impl AsFd for Reader {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.start == self.end {
            let size = read_frame(&mut self.socket, &mut self.sealed)?;
            if size == 0 {
                return Ok(0);
            }
            self.end = self
                .cipher
                .lock()
                .unwrap()
                .read_message(&self.sealed[..size], &mut self.plain)
                .map_err(invalid)?;
            if self.end == 0 {
                return Err(invalid("empty encrypted record"));
            }
            self.start = 0;
        }
        let count = buffer.len().min(self.end - self.start);
        buffer[..count].copy_from_slice(&self.plain[self.start..self.start + count]);
        self.start += count;
        Ok(count)
    }
}

pub struct Writer {
    socket: TcpStream,
    cipher: Arc<Mutex<TransportState>>,
    frame: Vec<u8>,
}

impl Write for Writer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let size = buffer.len().min(RECORD);
        if size == 0 {
            return Ok(0);
        }
        let count = self
            .cipher
            .lock()
            .unwrap()
            .write_message(&buffer[..size], &mut self.frame[2..])
            .map_err(invalid)?;
        self.frame[..2].copy_from_slice(&(count as u16).to_be_bytes());
        self.socket.write_all(&self.frame[..2 + count])?;
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
