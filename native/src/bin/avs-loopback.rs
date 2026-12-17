//! Isolated AVS listener. No LAN binding, shell or live configuration.
#[path = "loopback/terminal.rs"]
mod terminal;
#[path = "loopback/transport.rs"]
mod transport;
#[path = "loopback/upload.rs"]
mod upload;

trait Wire: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> Wire for T {}
use avs_chat::access::{Decision, ReplayGuard, Request, authorize};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::json;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, BufRead};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[derive(Deserialize)]
struct Config {
    token: String,
    root: PathBuf,
    tls_dir: Option<PathBuf>,
    chat_port: Option<u16>,
    terminal_port: Option<u16>,
    max_upload_mb: Option<u64>,
}
struct Server {
    token: String,
    inbox: File,
    root: PathBuf,
    code_inbox: File,
    limit: u64,
    secure: bool,
    chat_port: Option<u16>,
    terminal_port: Option<u16>,
    outbox: File,
    seen: Mutex<ReplayGuard>,
}

fn parse(bytes: &[u8]) -> Option<(Request, Option<PathBuf>)> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(bytes).ok()?.is_complete().then_some(())?;
    let target = req.path?;
    if !target.starts_with('/') || target.contains('#') || req.version != Some(1) {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut r = Request {
        path: percent_decode_str(path).decode_utf8().ok()?.into_owned(),
        method: req.method?.to_owned(),
        upgrade: false,
        host: String::new(),
        cookie: String::new(),
        hook: String::new(),
        ping: String::new(),
        query_token: String::new(),
    };
    let mut token = None;
    let mut code_path = None;
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        if k == "path" && r.path == "/api/cc/file" {
            if code_path.replace(PathBuf::from(v.as_ref())).is_some() {
                return None;
            }
        } else if k == "t" && token.replace(v.into_owned()).is_some() {
            return None;
        }
    }
    r.query_token = token.unwrap_or_default();
    let mut cookie = None;
    let mut single = std::collections::HashSet::new();
    for h in req.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        let value = std::str::from_utf8(h.value).ok()?;
        if matches!(
            name.as_str(),
            "host"
                | "x-avs-token"
                | "x-avs-ping"
                | "content-length"
                | "content-type"
                | "transfer-encoding"
                | "upgrade"
                | "connection"
        ) && !single.insert(name.clone())
        {
            return None;
        }
        match name.as_str() {
            "host" => r.host = value.to_string(),
            "cookie" => {
                for part in value.split(';') {
                    if let Some(("avs", v)) = part.trim().split_once('=')
                        && cookie.replace(v).is_some()
                    {
                        return None;
                    }
                }
            }
            "x-avs-token" => r.hook = value.to_owned(),
            "x-avs-ping" => r.ping = value.to_owned(),
            "upgrade" => r.upgrade = true,
            "connection"
                if value
                    .split(',')
                    .any(|s| s.trim().eq_ignore_ascii_case("upgrade")) =>
            {
                r.upgrade = true
            }
            "transfer-encoding" if !value.eq_ignore_ascii_case("chunked") => return None,
            "content-length" if value.parse::<u64>().is_err() => return None,
            "expect" if !value.eq_ignore_ascii_case("100-continue") => return None,
            _ => {}
        }
    }
    if single.contains("content-length") && single.contains("transfer-encoding") {
        return None;
    }
    r.cookie = cookie.unwrap_or_default().to_owned();
    if r.host.is_empty() || !r.host.is_ascii() {
        return None;
    }
    Some((r, code_path))
}

async fn headers(stream: &mut impl Wire) -> Option<((Request, Option<PathBuf>), Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0; 1024];
    while buf.len() < 16384 {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        let start = buf.len().saturating_sub(3);
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf[start..].windows(4).position(|s| s == b"\r\n\r\n") {
            if start + end + 4 > 16384 {
                return None;
            }
            return Some((parse(&buf)?, buf));
        }
    }
    None
}

async fn respond(s: &mut impl Wire, status: &str, extra: &str, body: &[u8]) -> io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\n{extra}\r\n",
        body.len()
    );
    s.write_all(header.as_bytes()).await?;
    s.write_all(body).await
}

// The directory handle pins the box. A download can only open a direct
// regular file, with no symlink traversal or stat/open race.
fn entry(dir: &File, name: &str) -> Option<(File, std::fs::Metadata)> {
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\']) {
        return None;
    }
    let name = CString::new(name).ok()?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let meta = file.metadata().ok()?;
    meta.is_file().then_some((file, meta))
}

fn listing(dir: &File) -> io::Result<Vec<serde_json::Value>> {
    let mut rows = Vec::new();
    for item in std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))? {
        let Ok(name) = item?.file_name().into_string() else {
            continue;
        };
        let Some((_, meta)) = entry(dir, &name) else {
            continue;
        };
        let modified = meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9;
        let created = meta.ctime() as f64 + meta.ctime_nsec() as f64 / 1e9;
        rows.push((
            modified,
            json!({"name":name,"size":meta.len(),"time":modified,"created":created}),
        ));
    }
    rows.sort_by(|a, b| b.0.total_cmp(&a.0));
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

