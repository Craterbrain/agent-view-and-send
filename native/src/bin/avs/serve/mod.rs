//! `avs serve`: the AVS daemon. Both listeners (loopback HTTP and LAN TLS) require pairing,
//! including traffic forwarded from the tunnel.
//!
//!   /                 the app (View, Files)                    needs the access link once (sets a cookie)
//!   /api/state        what is on screen + both file lists
//!   /api/files/...    download, upload, delete
//!   /v/<token>/...    the pages the agent shows. The token is in the path because the page is sandboxed in an iframe
//!                     (no cookies, no way to call the API) and its own relative links must keep working.
//!   /api/cc, /api/codex, /api/term, /cc-ws, /codex-ws, /term-ws   AVS Code (cc.rs, codex.rs, term.rs)
pub mod control;
pub mod devices;
pub mod cc;
pub mod child;
pub mod codex;
pub mod files;
pub mod http;
pub mod procs;
pub mod prompts;
pub mod proxy;
pub mod relay;
pub mod sudo;
pub mod term;

use avs_chat::access::{self, Decision, ReplayGuard};
use avs_chat::store::{self, Config};
use http::{Req, Resp, error};
use hyper::Method;
use std::cell::RefCell;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

pub struct Connection {
    socket: std::net::TcpStream,
    peer: IpAddr,
    identity: RefCell<String>,
    expires: std::cell::Cell<u64>,
}

pub struct App {
    pub cfg: RefCell<Config>,
    devices: RefCell<devices::Devices>,
    connections: RefCell<Vec<std::rc::Weak<Connection>>>,
    pub root: PathBuf,
    pub token: String,
    replay: RefCell<ReplayGuard>,
    pub prompts: prompts::Prompts,
    pub codex: Rc<codex::Codex>,
    pub cc: cc::Hub,
    pub terms: term::Host,
}

pub type Shared = Rc<App>;

impl App {
    fn disconnect(&self, matches: impl Fn(&str, IpAddr) -> bool) {
        self.connections.borrow_mut().retain(|weak| {
            let Some(c) = weak.upgrade() else {return false};
            if c.expires.get() <= store::now() as u64 || matches(&c.identity.borrow(), c.peer) {
                let _ = c.socket.shutdown(std::net::Shutdown::Both);
            }
            true
        });
    }

    /// The config as it is on disk now (the phone's push address can change while AVS runs).
    pub fn fresh_cfg(&self) -> Config {
        let mut cfg = store::load_config(false);
        cfg.0.insert("root".into(), self.cfg.borrow().0["root"].clone());
        cfg
    }

    /// Tell the phone something, never on the request's path.
    pub fn notify(&self, title: &str, text: &str) {
        let cfg = self.fresh_cfg();
        let (title, text) = (title.to_string(), text.to_string());
        tokio::task::spawn_local(async move {
            store::notify(&cfg, &title, &text).await;
        });
    }

    pub fn keep_days(&self) -> (f64, f64) {
        (self.cfg.borrow().f64("chat_keep_days", 7.), self.cfg.borrow().f64("chat_keep_hours", 20.))
    }
}

/// Work submissions wait for nothing, but are refused while `avs restart` hands the service over.
const GUARDED: [&str; 6] = ["/api/cc/send", "/api/cc/tui", "/api/cc/control", "/api/term/new", "/api/term/shared", "/api/claude/ask"];

