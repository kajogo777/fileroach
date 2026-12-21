use crate::identity::{Identity, PublicKey};
#[cfg(any(feature = "service", test))]
use anyhow::Context;
use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};
use snow::{Builder, HandshakeState, TransportState};
use std::{
    io::{self, BufRead, Read, Write},
    net::{Shutdown, TcpStream},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SUITE: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const DOMAIN: &[u8] = b"fileroach-peer-v3";
const RECORD: usize = 32 * 1024;
const TAG: usize = 16;
const MAX_CONTROL: usize = 256 * 1024;
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Debug)]
enum Link {
    Tcp(TcpStream),
    Pipe(UnixStream),
}

pub struct Socket {
    link: Link,
    admission_deadline: Option<Instant>,
}

impl From<TcpStream> for Socket {
    fn from(socket: TcpStream) -> Self {
        Self {
            link: Link::Tcp(socket),
            admission_deadline: None,
        }
    }
}

impl From<UnixStream> for Socket {
    fn from(socket: UnixStream) -> Self {
        Self {
            link: Link::Pipe(socket),
            admission_deadline: None,
        }
    }
}

impl Socket {
    #[cfg(any(feature = "service", test))]
    pub fn with_admission_deadline(mut self, deadline: Instant) -> Self {
        self.admission_deadline = Some(deadline);
        self
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        let link = match &self.link {
            Link::Tcp(socket) => Link::Tcp(socket.try_clone()?),
            Link::Pipe(socket) => Link::Pipe(socket.try_clone()?),
        };
        Ok(Self {
            link,
            admission_deadline: self.admission_deadline,
        })
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match &self.link {
            Link::Tcp(socket) => socket.shutdown(how),
            Link::Pipe(socket) => socket.shutdown(how),
        }
    }

    fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        match &self.link {
            Link::Tcp(socket) => {
                socket.set_read_timeout(Some(timeout))?;
                socket.set_write_timeout(Some(timeout))
            }
            Link::Pipe(socket) => {
                socket.set_read_timeout(Some(timeout))?;
                socket.set_write_timeout(Some(timeout))
            }
        }
    }
}

pub(crate) fn admission_time_left(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "peer admission deadline elapsed"))
}

impl AsFd for Socket {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match &self.link {
            Link::Tcp(socket) => socket.as_fd(),
            Link::Pipe(socket) => socket.as_fd(),
        }
    }
}

impl Read for Socket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let Some(deadline) = self.admission_deadline {
            self.set_timeout(admission_time_left(deadline)?)?;
        }
        match &mut self.link {
            Link::Tcp(socket) => socket.read(buffer),
            Link::Pipe(socket) => socket.read(buffer),
        }
    }
}

impl Write for Socket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if let Some(deadline) = self.admission_deadline {
            self.set_timeout(admission_time_left(deadline)?)?;
        }
        match &mut self.link {
            Link::Tcp(socket) => socket.write(buffer),
            Link::Pipe(socket) => socket.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.link {
            Link::Tcp(socket) => socket.flush(),
            Link::Pipe(socket) => socket.flush(),
        }
    }
}

pub struct Channel {
    setup_keepalives: bool,
    pub reader: Reader,
    pub writer: Writer,
    pub remote: PublicKey,
}

