//! A small HTTP/1.1 client for AVS's own calls: alerts (ntfy, UnifiedPush), the local daemon, plan usage.
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use std::io;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, pki_types::ServerName};

pub struct Response {
    pub status: u16,
    pub headers: hyper::HeaderMap,
    pub body: Bytes,
}

impl Response {
    pub fn json(&self) -> Option<serde_json::Value> {
        serde_json::from_slice(&self.body).ok()
    }
}

pub fn tls_client() -> TlsConnector {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
        Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("default TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    });
    TlsConnector::from(config.clone())
}

pub trait Io: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> Io for T {}

/// A connection to an http(s) address: (stream, host header, path and query).
pub async fn connect(url: &str) -> io::Result<(Box<dyn Io>, String, String)> {
    let u = crate::store::split_url(url).ok_or_else(|| io::Error::other("not a web address"))?;
    let https = match u.scheme {
        "http" => false,
        "https" => true,
        _ => return Err(io::Error::other("not a web address")),
    };
    let port = u.port.unwrap_or(if https { 443 } else { 80 });
    let tcp = TcpStream::connect((u.host.as_str(), port)).await?;
    tcp.set_nodelay(true)?;
    let mut target = if u.path.is_empty() { "/".to_string() } else { u.path.to_string() };
    if !u.query.is_empty() {
        target = format!("{target}?{}", u.query);
    }
    let host = u.authority.rsplit('@').next().unwrap_or("").to_string();
    if https {
        let name = ServerName::try_from(u.host.clone()).map_err(io::Error::other)?;
        let tls = tls_client().connect(name, tcp).await?;
        Ok((Box::new(tls), host, target))
    } else {
        Ok((Box::new(tcp), host, target))
    }
}

pub async fn fetch(method: &str, url: &str, headers: &[(&str, &str)], body: Vec<u8>, limit: Duration) -> io::Result<Response> {
    tokio::time::timeout(limit, async {
        let (stream, host, target) = connect(url).await?;
        let (mut send, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(io::Error::other)?;
        tokio::spawn(conn);
        let mut req = hyper::Request::builder().method(method).uri(target).header("host", host);
        for (k, v) in headers {
            req = req.header(*k, hyper::header::HeaderValue::from_bytes(v.as_bytes()).map_err(io::Error::other)?);
        }
        let req = req.body(Full::new(Bytes::from(body))).map_err(io::Error::other)?;
        let resp = send.send_request(req).await.map_err(io::Error::other)?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let body = resp.into_body().collect().await.map_err(io::Error::other)?.to_bytes();
        Ok(Response { status, headers, body })
    })
    .await
    .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
}

/// Run a future to completion from synchronous code (the command line).
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(f)
}
