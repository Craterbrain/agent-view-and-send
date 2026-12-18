//! Provider processes (codex app-server, claude in stream-json mode) and the bounded event fan-out to phones.
use super::http::Ws;
use avs_chat::events::Events;
use avs_chat::process;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::{Message, protocol::CloseFrame};

pub const MAX_RECORD: usize = 64 << 20;
pub const SEND_TIMEOUT: Duration = Duration::from_secs(30);

fn nonblocking(fd: &OwnedFd) {
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK);
    }
}

/// The parent process environment.
pub fn environment() -> Vec<(OsString, OsString)> {
    std::env::vars_os().collect()
}

pub struct Child {
    pub pid: i32,
    pidfd: Rc<AsyncFd<OwnedFd>>,
    stdin: tokio::sync::Mutex<Option<pipe::Sender>>,
    code: Rc<Cell<Option<i32>>>,
    exited: Rc<Notify>,
}

impl Child {
    /// Spawn a provider with stdin and stdout pipes. A failure is never retried: it may have executed.
    pub fn launch(argv: &[OsString], cwd: Option<&Path>, env: &[(OsString, OsString)]) -> std::io::Result<(Rc<Child>, pipe::Receiver)> {
        let s = process::spawn(process::build(argv, cwd, env)?)?;
        nonblocking(&s.stdin);
        nonblocking(&s.stdout);
        let stdin = pipe::Sender::from_owned_fd(s.stdin)?;
        let stdout = pipe::Receiver::from_owned_fd(s.stdout)?;
        let child = Rc::new(Child {
            pid: s.pid,
            pidfd: Rc::new(#[allow(deprecated)] AsyncFd::new(s.pidfd)?),
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            code: Rc::default(),
            exited: Rc::new(Notify::new()),
        });
        child.watch();
        Ok((child, stdout))
    }

    /// A child already started elsewhere (a PTY session leader), watched through its pidfd.
    pub fn adopt(pid: i32, pidfd: OwnedFd) -> std::io::Result<Rc<Child>> {
        let child = Rc::new(Child {
            pid,
            pidfd: Rc::new(#[allow(deprecated)] AsyncFd::new(pidfd)?),
            stdin: tokio::sync::Mutex::new(None),
            code: Rc::default(),
            exited: Rc::new(Notify::new()),
        });
        child.watch();
        Ok(child)
    }

    fn watch(self: &Rc<Self>) {
        let (fd, code, exited) = (self.pidfd.clone(), self.code.clone(), self.exited.clone());
        tokio::task::spawn_local(async move {
            loop {
                let Ok(mut guard) = fd.readable().await else { break };
                match process::reap(fd.get_ref()) {
                    Ok(Some(c)) => {
                        code.set(Some(c));
                        break;
                    }
                    Ok(None) => guard.clear_ready(),
                    Err(_) => {
                        code.set(Some(255));
                        break;
                    }
                }
            }
            exited.notify_waiters();
        });
    }

    pub fn running(&self) -> bool {
        self.code.get().is_none()
    }

    pub async fn wait(&self) -> i32 {
        loop {
            let notified = self.exited.notified();
            if let Some(c) = self.code.get() {
                return c;
            }
            notified.await;
        }
    }

    pub fn signal(&self, force: bool) {
        if self.running() {
            let _ = process::stop(self.pidfd.get_ref(), force);
        }
    }

    pub async fn write(&self, line: &[u8]) -> std::io::Result<()> {
        let mut stdin = self.stdin.lock().await;
        let Some(w) = stdin.as_mut() else { return Err(std::io::ErrorKind::BrokenPipe.into()) };
        w.write_all(line).await
    }

    pub async fn close_stdin(&self) {
        self.stdin.lock().await.take();
    }

    /// Close stdin, TERM, then KILL after `grace` seconds.
    pub async fn stop(&self, grace: Duration) {
        if !self.running() {
            return;
        }
        self.close_stdin().await;
        self.signal(false);
        if tokio::time::timeout(grace, self.wait()).await.is_err() {
            self.signal(true);
            let _ = tokio::time::timeout(Duration::from_secs(5), self.wait()).await;
        }
    }
}

/// JSON records from a provider's stdout, one per line. A record over 64 MiB is dropped up to its newline.
pub struct Lines {
    reader: tokio::io::BufReader<pipe::Receiver>,
}

impl Lines {
    pub fn new(r: pipe::Receiver) -> Lines {
        Lines { reader: tokio::io::BufReader::with_capacity(512 << 10, r) }
    }

    pub async fn next(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        let mut over = false;
        loop {
            let buf = self.reader.fill_buf().await.ok()?;
            if buf.is_empty() {
                return if line.is_empty() || over { None } else { Some(line) };
            }
            let (chunk, done) = match buf.iter().position(|&b| b == b'\n') {
                Some(i) => (&buf[..i], i + 1),
                None => (buf, buf.len()),
            };
            if !over {
                if line.len() + chunk.len() > MAX_RECORD {
                    over = true;
                    line = Vec::new();
                } else {
                    line.extend_from_slice(chunk);
                }
            }
            let ended = done <= buf.len() && buf.get(done - 1) == Some(&b'\n');
            self.reader.consume(done);
            if ended {
                if over {
                    eprintln!("avs: a chat record exceeded the size limit");
                    over = false;
                    continue;
                }
                return Some(line);
            }
        }
    }
}

// ---- subscriptions -----------------------------------------------------------------------------------------------------

pub const MAX_EVENTS: usize = 1024;
pub const MAX_BYTES: usize = 4 << 20;

/// One consumer with a bounded FIFO. Overflow closes it; the phone reconnects for a fresh snapshot.
pub struct Sub {
    q: RefCell<Events>,
    closed: Cell<bool>,
    ready: Notify,
}

impl Sub {
    pub fn new(events: usize, bytes: usize) -> Rc<Sub> {
        Rc::new(Sub { q: RefCell::new(Events::new(events, bytes)), closed: Cell::new(false), ready: Notify::new() })
    }
    pub fn close(&self) {
        self.closed.set(true);
        self.ready.notify_one();
    }
    pub fn closed(&self) -> bool {
        self.closed.get()
    }
    pub fn push(&self, frame: &[u8]) -> bool {
        if self.closed.get() {
            return false;
        }
        if !self.q.borrow_mut().push(frame) {
            self.close();
            return false;
        }
        self.ready.notify_one();
        true
    }
    /// The next frame, or None once closed.
    pub async fn get(&self) -> Option<Box<[u8]>> {
        loop {
            if self.closed.get() {
                return None;
            }
            if let Some(f) = self.q.borrow_mut().pop() {
                return Some(f);
            }
            self.ready.notified().await;
        }
    }
}

#[derive(Default)]
pub struct Subs(RefCell<Vec<Rc<Sub>>>);

pub fn encode(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

impl Subs {
    pub fn broadcast(&self, v: &Value) {
        if self.0.borrow().is_empty() {
            return;
        }
        let frame = encode(v);
        self.0.borrow_mut().retain(|s| s.push(&frame));
    }
    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
    pub fn subscribe(&self) -> Rc<Sub> {
        let s = Sub::new(MAX_EVENTS, MAX_BYTES);
        self.0.borrow_mut().push(s.clone());
        s
    }
    pub fn remove(&self, s: &Rc<Sub>) {
        self.0.borrow_mut().retain(|x| !Rc::ptr_eq(x, s));
        s.close();
    }
}

pub async fn close_ws(ws: &mut Ws, code: u16) {
    let frame = CloseFrame { code: code.into(), reason: "".into() };
    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(Some(frame))).await;
}

/// Run a chat socket: the initial messages, then every broadcast frame, while `receive` handles what the phone sends.
/// Overflow or a stalled send closes with 1013 (try again); the phone reconnects and gets a fresh snapshot.
pub async fn socket<F, Fut>(ws: Ws, subs: &Subs, initial: Vec<Value>, ping: bool, receive: F)
where
    F: FnOnce(futures_util::stream::SplitStream<Ws>, Rc<Sub>, Rc<tokio::sync::mpsc::UnboundedSender<Value>>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let sub = subs.subscribe();
    let (mut tx, rx) = ws.split();
    // replies to the phone's own requests go out beside the broadcast frames
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let reply_tx = Rc::new(reply_tx);
    let retry = Rc::new(Cell::new(false));
    let publish = {
        let sub = sub.clone();
        let retry = retry.clone();
        async move {
            for event in initial {
                if tokio::time::timeout(SEND_TIMEOUT, tx.send(Message::text(String::from_utf8_lossy(&encode(&event)).into_owned()))).await.map_or(true, |r| r.is_err()) {
                    retry.set(true);
                    return tx;
                }
            }
            loop {
                let frame = tokio::select! {
                    f = async { if ping { tokio::time::timeout(Duration::from_secs(15), sub.get()).await.unwrap_or(Some(Box::from(&b"{\"t\":\"ping\"}"[..]))) } else { sub.get().await } } => match f {
                        Some(f) => String::from_utf8_lossy(&f).into_owned(),
                        None => {
                            retry.set(true);
                            return tx;
                        }
                    },
                    r = reply_rx.recv() => match r {
                        Some(v) => String::from_utf8_lossy(&encode(&v)).into_owned(),
                        None => return tx,
                    },
                };
                match tokio::time::timeout(SEND_TIMEOUT, tx.send(Message::text(frame))).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return tx,
                    Err(_) => {
                        retry.set(true);
                        return tx;
                    }
                }
            }
        }
    };
    let recv = receive(rx, sub.clone(), reply_tx.clone());
    let mut publish = Box::pin(publish);
    let tx = tokio::select! {
        tx = &mut publish => Some(tx),
        _ = recv => None,
    };
    subs.remove(&sub);
    if let Some(mut tx) = tx {
        let code = if retry.get() { 1013 } else { 1000 };
        let _ = tokio::time::timeout(Duration::from_secs(5), tx.send(Message::Close(Some(CloseFrame { code: code.into(), reason: "".into() })))).await;
    }
}