async fn handle(app: Shared, mut req: Req) -> Result<Resp, std::io::Error> {
    let fields = access::Request {
        method: req.method.to_string(),
        path: req.path.clone(),
        upgrade: req.headers.contains_key("upgrade"),
        host: req.header("host").to_string(),
        cookie: req.cookie("avs"),
        hook: req.header("x-avs-token").to_string(),
        query_token: req.q("t").unwrap_or("").to_string(),
        ping: req.header("x-avs-ping").to_string(),
    };
    let mut pong = None;
    // A refused request is dropped without a response (an error from the service closes the connection).
    let deny = || Err(std::io::Error::other("refused"));
    if !store::allowed(&req.peer.to_string(), &app.cfg.borrow()) {
        return deny();
    }
    let Some((id, credential, decision, expires)) = app.devices.borrow().authorize(
        &app.token, req.peer.is_loopback(), &fields, store::now()
    ) else { return deny() };
    *req.connection.identity.borrow_mut() = id;
    req.connection.expires.set(expires);
    match decision {
        Decision::Deny(_) => return deny(),
        Decision::Pair => {
            let mut r = http::empty(303);
            http::header(&mut r, "location", "/");
            let secure = if req.secure { "; Secure" } else { "" };
            http::header(&mut r, "set-cookie", &format!("avs={}; HttpOnly; Max-Age=31536000; Path=/; SameSite=lax{secure}", credential));
            return Ok(finish(r));
        }
        Decision::Discovery(p) => {
            if !app.replay.borrow_mut().fresh(&p, Instant::now()) {
                return deny();
            }
            pong = Some(p);
        }
        Decision::Allow => {}
    }
    let _lock = if req.method == Method::POST && GUARDED.contains(&req.path.as_str()) {
        let lock = store::restart_lock(false);
        if !lock.acquired() {
            return Ok(finish(http::respond(503, Some("text/plain; charset=utf-8"), "AVS is restarting. Try again after reconnecting.")));
        }
        Some(lock)
    } else {
        None
    };
    let mut r = route(&app, &mut req).await;
    if let Some(p) = pong {
        http::header(&mut r, "x-avs-pong", &p);
    }
    Ok(finish(r))
}

fn finish(mut r: Resp) -> Resp {
    if r.status() != 101 {
        http::header(&mut r, "cache-control", "no-store");
        http::header(&mut r, "x-content-type-options", "nosniff");
    }
    r
}

async fn route(app: &Shared, req: &mut Req) -> Resp {
    let path = req.path.clone();
    let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let m = req.method.clone();
    let get = m == Method::GET || m == Method::HEAD;
    let post = m == Method::POST;
    match (seg.as_slice(), get, post) {
        ([""], true, _) => files::index(),
        (["api", "ping"], true, _) => http::json(serde_json::json!({"avs": 1})),
        (["manifest.webmanifest"], true, _) => files::manifest(),
        (["static", name], true, _) => files::static_file(name, req).await,
        (["api", "state"], true, _) => files::state(app, &req.cookie("avs")).await,
        (["api", "files", b, name], _, _) if get || m == Method::DELETE => files::box_file(app, req, b, name).await,
        (["api", "upload"], _, true) => files::upload(app, req, false).await,
        (["api", "push"], _, true) => files::push(req).await,
        (["api", "comments"], true, _) => files::comments_get(app, req),
        (["api", "comments"], _, _) if m == Method::PUT => files::comments_put(app, req).await,
        (["v", _tok, ..], true, _) => files::view_file(app, req, &seg[2..].join("/")).await,
        (["p", tok, port, ..], true, _) => proxy::passthrough(app, req, tok, port, &seg[3..].join("/")).await,
        (["oc-stream", ..], true, _) => proxy::opencode_stream(app, req, &seg[1..].join("/")),
        (["oc", ..], _, _) if req.headers.contains_key("upgrade") => proxy::opencode_socket(app, req, &seg[1..].join("/")),
        (["oc"] | ["oc", ..], _, _) => proxy::opencode(app, req, &seg[1..].join("/")).await,
        (["api", "claude", ..], _, _) => prompts::route(app, req, &seg[2..], &m).await,
        (["codex-ws"], true, _) => codex::socket(app, req),
        (["api", "codex", ..], _, _) => codex::route(app, req, &seg[2..], &m).await,
        (["cc-ws"], true, _) => cc::socket(app, req),
        (["api", "cc", ..], _, _) => cc::route(app, req, &seg[2..], &m).await,
        (["term-ws", sid], true, _) => term::socket(app, req, sid),
        (["api", "term"] | ["api", "term", ..], _, _) => term::route(app, req, &seg[2..], &m).await,
        _ => error(404, "Not Found"),
    }
}

