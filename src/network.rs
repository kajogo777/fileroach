use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use std::{net::SocketAddr, os::unix::net::UnixStream, path::Path, time::Duration};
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

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(2 * FRAME)
        .max_message_size(Some(FRAME))
        .max_frame_size(Some(FRAME))
}

fn token() -> Result<String> {
    let token = std::env::var_os("FILEROACH_PEER_TOKEN")
        .or_else(|| std::env::var_os("BENTO_PEER_TOKEN"))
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

pub fn listen(root: &Path, address: SocketAddr, tls_proxy: bool) -> Result<()> {
    ensure!(
        address.ip().is_loopback() || tls_proxy,
        "a public listener requires an HTTPS reverse proxy"
    );
    let root = root.canonicalize()?;
    let expected = format!("Bearer {}", token()?);
    runtime()?.block_on(async {
        let listener = TcpListener::bind(address).await?;
        eprintln!("fileroach: listening on {}", listener.local_addr()?);
        loop {
            let (stream, _) = listener.accept().await?;
            stream.set_nodelay(true)?;
            match time::timeout(HANDSHAKE_TIMEOUT, accept(stream, &expected)).await {
                Ok(Ok(socket)) => {
                    if let Err(error) = serve_network(socket, root.clone()).await {
                        eprintln!("fileroach: peer disconnected: {error:#}");
                    }
                }
                Ok(Err(error)) => eprintln!("fileroach: rejected network handshake: {error}"),
                Err(_) => eprintln!("fileroach: network handshake timed out"),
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
                    socket.close(None).await?;
                    break;
                }
                socket.send(Message::binary(buffer[..n].to_vec())).await?;
            }
            received = socket.next() => {
                match received.transpose()? {
                    Some(Message::Binary(bytes)) => {
                        output.write_all(&bytes).await?;
                        output.flush().await?;
                    }
                    Some(Message::Close(_)) | None => break,
                    Some(Message::Ping(_)) => socket.flush().await?,
                    Some(Message::Pong(_)) => {}
                    _ => anyhow::bail!("expected binary Fileroach network messages"),
                }
                last_message = time::Instant::now();
            }
            _ = ping.tick() => {
                ensure!(last_message.elapsed() < Duration::from_secs(35), "Fileroach network peer stopped responding");
                socket.send(Message::Ping(Default::default())).await?;
            }
        }
    }
    output.shutdown().await?;
    Ok(())
}
