//! Requests and responses for the daemon: hyper underneath, a few helpers on top.
use futures_util::StreamExt;
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{HeaderMap, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use std::io;
use std::net::IpAddr;
use std::path::Path;

pub type Body = UnsyncBoxBody<Bytes, io::Error>;
pub type Resp = Response<Body>;

pub struct Req {
    pub connection: std::rc::Rc<super::Connection>,
    pub method: Method,
    pub path: String,
    pub raw_query: String,
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub peer: IpAddr,
    pub secure: bool,
    pub inner: Option<Request<Incoming>>,
}

impl Req {
    pub fn new(r: Request<Incoming>, peer: IpAddr, secure: bool, connection: std::rc::Rc<super::Connection>) -> Option<Req> {
        let path = percent_encoding::percent_decode_str(r.uri().path()).decode_utf8().ok()?.into_owned();
        let raw_query = r.uri().query().unwrap_or("").to_string();
        let query = form_urlencoded::parse(raw_query.as_bytes()).into_owned().collect();
        Some(Req { connection, method: r.method().clone(), path, raw_query, query, headers: r.headers().clone(), peer, secure, inner: Some(r) })
    }
    pub fn q(&self, k: &str) -> Option<&str> {
        self.query.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }
    pub fn header(&self, k: &str) -> &str {
        self.headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("")
    }
    pub fn cookie(&self, name: &str) -> String {
        for v in self.headers.get_all("cookie") {
            for part in v.to_str().unwrap_or("").split(';') {
                if let Some((k, v)) = part.trim().split_once('=')
                    && k == name
                {
                    return v.to_string();
                }
            }
        }
        String::new()
    }
    pub fn take(&mut self) -> Request<Incoming> {
        self.inner.take().expect("the request body is taken once")
    }
    pub async fn bytes(&mut self, limit: usize) -> Result<Bytes, Resp> {
        let body = http_body_util::Limited::new(self.take().into_body(), limit);
        body.collect().await.map(|c| c.to_bytes()).map_err(|_| error(413, "Request body too large"))
    }
    /// The body as a JSON object (FastAPI's request.json() plus the object check AVS Code's routes make).
    pub async fn object(&mut self) -> Result<serde_json::Map<String, Value>, Resp> {
        match serde_json::from_slice::<Value>(&self.bytes(32 << 20).await?) {
            Ok(Value::Object(m)) => Ok(m),
            Ok(_) => Err(error(400, "JSON object expected")),
            Err(_) => Err(error(400, "JSON body expected")),
        }
    }
}

pub fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|never| match never {}).boxed_unsync()
}