impl Channel {
    pub fn dial(
        socket: impl Into<Socket>,
        identity: &Identity,
        remote: &PublicKey,
    ) -> Result<Self> {
        let mut socket = socket.into();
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

    #[cfg(any(feature = "service", test))]
    pub fn accept(
        socket: impl Into<Socket>,
        identity: &Identity,
        known: impl Fn(&PublicKey) -> bool,
    ) -> Result<Self> {
        let mut socket = socket.into();
        configure(&socket)?;
        let mut state = builder(identity)?.build_responder()?;
        read_handshake(&mut socket, &mut state)?;
        let remote = state
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .context("handshake did not identify the remote peer")?;
        ensure!(known(&remote), "peer key is not approved");
        let mut frame = [0; 128];
        let n = state.write_message(&[], &mut frame)?;
        write_frame(&mut socket, &frame[..n])?;
        let mut channel = Self::open(socket, state, remote)?;
        channel.confirm()?;
        channel.writer.write_all(b"\x01")?;
        channel.writer.flush()?;
        Ok(channel)
    }

    fn open(socket: Socket, state: HandshakeState, remote: PublicKey) -> Result<Self> {
        let cipher = Arc::new(Mutex::new(state.into_transport_mode()?));
        let reader = Reader {
            socket: socket.try_clone()?,
            cipher: Arc::clone(&cipher),
            sealed: vec![0; RECORD + TAG],
            plain: zeroize::Zeroizing::new(vec![0; RECORD]),
            start: 0,
            end: 0,
        };
        let writer = Writer {
            socket,
            cipher,
            frame: vec![0; 2 + RECORD + TAG],
            pending: zeroize::Zeroizing::new(Vec::with_capacity(RECORD)),
        };
        Ok(Self {
            setup_keepalives: false,
            reader,
            writer,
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
        let data = zeroize::Zeroizing::new(serde_json::to_vec(message)?);
        ensure!(data.len() <= MAX_CONTROL, "peer setup message is too large");
        let writer = &mut self.writer;
        writer.write_all(&(data.len() as u32).to_be_bytes())?;
        writer.write_all(&data)?;
        writer.flush()?;
        Ok(())
    }

    pub fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut size = [0; 4];
        let size = loop {
            self.reader.read_exact(&mut size)?;
            let length = u32::from_be_bytes(size) as usize;
            if length != 0 || !self.setup_keepalives {
                break length;
            }
        };
        ensure!(
            (1..=MAX_CONTROL).contains(&size),
            "invalid peer setup message size"
        );
        let mut data = zeroize::Zeroizing::new(vec![0; size]);
        self.reader.read_exact(&mut data)?;
        Ok(serde_json::from_slice(&data)?)
    }

    #[cfg(feature = "service")]
    pub fn begin_root_setup(&mut self) -> io::Result<()> {
        self.setup_keepalives = true;
        self.socket().set_timeout(IO_TIMEOUT)
    }

    // Only after authenticated root admission. A zero-length encrypted setup
    // frame carries no application data. Join the writer before sending the
    // next real frame so the two can never interleave.
    #[cfg(feature = "service")]
    pub fn setup_work<T>(&mut self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        use std::sync::mpsc;
        ensure!(self.setup_keepalives, "root setup not authorized");
        let writer = &mut self.writer;
        std::thread::scope(|scope| {
            let (finished, wait) = mpsc::channel::<()>();
            let heartbeat =
                std::thread::Builder::new().spawn_scoped(scope, move || -> io::Result<()> {
                    while let Err(mpsc::RecvTimeoutError::Timeout) =
                        wait.recv_timeout(IO_TIMEOUT / 3)
                    {
                        writer.write_all(&[0; 4])?;
                        writer.flush()?;
                    }
                    Ok(())
                })?;
            let result = work();
            drop(finished);
            heartbeat
                .join()
                .map_err(|_| anyhow::anyhow!("setup writer stopped"))??;
            result
        })
    }

    pub fn finish_setup(&self) -> io::Result<()> {
        self.socket().set_timeout(IO_TIMEOUT)
    }

    #[cfg(feature = "service")]
    pub fn finish_admission(&mut self) -> io::Result<()> {
        if let Some(deadline) = self.reader.socket.admission_deadline.take() {
            admission_time_left(deadline)?;
        }
        self.writer.socket.admission_deadline = None;
        self.socket().set_timeout(HANDSHAKE_TIMEOUT)
    }

    pub fn socket(&self) -> &Socket {
        &self.reader.socket
    }
}

fn configure(socket: &Socket) -> io::Result<()> {
    // macOS may inherit nonblocking mode from the listening socket.
    if let Link::Tcp(socket) = &socket.link {
        socket.set_nonblocking(false)?;
        socket.set_nodelay(true)?;
    }
    socket.set_timeout(HANDSHAKE_TIMEOUT)
}

fn builder(identity: &Identity) -> Result<Builder<'_>> {
    Ok(Builder::new(SUITE.parse()?)
        .prologue(DOMAIN)?
        .local_private_key(identity.private())?)
}

fn read_handshake(socket: &mut Socket, state: &mut HandshakeState) -> Result<()> {
    let mut frame = [0; 128];
    let size = read_frame(socket, &mut frame)?;
    let len = state.read_message(&frame[..size], &mut [0; 128])?;
    ensure!(len == 0, "unexpected Noise handshake payload");
    Ok(())
}

fn read_frame(socket: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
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

fn write_frame(socket: &mut impl Write, buffer: &[u8]) -> io::Result<()> {
    socket.write_all(&(buffer.len() as u16).to_be_bytes())?;
    socket.write_all(buffer)
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

pub struct Reader {
    socket: Socket,
    cipher: Arc<Mutex<TransportState>>,
    sealed: Vec<u8>,
    plain: zeroize::Zeroizing<Vec<u8>>,
    start: usize,
    end: usize,
}

impl AsFd for Reader {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

impl fileroach_core::PairedReader for Reader {
    fn readable(&self) -> (BorrowedFd<'_>, bool) {
        (self.as_fd(), self.start < self.end)
    }
}

// Keep a single plaintext buffer. A second BufReader would retain copies of
// consumed setup keys and renewal credentials for the lifetime of a session.
impl BufRead for Reader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.start == self.end {
            let size = read_frame(&mut self.socket, &mut self.sealed)?;
            if size == 0 {
                return Ok(&[]);
            }
            let opened = self
                .cipher
                .lock()
                .unwrap()
                .read_message(&self.sealed[..size], &mut self.plain);
            // The transport can use the tag-sized tail of the output as
            // scratch. Clear it too, and clear all output on an error.
            let written = size.min(self.plain.len());
            self.end = match opened {
                Ok(end) => {
                    zeroize::Zeroize::zeroize(&mut self.plain[end..written]);
                    end
                }
                Err(error) => {
                    zeroize::Zeroize::zeroize(&mut self.plain[..]);
                    return Err(invalid(error));
                }
            };
            if self.end == 0 {
                return Err(invalid("empty encrypted record"));
            }
            self.start = 0;
        }
        Ok(&self.plain[self.start..self.end])
    }
    fn consume(&mut self, count: usize) {
        assert!(count <= self.end - self.start);
        zeroize::Zeroize::zeroize(&mut self.plain[self.start..self.start + count]);
        self.start += count;
    }
}
impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let count = self.fill_buf()?.read(buffer)?;
        self.consume(count);
        Ok(count)
    }
}

