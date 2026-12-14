use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
#[cfg(any(feature = "service", test))]
use std::time::Instant;
use std::{os::unix::net::UnixStream, thread, time::Duration};
#[cfg(any(feature = "service", test))]
use tokio::net::TcpStream;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::oneshot,
    time::{self, MissedTickBehavior},
};
use tokio_tungstenite::{
    WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

const FRAME: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(35);

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(2 * FRAME)
        .max_message_size(Some(FRAME))
        .max_frame_size(Some(FRAME))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// A WebSocket is only a carrier here. The native peer authenticates and
/// encrypts the byte stream independently of the TLS proxy.
pub(crate) fn peer_websocket_dial(url: &str) -> Result<(UnixStream, PeerWebSocket)> {
    let request = peer_websocket_request(url)?;
    let runtime = runtime()?;
    let socket = runtime.block_on(async {
        time::timeout(
            HANDSHAKE_TIMEOUT,
            connect_async_with_config(request, Some(limits()), true),
        )
        .await
        .context("HTTPS peer connection timed out")?
        .map(|(socket, _)| socket)
        .context("open HTTPS peer connection")
    })?;
    peer_websocket_bridge(runtime, socket)
}

fn peer_websocket_request(
    url: &str,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let host = url
        .strip_prefix("https://")
        .context("the peer endpoint must use HTTPS")?;
    let request = format!("wss://{host}").into_client_request()?;
    ensure!(
        request.uri().query().is_none()
            && !request
                .uri()
                .authority()
                .is_some_and(|value| value.as_str().contains('@')),
        "the HTTPS peer endpoint must be free of credentials and query parameters"
    );
    Ok(request)
}

pub fn validate_peer_websocket(url: &str) -> Result<()> {
    peer_websocket_request(url).map(|_| ())
}

#[cfg(any(feature = "service", test))]
pub(crate) fn peer_websocket_accept(
    socket: std::net::TcpStream,
    deadline: Instant,
) -> Result<(UnixStream, PeerWebSocket)> {
    socket.set_nonblocking(true)?;
    let runtime = runtime()?;
    let socket = runtime.block_on(async {
        let stream = TcpStream::from_std(socket)?;
        time::timeout_at(
            time::Instant::from_std(deadline),
            tokio_tungstenite::accept_async_with_config(stream, Some(limits())),
        )
        .await
        .context("peer WebSocket upgrade timed out")?
        .context("accept peer WebSocket upgrade")
    })?;
    peer_websocket_bridge(runtime, socket)
}

fn peer_websocket_bridge<S>(
    runtime: tokio::runtime::Runtime,
    socket: WebSocketStream<S>,
) -> Result<(UnixStream, PeerWebSocket)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (channel, relay) = UnixStream::pair()?;
    let (cancel, cancelled) = oneshot::channel();
    relay.set_nonblocking(true)?;
    let worker = thread::spawn(move || {
        runtime.block_on(async {
            if let Ok(socket_io) = tokio::net::UnixStream::from_std(relay) {
                let (read, write) = tokio::io::split(socket_io);
                tokio::select! {
                    _ = cancelled => {}
                    _ = bridge(socket, read, write) => {}
                }
            }
        });
    });
    Ok((
        channel,
        PeerWebSocket {
            cancel: Some(cancel),
            worker: Some(worker),
        },
    ))
}

pub(crate) struct PeerWebSocket {
    cancel: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for PeerWebSocket {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

async fn bridge(
    mut socket: WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    mut input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<()> {
    let mut buffer = vec![0; FRAME];
    let mut ping = time::interval(Duration::from_secs(10));
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping.tick().await;
    let mut last_message = time::Instant::now();
    loop {
        tokio::select! {
            read = input.read(&mut buffer) => {
                let n = read?;
                if n == 0 {
                    time::timeout(IO_TIMEOUT, socket.close(None)).await.context("close network peer")??;
                    break;
                }
                time::timeout(IO_TIMEOUT, socket.send(Message::binary(buffer[..n].to_vec())))
                    .await.context("network peer write timed out")??;
            }
            received = socket.next() => {
                match received.transpose()? {
                    Some(Message::Binary(bytes)) => {
                        time::timeout(IO_TIMEOUT, async {
                            output.write_all(&bytes).await?;
                            output.flush().await
                        }).await.context("local protocol output stalled")??;
                    }
                    Some(Message::Close(_)) | None => break,
                    Some(Message::Ping(_)) => {
                        time::timeout(IO_TIMEOUT, socket.flush()).await.context("network peer write timed out")??;
                    }
                    Some(Message::Pong(_)) => {}
                    _ => anyhow::bail!("expected binary Fileroach network messages"),
                }
                last_message = time::Instant::now();
            }
            _ = ping.tick() => {
                ensure!(last_message.elapsed() < IO_TIMEOUT, "Fileroach network peer stopped responding");
                time::timeout(IO_TIMEOUT, socket.send(Message::Ping(Default::default())))
                    .await.context("network peer write timed out")??;
            }
        }
    }
    output.shutdown().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[test]
    fn peer_websocket_carries_bytes_in_both_directions() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let timeout = Some(Duration::from_secs(5));
        let server = thread::spawn(move || -> Result<()> {
            let (socket, _) = listener.accept()?;
            let (mut channel, _carrier) =
                peer_websocket_accept(socket, Instant::now() + HANDSHAKE_TIMEOUT)?;
            channel.set_read_timeout(timeout)?;
            let mut request = [0; 4];
            channel.read_exact(&mut request)?;
            assert_eq!(&request, b"ping");
            channel.write_all(b"pong")?;
            let mut ack = [0; 1];
            channel.read_exact(&mut ack)?;
            assert_eq!(ack, [1]);
            Ok(())
        });

        // Exercise the carrier on loopback. Configured peer endpoints require HTTPS.
        let runtime = runtime()?;
        let (socket, _) = runtime.block_on(async {
            time::timeout(
                HANDSHAKE_TIMEOUT,
                tokio_tungstenite::connect_async(format!("ws://{address}")),
            )
            .await
        })??;
        let (mut channel, _carrier) = peer_websocket_bridge(runtime, socket)?;
        channel.set_read_timeout(timeout)?;
        channel.write_all(b"ping")?;
        let mut reply = [0; 4];
        channel.read_exact(&mut reply)?;
        assert_eq!(&reply, b"pong");
        channel.write_all(&[1])?;
        server
            .join()
            .map_err(|_| anyhow::anyhow!("WebSocket test peer panicked"))??;
        Ok(())
    }
}