async fn handle(mut stream: impl Wire, server: Arc<Server>) -> io::Result<()> {
    let Ok(Some(((r, code_path), prefix))) =
        timeout(Duration::from_secs(3), headers(&mut stream)).await
    else {
        return Ok(());
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let mut extra = String::new();
    match authorize(&server.token, &r, now) {
        Decision::Deny(_) => return Ok(()),
        Decision::Pair => {
            let secure = if server.secure { "; Secure" } else { "" };
            let cookie = format!(
                "Location: /\r\nSet-Cookie: avs={}; Path=/; HttpOnly; SameSite=lax; Max-Age=31536000{secure}\r\n",
                server.token
            );
            return respond(&mut stream, "303 See Other", &cookie, b"").await;
        }
        Decision::Discovery(pong) => {
            if !server.seen.lock().unwrap().fresh(&pong, Instant::now()) {
                return Ok(());
            }
            extra = format!("X-AVS-Pong: {pong}\r\n");
        }
        Decision::Allow => {}
    }
    if !r.upgrade
        && r.method == "GET"
        && r.path == "/api/cc/events"
        && let Some(port) = server.chat_port
    {
        return transport::sse(stream, port, &server.token).await;
    }
    // Reuse the authenticated bytes including any body read alongside the headers.
    let replay = |stream| {
        let (read, write) = tokio::io::split(stream);
        tokio::io::join(std::io::Cursor::new(prefix).chain(read), write)
    };
    if r.upgrade
        && r.method == "GET"
        && let Some(port) = (match r.path.as_str() {
            "/cc-ws" | "/codex-ws" => server.chat_port,
            path if server.secure && transport::terminal_path(path) => server.terminal_port,
            _ => None,
        })
    {
        return transport::relay(replay(stream), port, &r.path, &server.token).await;
    }
    if !r.upgrade
        && server.secure
        && terminal::allowed(&r.method, &r.path)
        && let Some(port) = server.terminal_port
    {
        return timeout(
            Duration::from_secs(60),
            terminal::serve(replay(stream), port, r.path, server),
        )
        .await?;
    }
    if !r.upgrade
        && r.method == "POST"
        && matches!(r.path.as_str(), "/api/upload" | "/api/cc/upload")
    {
        return timeout(
            Duration::from_secs(120),
            upload::receive(replay(stream), server, r.path == "/api/cc/upload"),
        )
        .await?;
    }
    timeout(
        Duration::from_secs(60),
        finish(stream, server, r, extra, code_path),
    )
    .await?
}

async fn finish(
    mut stream: impl Wire,
    server: Arc<Server>,
    r: Request,
    mut extra: String,
    code_path: Option<PathBuf>,
) -> io::Result<()> {
    if r.upgrade || r.method != "GET" {
        return respond(&mut stream, "501 Not Implemented", "", b"").await;
    }
    if r.path == "/api/ping" {
        extra.push_str("Content-Type: application/json\r\n");
        return respond(&mut stream, "200 OK", &extra, br#"{"avs":1}"#).await;
    }
    if r.path == "/api/state" {
        let body = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let state = json!({"view":{"kind":"none","rev":0},"inbox":listing(&server.inbox)?,
                "outbox":listing(&server.outbox)?,"opencode_url":"","opencode_directory":"",
                "codex":false,"codex_directory":"","claude":[]});
            Ok(serde_json::to_vec(&state)?)
        })
        .await??;
        return respond(
            &mut stream,
            "200 OK",
            "Content-Type: application/json\r\n",
            &body,
        )
        .await;
    }
    let file = if let Some(path) = code_path {
        path.strip_prefix(server.root.join("code-inbox"))
            .ok()
            .and_then(|name| name.to_str())
            .and_then(|name| entry(&server.code_inbox, name))
    } else {
        r.path
            .strip_prefix("/api/files/")
            .and_then(|tail| tail.split_once('/'))
            .and_then(|(box_name, name)| match box_name {
                "inbox" => entry(&server.inbox, name),
                "outbox" => entry(&server.outbox, name),
                _ => None,
            })
    };
    if let Some((file, meta)) = file {
        let header = format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment\r\nContent-Length: {}\r\n\r\n",
            meta.len()
        );
        stream.write_all(header.as_bytes()).await?;
        let mut reader = tokio::fs::File::from_std(file).take(meta.len());
        tokio::io::copy(&mut reader, &mut stream).await?;
        return Ok(());
    }
    respond(&mut stream, "404 Not Found", "", b"").await
}

async fn serve(server: Arc<Server>, tls: Option<tokio_rustls::TlsAcceptor>) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    println!("{}", listener.local_addr()?.port());
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let (stream, _) = listener.accept().await?;
        stream.set_nodelay(true)?;
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let server = server.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let stream: Box<dyn Wire> = match tls {
                Some(acceptor) => {
                    match timeout(Duration::from_secs(5), acceptor.accept(stream)).await {
                        Ok(Ok(s)) => Box::new(s),
                        _ => return,
                    }
                }
                None => Box::new(stream),
            };
            let _ = handle(stream, server).await;
        });
    }
}

fn main() -> io::Result<()> {
    let line = io::stdin()
        .lock()
        .lines()
        .next()
        .ok_or(io::ErrorKind::InvalidInput)??;
    let cfg: Config = serde_json::from_str(&line).map_err(|_| io::ErrorKind::InvalidInput)?;
    if cfg.token.len() < 32
        || !cfg
            .token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let tls = cfg.tls_dir.as_deref().map(transport::tls).transpose()?;
    std::fs::create_dir_all(cfg.root.join("code-inbox"))?;
    let open = |name: &str| {
        File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(cfg.root.join(name))
    };
    let server = Server {
        token: cfg.token,
        inbox: open("inbox")?,
        code_inbox: open("code-inbox")?,
        root: cfg.root.canonicalize()?,
        limit: cfg
            .max_upload_mb
            .unwrap_or(2048)
            .checked_mul(1 << 20)
            .ok_or(io::ErrorKind::InvalidInput)?,
        chat_port: cfg.chat_port,
        terminal_port: cfg.terminal_port,
        secure: tls.is_some(),
        outbox: open("outbox")?,
        seen: Mutex::default(),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(2)
        .build()?
        .block_on(serve(Arc::new(server), tls))
}
