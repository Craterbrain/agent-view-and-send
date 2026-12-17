//! Only the terminal controls used by AVS Code. The local hook stays private.
use super::Wire;
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    client::conn::http1 as client,
    server::conn::http1 as server,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{convert::Infallible, io, sync::Arc};
use tokio::net::TcpStream;

pub fn hex_id(id: &str, len: usize) -> bool {
    id.len() == len && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn allowed(method: &str, path: &str) -> bool {
    if path == "/api/term" {
        return method == "GET";
    }
    let Some(tail) = path.strip_prefix("/api/term/") else {
        return false;
    };
    if matches!(tail, "new" | "shared") {
        return method == "POST";
    }
    let Some((sid, action)) = tail.split_once('/') else {
        return false;
    };
    hex_id(sid, 12)
        && match method {
            "POST" => matches!(action, "kill" | "close"),
            "GET" => action
                .strip_prefix("image/")
                .is_some_and(|iid| hex_id(iid, 10)),
            _ => false,
        }
}

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
const LIMIT: usize = 64 << 10;

async fn forward(
    req: Request<Incoming>,
    port: u16,
    path: &str,
    token: &str,
) -> Result<Response<Body>, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    let failed = StatusCode::BAD_GATEWAY;
    // Buffer one small command before any side effect. Never retry a POST.
    let method = req.method().clone();
    if !allowed(method.as_str(), path) {
        return Err(bad);
    }
    let data = Limited::new(req.into_body(), LIMIT)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<http_body_util::LengthLimitError>() {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                bad
            }
        })?
        .to_bytes();
    let data = match (method.as_str(), data.is_empty()) {
        ("GET", true) => data,
        ("POST", true) if path.ends_with("/kill") || path.ends_with("/close") => {
            Bytes::from_static(b"{}")
        }
        ("POST", false)
            if matches!(
                serde_json::from_slice::<serde_json::Value>(&data),
                Ok(serde_json::Value::Object(_))
            ) =>
        {
            data
        }
        _ => return Err(bad),
    };
    // Construct a fresh request. Neither incoming headers nor URL parameters
    // control the trusted destination, authorization, or framing.
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", format!("127.0.0.1:{port}"))
        .header("cookie", format!("avs={token}"))
        .header("content-type", "application/json")
        .header("connection", "close")
        .body(Full::new(data))
        .map_err(|_| bad)?;
    let tcp = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| failed)?;
    let (mut sender, conn) = client::handshake(TokioIo::new(tcp))
        .await
        .map_err(|_| failed)?;
    tokio::spawn(async move {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(60), conn).await;
    });
    let upstream = sender.send_request(request).await.map_err(|_| failed)?;
    let mut response = Response::builder().status(upstream.status());
    if let Some(content) = upstream.headers().get("content-type") {
        response = response.header("content-type", content);
    }
    // Stream images with Hyper backpressure, without an image-sized allocation.
    response
        .body(upstream.into_body().boxed_unsync())
        .map_err(|_| failed)
}

pub async fn serve(
    stream: impl Wire,
    port: u16,
    path: String,
    owner: Arc<super::Server>,
) -> io::Result<()> {
    let service = service_fn(move |req| {
        let owner = owner.clone();
        let path = path.clone();
        async move {
            let mut response = forward(req, port, &path, &owner.token)
                .await
                .unwrap_or_else(|status| {
                    let body = Full::new(Bytes::from_static(
                        br#"{"detail":"Terminal request failed"}"#,
                    ))
                    .map_err(|never| match never {})
                    .boxed_unsync();
                    Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(body)
                        .unwrap()
                });
            response
                .headers_mut()
                .insert("cache-control", "no-store".parse().unwrap());
            Ok::<_, Infallible>(response)
        }
    });
    server::Builder::new()
        .keep_alive(false)
        .max_buf_size(65536)
        .serve_connection(TokioIo::new(stream), service)
        .await
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::allowed;
    #[test]
    fn exact_routes_only() {
        for path in [
            "/api/term/012345abcdef/event",
            "/api/term/new/",
            "/api/term/../close",
            "/api/term/012345abcdef/image/012345678g",
            "/api/term/012345abcdef/image/1234567890/more",
        ] {
            assert!(!allowed("GET", path) && !allowed("POST", path));
        }
        assert!(!allowed("GET", "/api/term/new"));
        assert!(!allowed("POST", "/api/term"));
        assert!(allowed("GET", "/api/term/012345abcdef/image/1234567890"));
    }
}
