//! Terminate phone TLS locally. Forward authenticated chat and terminal
//! protocols to a configured loopback backend, which owns the sessions.
use super::Wire;
use futures_util::{SinkExt, StreamExt};
use std::{
    fs::File,
    io::{self, BufReader},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig};
use tokio_tungstenite::{
    accept_async_with_config, client_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

pub fn tls(dir: &Path) -> io::Result<TlsAcceptor> {
    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(dir.join("cert.pem"))?))
        .collect::<io::Result<Vec<_>>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(dir.join("key.pem"))?))?
        .ok_or(io::ErrorKind::InvalidData)?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_no_client_auth()
    .with_single_cert(certs, key)
    .map_err(io::Error::other)?;
    // Keep no per-client session cache or post-handshake tickets in the isolated host.
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(tokio_rustls::rustls::server::NoServerSessionStorage {});
    Ok(TlsAcceptor::from(Arc::new(config)))
}

fn limits() -> WebSocketConfig {
    WebSocketConfig::default()
        .read_buffer_size(8192)
        .write_buffer_size(0)
        .max_message_size(Some(32 << 20))
        .max_frame_size(Some(32 << 20))
}

async fn backend(
    port: u16,
    path: &str,
    token: &str,
) -> io::Result<tokio_tungstenite::WebSocketStream<TcpStream>> {
    let config = limits();
    let mut request = format!("ws://127.0.0.1:{port}{path}")
        .into_client_request()
        .map_err(io::Error::other)?;
    request.headers_mut().insert(
        "cookie",
        format!("avs={token}").parse().map_err(io::Error::other)?,
    );
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    tcp.set_nodelay(true)?;
    let (provider, _) = client_async_with_config(request, tcp, Some(config))
        .await
        .map_err(io::Error::other)?;
    Ok(provider)
}

pub async fn sse(mut stream: impl Wire, port: u16, token: &str) -> io::Result<()> {
    let mut provider = timeout(Duration::from_secs(8), backend(port, "/cc-ws", token)).await??;
    stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Accel-Buffering: no\r\n\r\n").await?;
    let mut byte = [0; 1];
    loop {
        let next = tokio::select! {
            _=stream.read(&mut byte)=>break,
            m=provider.next()=>m,
        };
        match next {
            Some(Ok(Message::Text(text))) if !text.contains(['\r', '\n']) => {
                timeout(Duration::from_secs(30), async {
                    stream.write_all(b"data: ").await?;
                    stream.write_all(text.as_bytes()).await?;
                    stream.write_all(b"\n\n").await?;
                    stream.flush().await
                })
                .await??;
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
            _ => break,
        }
    }
    Ok(())
}

// Host.create generates six random bytes as lowercase hex. Never interpolate
// arbitrary request paths into a backend URL.
pub fn terminal_path(path: &str) -> bool {
    path.strip_prefix("/term-ws/")
        .is_some_and(|sid| super::terminal::hex_id(sid, 12))
}

pub async fn relay(stream: impl Wire, port: u16, path: &str, token: &str) -> io::Result<()> {
    let (mut client, mut provider) = timeout(Duration::from_secs(8), async {
        let client = accept_async_with_config(stream, Some(limits()))
            .await
            .map_err(io::Error::other)?;
        let provider = backend(port, path, token).await?;
        Ok::<_, io::Error>((client, provider))
    })
    .await??;
    // No second event backlog. Forward a single message at a time with a
    // send deadline. Ping/pong are handled independently on each connection.
    loop {
        let (from_client, next) = tokio::select! {
            m=client.next()=>(true,m),
            m=provider.next()=>(false,m),
        };
        let Some(Ok(msg)) = next else { break };
        if matches!(msg, Message::Ping(_) | Message::Pong(_)) {
            continue;
        }
        let closing = msg.is_close();
        let result = timeout(Duration::from_secs(30), async {
            if from_client {
                provider.send(msg).await
            } else {
                client.send(msg).await
            }
        })
        .await;
        if closing {
            // Tungstenite queues the close acknowledgement when reading.
            let _ = timeout(Duration::from_secs(2), async {
                if from_client {
                    client.flush().await
                } else {
                    provider.flush().await
                }
            })
            .await;
            break;
        }
        if !matches!(result, Ok(Ok(()))) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_generated_session_ids() {
        assert!(super::terminal_path("/term-ws/012345abcdef"));
        for sid in [
            "",
            "abc",
            "012345abcdef/",
            "../codex-ws",
            "012345abcde?",
            "012345abcdeF",
            "012345abcde%",
        ] {
            assert!(!super::terminal_path(&format!("/term-ws/{sid}")));
        }
    }
}