pub struct Writer {
    socket: Socket,
    cipher: Arc<Mutex<TransportState>>,
    frame: Vec<u8>,
    pending: zeroize::Zeroizing<Vec<u8>>,
}

impl Write for Writer {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.pending.len() == RECORD {
            self.flush()?;
        }
        let n = buffer.len().min(RECORD - self.pending.len());
        self.pending.extend_from_slice(&buffer[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return self.socket.flush();
        }
        let sealed = self
            .cipher
            .lock()
            .unwrap()
            .write_message(&self.pending, &mut self.frame[2..]);
        zeroize::Zeroize::zeroize(&mut self.pending[..]);
        self.pending.clear();
        let count = sealed.map_err(invalid)?;
        self.frame[..2].copy_from_slice(&(count as u16).to_be_bytes());
        self.socket.write_all(&self.frame[..2 + count])?;
        self.socket.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    #[test]
    fn partial_reads_share_one_admission_deadline() -> Result<()> {
        let (reader, mut writer) = UnixStream::pair()?;
        let mut reader = Socket::from(reader)
            .with_admission_deadline(Instant::now() + Duration::from_millis(60));
        writer.write_all(b"ad")?;
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        assert_eq!(&byte, b"a");
        thread::sleep(Duration::from_millis(70));
        assert_eq!(
            reader.read_exact(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        Ok(())
    }

    #[test]
    fn consuming_a_partial_record_clears_only_the_consumed_plaintext() -> Result<()> {
        use fileroach_core::PairedReader;
        let origin = Identity::generate()?;
        let destination = Identity::generate()?;
        let (a, b) = UnixStream::pair()?;
        thread::scope(|scope| -> Result<()> {
            let receiver = scope.spawn(|| -> Result<()> {
                let mut channel = Channel::accept(b, &destination, |key| *key == origin.public())?;
                let reader = &mut channel.reader;
                assert_eq!(reader.fill_buf()?, b"grant followed by another message");
                reader.consume(5);
                assert!(reader.readable().1);
                assert_eq!(&reader.plain[..5], &[0; 5]);
                assert_eq!(reader.fill_buf()?, b" followed by another message");
                reader.consume(reader.end - reader.start);
                assert!(!reader.readable().1);
                assert!(reader.plain.iter().all(|&byte| byte == 0));
                Ok(())
            });
            let mut sender = Channel::dial(a, &origin, &destination.public())?;
            sender.writer.write_all(b"grant")?;
            sender.writer.write_all(b" followed by another message")?;
            sender.writer.flush()?;
            assert!(sender.writer.pending.is_empty());
            receiver.join().expect("receiving peer")
        })
    }

    #[test]
    fn relay_cannot_read_or_modify_application_data() -> Result<()> {
        let origin = Identity::generate()?;
        let destination = Identity::generate()?;
        let server = TcpListener::bind("127.0.0.1:0")?;
        let server_address = server.local_addr()?;
        let relay = TcpListener::bind("127.0.0.1:0")?;
        let relay_address = relay.local_addr()?;
        let marker = "fixture that must be encrypted";
        thread::scope(|scope| -> Result<()> {
            let authentic = scope.spawn(|| -> Result<()> {
                let (socket, _) = server.accept()?;
                let mut channel =
                    Channel::accept(socket, &destination, |key| *key == origin.public())?;
                assert!(channel.receive::<String>().is_err());
                Ok(())
            });
            let wire = scope.spawn(|| -> Result<()> {
                let (client, _) = relay.accept()?;
                let upstream = TcpStream::connect(server_address)?;
                let mut client_read = client.try_clone()?;
                let mut upstream_write = upstream.try_clone()?;
                let forward = thread::spawn(move || -> io::Result<()> {
                    let mut record = vec![0; RECORD + TAG];
                    for index in 0..3 {
                        let count = read_frame(&mut client_read, &mut record)?;
                        assert!(count > TAG);
                        let frame = &mut record[..count];
                        assert!(
                            !frame
                                .windows(marker.len())
                                .any(|part| part == marker.as_bytes())
                        );
                        if index == 2 {
                            frame[count - 1] ^= 1;
                        }
                        write_frame(&mut upstream_write, frame)?;
                    }
                    Ok(())
                });
                io::copy(&mut &upstream, &mut &client)?;
                forward.join().expect("relay worker")?;
                Ok(())
            });
            let mut channel = Channel::dial(
                TcpStream::connect(relay_address)?,
                &origin,
                &destination.public(),
            )?;
            channel.send(&marker)?;
            authentic.join().expect("receiving peer")?;
            wire.join().expect("relay")?;
            Ok(())
        })
    }
}
