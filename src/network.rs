use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt, stream::FuturesUnordered};
use std::{net::SocketAddr, os::unix::net::UnixStream, path::Path, thread, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{self, MissedTickBehavior},
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async_with_config, connect_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        handshake::server::{Request, Response},
        protocol::WebSocketConfig,
    },
};

const FRAME: usize = 64 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(35);
const MAX_HANDSHAKES: usize = 16;
const MAX_SESSIONS: usize = 8;

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(2 * FRAME)
        .max_message_size(Some(FRAME))
        .max_frame_size(Some(FRAME))
}

fn token() -> Result<String> {
    let token = std::env::var_os("FILEROACH_PEER_TOKEN")
        .context("set FILEROACH_PEER_TOKEN for the network peer")?
        .into_string()
        .map_err(|_| anyhow::anyhow!("FILEROACH_PEER_TOKEN must contain hexadecimal text"))?;
    ensure!(
        token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "FILEROACH_PEER_TOKEN must contain 32 random bytes encoded as hexadecimal"
    );
    Ok(token)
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

pub(crate) fn validate_peer_websocket(url: &str) -> Result<()> {
    peer_websocket_request(url).map(|_| ())
}

pub(crate) fn peer_websocket_accept(
    socket: std::net::TcpStream,
) -> Result<(UnixStream, PeerWebSocket)> {
    socket.set_nonblocking(true)?;
    let runtime = runtime()?;
    let socket = runtime.block_on(async {
        let stream = TcpStream::from_std(socket)?;
        time::timeout(
            HANDSHAKE_TIMEOUT,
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
    let cancel = channel.try_clone()?;
    relay.set_nonblocking(true)?;
    let worker = thread::spawn(move || {
        runtime.block_on(async {
            if let Ok(socket_io) = tokio::net::UnixStream::from_std(relay) {
                let (read, write) = tokio::io::split(socket_io);
                let _ = bridge(socket, read, write).await;
            }
        });
    });
    Ok((
        channel,
        PeerWebSocket {
            cancel,
            worker: Some(worker),
        },
    ))
}

pub(crate) struct PeerWebSocket {
    cancel: UnixStream,
    worker: Option<thread::JoinHandle<()>>,
}

impl Drop for PeerWebSocket {
    fn drop(&mut self) {
        let _ = self.cancel.shutdown(std::net::Shutdown::Both);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn dial(url: &str) -> Result<()> {
    runtime()?.block_on(async {
        let url = url.replace("https://", "wss://");
        let mut request = url
            .into_client_request()
            .context("invalid Fileroach network endpoint")?;
        let uri = request.uri();
        let local = uri.scheme_str() == Some("ws")
            && matches!(uri.host(), Some("localhost" | "127.0.0.1" | "[::1]"));
        ensure!(
            uri.scheme_str() == Some("wss") || local,
            "Fileroach network peers require TLS"
        );
        ensure!(
            !uri.authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
                && uri.query().is_none(),
            "put network credentials in FILEROACH_PEER_TOKEN"
        );
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {}", token()?).parse()?);
        let (socket, _) = time::timeout(
            HANDSHAKE_TIMEOUT,
            connect_async_with_config(request, Some(limits()), true),
        )
        .await
        .context("network handshake timed out")??;
        bridge(socket, tokio::io::stdin(), tokio::io::stdout()).await
    })
}

pub fn listen(root: &Path, address: SocketAddr, tls_proxy: bool, json: bool) -> Result<()> {
    ensure!(
        address.ip().is_loopback() || tls_proxy,
        "a public listener requires an HTTPS reverse proxy"
    );
    let root = root.canonicalize()?;
    let expected = format!("Bearer {}", token()?);
    runtime()?.block_on(async {
        let listener = TcpListener::bind(address).await?;
        let address = listener.local_addr()?;
        if json {
            println!("{}", serde_json::json!({"type": "listening", "address": address}));
        } else {
            eprintln!("fileroach: listening on {address}");
        }
        let mut handshakes = FuturesUnordered::new();
        let mut sessions = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if handshakes.len() < MAX_HANDSHAKES => {
                    let (stream, _) = accepted?;
                    match stream.set_nodelay(true) {
                        Ok(()) => handshakes.push(time::timeout(HANDSHAKE_TIMEOUT, accept(stream, &expected))),
                        Err(error) => eprintln!("fileroach: configure network peer: {error}"),
                    }
                }
                Some(handshake) = handshakes.next(), if !handshakes.is_empty() => {
                    match handshake {
                        Ok(Ok(socket)) if sessions.len() < MAX_SESSIONS => {
                            sessions.push(serve_network(socket, root.clone()));
                        }
                        Ok(Ok(_)) => eprintln!("fileroach: network session limit reached"),
                        Ok(Err(error)) => eprintln!("fileroach: rejected network handshake: {error}"),
                        Err(_) => eprintln!("fileroach: network handshake timed out"),
                    }
                }
                Some(result) = sessions.next(), if !sessions.is_empty() => {
                    if let Err(error) = result {
                        eprintln!("fileroach: peer disconnected: {error:#}");
                    }
                }
            }
        }
    })
}

async fn accept(stream: TcpStream, expected: &str) -> Result<WebSocketStream<TcpStream>> {
    let socket = accept_hdr_async_with_config(
        stream,
        |request: &Request, response: Response| {
            let actual = request
                .headers()
                .get("authorization")
                .map(|value| value.as_bytes())
                .unwrap_or_default();
            if actual.ct_eq(expected.as_bytes()).into() {
                Ok(response)
            } else {
                Err(Response::builder()
                    .status(401)
                    .body(Some("Unauthorized".to_owned()))
                    .expect("valid response"))
            }
        },
        Some(limits()),
    )
    .await?;
    Ok(socket)
}

async fn serve_network(socket: WebSocketStream<TcpStream>, root: std::path::PathBuf) -> Result<()> {
    let (engine, transport) = UnixStream::pair()?;
    transport.set_nonblocking(true)?;
    let (read, write) = tokio::io::split(tokio::net::UnixStream::from_std(transport)?);
    let task = tokio::task::spawn_blocking(move || {
        let writer = std::io::BufWriter::new(engine.try_clone()?);
        fileroach::serve_stdio(&root, engine, writer)
    });
    let result = bridge(socket, read, write).await;
    task.await??;
    result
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