async fn serve_tcp(app: Shared, stream: tokio::net::TcpStream, peer: SocketAddr, tls: Option<tokio_rustls::TlsAcceptor>) {
    use hyper_util::rt::{TokioIo, TokioTimer};
    let ip = match peer.ip() {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    if !store::allowed(&ip.to_string(), &app.cfg.borrow()) {
        return; // dropped before any byte is read
    }
    let Ok(socket) = stream.into_std() else {return};
    let Ok(stream) = socket.try_clone().and_then(tokio::net::TcpStream::from_std) else {return};
    let connection = Rc::new(Connection { socket, peer: ip, identity: RefCell::default(), expires: std::cell::Cell::new(u64::MAX) });
    {
        let mut all = app.connections.borrow_mut();
        all.retain(|c| c.strong_count() > 0);
        all.push(Rc::downgrade(&connection));
    }
    let _ = stream.set_nodelay(true);
    let secure = tls.is_some();
    let io: Box<dyn avs_chat::net::Io> = match tls {
        Some(acceptor) => match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
            Ok(Ok(s)) => Box::new(s),
            _ => return,
        },
        None => Box::new(stream),
    };
    let service = hyper::service::service_fn(move |r| {
        let app = app.clone();
        let connection = connection.clone();
        async move {
            match Req::new(r, ip, secure, connection) {
                Some(req) => handle(app, req).await,
                None => Err(std::io::Error::other("unreadable request")),
            }
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .max_buf_size(256 << 10)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades()
        .await;
}

async fn listen(app: Shared, listener: Rc<tokio::net::TcpListener>, tls: Option<tokio_rustls::TlsAcceptor>) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        tokio::task::spawn_local(serve_tcp(app.clone(), stream, peer, tls.clone()));
    }
}

/// The TLS acceptor for the home-network port, from this PC's own key (store::tls_files).
fn tls() -> std::io::Result<tokio_rustls::TlsAcceptor> {
    use std::io::BufReader;
    use std::sync::Arc;
    let (cert, key) = store::tls_files()?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(std::fs::File::open(cert)?)).collect::<std::io::Result<Vec<_>>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(std::fs::File::open(key)?))?.ok_or(std::io::ErrorKind::InvalidData)?;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut config = tokio_rustls::rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(std::io::Error::other)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// Every 5 minutes: Markdown builds idle past view_keep_hours. Hourly, opt-in: outbox files older than outbox_keep_days.
async fn sweep(root: PathBuf) {
    let mut n = 0u64;
    loop {
        let now = store::load_config(false);
        let root2 = root.clone();
        let _ = tokio::task::spawn_blocking(move || {
            avs_chat::view::scrap_idle(&root2, now.f64("view_keep_hours", 2.));
            if n % 12 == 0 {
                store::clean_outbox(&root2, now.f64("outbox_keep_days", 0.), false);
            }
        })
        .await;
        n += 1;
        tokio::time::sleep(Duration::from_secs(300)).await;
    }
}

pub fn main() -> std::io::Result<()> {
    let cfg = store::load_config(true);
    if cfg.flag("tunnel_only") && !cfg.flag("relay") {
        eprintln!("avs: \"tunnel_only\" needs \"relay\": true, or nothing could reach this PC.");
        std::process::exit(1);
    }
    let root = store::root_of(&cfg);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, async move {
        let _writer = devices::writer_lock()?;
        let listener = control::bind()?;
        let app = Rc::new(App {
            devices: RefCell::new(devices::Devices::load(&cfg)?),
            connections: RefCell::default(),
            token: cfg.token().to_string(),
            root: root.clone(),
            replay: RefCell::default(),
            prompts: prompts::Prompts::default(),
            codex: Rc::new(codex::Codex::new(&cfg)),
            cc: cc::Hub::new(&cfg),
            terms: term::Host::new(&cfg),
            cfg: RefCell::new(cfg.clone()),
        });
        let mut runtime = control::Runtime::default();
        runtime.network(&app, &cfg).await?;
        if let Err(e) = runtime.tunnel(cfg.clone()).await { eprintln!("avs: {e}"); }
        tokio::task::spawn_local(runtime.run(app.clone(), listener));
        let sessions = app.clone();
        tokio::task::spawn_local(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                sessions.disconnect(|_, _| false); // expire upgraded sockets too
            }
        });
        tokio::task::spawn_local(sweep(root.clone()));
        tokio::task::spawn_local(cc::sweep_code_inbox(app.clone()));
        term::start(&app).await;
        let mut term_signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = term_signal.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        // First, while the sessions still run: they come back on start.
        app.terms.shutdown(&app);
        app.codex.close().await;
        app.cc.close().await;
        Ok::<_, std::io::Error>(())
    })
}