pub fn respond(status: u16, ctype: Option<&str>, body: impl Into<Bytes>) -> Resp {
    let mut r = Response::new(full(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Some(t) = ctype {
        r.headers_mut().insert("content-type", HeaderValue::from_str(t).unwrap_or(HeaderValue::from_static("text/plain")));
    }
    r
}

pub fn json_status(status: u16, v: &Value) -> Resp {
    respond(status, Some("application/json"), serde_json::to_vec(v).unwrap_or_default())
}

pub fn json(v: Value) -> Resp {
    json_status(200, &v)
}

/// FastAPI's HTTPException: {"detail": ...}.
pub fn error(status: u16, detail: &str) -> Resp {
    let detail = if detail.is_empty() {
        StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("Error").to_string()
    } else {
        detail.to_string()
    };
    json_status(status, &json!({"detail": detail}))
}

pub fn empty(status: u16) -> Resp {
    respond(status, None, Bytes::new())
}

pub fn ok() -> Resp {
    json(json!({"ok": true}))
}

pub fn header(r: &mut Resp, k: &'static str, v: &str) {
    if let Ok(v) = HeaderValue::from_str(v) {
        r.headers_mut().insert(k, v);
    }
}

pub fn mime(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "log" | "md" | "markdown" | "py" | "rs" | "sh" | "toml" | "yaml" | "yml" | "ini" | "conf" | "csv" => "text/plain; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "ico" => "image/vnd.microsoft.icon",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "apk" => "application/vnd.android.package-archive",
        "mp3" => "audio/mpeg",
        "wav" => "audio/x-wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => "application/octet-stream",
    }
}

/// A file from disk, streamed, with single-range requests (audio and video seek with them).
pub async fn file(path: &Path, range: &str, ctype: Option<&str>, attachment: Option<&str>) -> Resp {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Ok(mut f) = tokio::fs::File::open(path).await else { return error(404, "Not Found") };
    let Ok(meta) = f.metadata().await else { return error(404, "Not Found") };
    if !meta.is_file() {
        return error(404, "Not Found");
    }
    let size = meta.len();
    let mut status = 200;
    let (mut start, mut len) = (0u64, size);
    if let Some(spec) = range.strip_prefix("bytes=")
        && !spec.contains(',')
        && let Some((a, b)) = spec.split_once('-')
    {
        let parsed = match (a.trim().parse::<u64>().ok(), b.trim().parse::<u64>().ok()) {
            (Some(a), Some(b)) if a <= b && a < size => Some((a, b.min(size - 1))),
            (Some(a), None) if a < size => Some((a, size - 1)),
            (None, Some(n)) if n > 0 && size > 0 => Some((size.saturating_sub(n), size - 1)),
            _ => None,
        };
        match parsed {
            Some((a, b)) => {
                status = 206;
                start = a;
                len = b - a + 1;
            }
            None => {
                let mut r = empty(416);
                header(&mut r, "content-range", &format!("bytes */{size}"));
                return r;
            }
        }
    }
    if start > 0 && f.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return error(500, "");
    }
    let reader = f.take(len);
    let stream = futures_util::stream::unfold(reader, |mut r| async move {
        let mut buf = vec![0u8; 64 << 10];
        match r.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(Frame::data(Bytes::from(buf))), r))
            }
            Err(e) => Some((Err(e), r)),
        }
    });
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(stream.boxed())));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    header(&mut r, "content-type", ctype.unwrap_or(mime(&name)));
    header(&mut r, "content-length", &len.to_string());
    header(&mut r, "accept-ranges", "bytes");
    if let Ok(m) = meta.modified() {
        header(&mut r, "last-modified", &httpdate(m));
    }
    if status == 206 {
        header(&mut r, "content-range", &format!("bytes {start}-{}/{size}", start + len - 1));
    }
    if let Some(name) = attachment {
        // as Starlette writes it: a plain name quoted, anything else percent-encoded
        const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~').remove(b'/');
        let quoted = percent_encoding::utf8_percent_encode(name, KEEP).to_string();
        let value = if quoted == name { format!("attachment; filename=\"{name}\"") } else { format!("attachment; filename*=utf-8''{quoted}") };
        header(&mut r, "content-disposition", &value);
    }
    r
}

pub fn httpdate(t: std::time::SystemTime) -> String {
    let secs = t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&secs, &mut tm) };
    let days = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        days[tm.tm_wday as usize % 7],
        tm.tm_mday,
        months[tm.tm_mon as usize % 12],
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// A streamed body from a channel (server-sent events, proxied responses).
pub fn channel(status: u16, ctype: &str) -> (tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>, Resp) {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(16);
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item.map(Frame::data), rx)) });
    let mut r = Response::new(BodyExt::boxed_unsync(StreamBody::new(stream.boxed())));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    header(&mut r, "content-type", ctype);
    (tx, r)
}

// ---- WebSockets ------------------------------------------------------------------------------------------------------------

pub type Ws = tokio_tungstenite::WebSocketStream<hyper_util::rt::TokioIo<hyper::upgrade::Upgraded>>;

pub fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(32 << 20))
        .max_frame_size(Some(32 << 20))
}

/// Accept a WebSocket upgrade: the 101 reply now, the socket to `run` once hyper hands the connection over.
pub fn upgrade<F, Fut>(req: &mut Req, run: F) -> Resp
where
    F: FnOnce(Ws) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let key = req.header("sec-websocket-key").to_string();
    if !req.header("upgrade").eq_ignore_ascii_case("websocket") || key.is_empty() {
        return error(400, "WebSocket expected");
    }
    let inner = req.take();
    let connection = req.connection.clone();
    tokio::task::spawn_local(async move {
        let _connection = connection;
        if let Ok(up) = hyper::upgrade::on(inner).await {
            let ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                hyper_util::rt::TokioIo::new(up),
                tokio_tungstenite::tungstenite::protocol::Role::Server,
                Some(ws_config()),
            )
            .await;
            run(ws).await;
        }
    });
    let mut r = empty(101);
    header(&mut r, "upgrade", "websocket");
    header(&mut r, "connection", "Upgrade");
    header(&mut r, "sec-websocket-accept", &tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes()));
    r
}
