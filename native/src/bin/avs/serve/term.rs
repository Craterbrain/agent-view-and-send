//! Terminal sessions for AVS Code: a pty on this PC, streamed to the phone, where libghostty-vt draws it.
//!
//! One Session per terminal (a shell, `claude` or `codex`). It keeps:
//! - a byte ring buffer: every byte the pty produced has an offset (bytes since the session started). A phone that drops
//!   comes back with "I have everything up to N" and gets exactly the bytes after N;
//! - resize marks in the same offset space. The phone resizes its terminal only when the stream says so, at the same
//!   offset the PC mirror did, so both run identical input and stay identical;
//! - a mirror: a libghostty-vt terminal fed the same bytes. It answers the program's queries (cursor position, device
//!   attributes, sizes) whether or not a phone is there, and its snapshot catches up a phone whose offset has left the
//!   ring. Without the library the session still works, from the ring alone.
//!
//! Wire format on /term-ws/{id} (code-app/docs/TERMINAL-DESIGN.md §3):
//! - phone -> PC, text JSON: {"t":"hello","offset":N|-1,"cols","rows","cw","ch","build"}, {"t":"resize",...}, {"t":"ping"},
//!   {"t":"input","text"}, {"t":"sudo-reply",...}; binary: keyboard/paste bytes for the pty, unchanged.
//! - PC -> phone, binary: 1 byte kind + 8 byte big-endian offset + payload (1 bytes, 2 snapshot, 3 resize: cols u16,
//!   rows u16, cell w u32, cell h u32); text JSON: welcome, exit, pong, title, error, insert, sudo, sudo-done, sudo-result.
use super::child::{Child, SEND_TIMEOUT, Sub};
use super::http::{self, Req, Resp, error, json};
use super::sudo::Channel;
use super::{App, Shared};
use avs_chat::ring::Ring;
use avs_chat::store::{self, Config};
use futures_util::{SinkExt, StreamExt};
use hyper::Method;
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::{CString, OsString, c_void};
use std::io::{Read, Seek, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use tokio::io::unix::AsyncFd;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::{Message, protocol::CloseFrame};

const RING_BYTES: usize = 4 << 20;
const MAX_MARKS: usize = 320; // replay needs up to two frames per mark, plus image inserts
const QUEUE_BYTES: usize = 8 << 20; // room for a full ring replay, resize marks and live output
const BATCH_SECONDS: f64 = 0.004; // coalesce pty reads this long, or up to BATCH_BYTES, before sending a frame
const BATCH_BYTES: u64 = 16 << 10;
const SEND_LIMIT: u64 = 256 << 10; // largest bytes frame
const IDLE_SECONDS: f64 = 8. * 3600.; // no phone attached for this long: end the session
const EXITED_KEEP: f64 = 600.; // an ended session stays this long (its last screen still readable)
const SCROLLBACK_LINES: usize = 10000;
const CHUNK: usize = 64 << 10;
const WRITE_LIMIT: usize = 256 << 10;
const IMAGE_MAX: u64 = 30 << 20;
const EXPIRES: f64 = 300.; // sudo requests, as sudo's own passwd_timeout
const BYTES: u8 = 1;
const SNAPSHOT: u8 = 2;
const RESIZE: u8 = 3;
const KINDS: [&str; 3] = ["claude", "codex", "shell"];
const NOTE: &[u8] = "\r\n\x1b[2m── AVS restarted · this session was resumed ──\x1b[0m\r\n".as_bytes();

type Size = [u32; 4]; // cols, rows, cell width, cell height

fn frame(kind: u8, offset: u64, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(9 + payload.len());
    v.push(kind);
    v.extend_from_slice(&offset.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

fn size_payload(s: Size) -> Vec<u8> {
    let mut v = Vec::with_capacity(12);
    v.extend_from_slice(&(s[0] as u16).to_be_bytes());
    v.extend_from_slice(&(s[1] as u16).to_be_bytes());
    v.extend_from_slice(&s[2].to_be_bytes());
    v.extend_from_slice(&s[3].to_be_bytes());
    v
}

/// Width and height from an image file's header (PNG, JPEG, GIF, WebP), without decoding it.
pub fn image_size(path: &Path) -> Option<(u32, u32)> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path).ok()?;
    let mut head = [0u8; 64];
    let n = f.read(&mut head).ok()?;
    let h = &head[..n];
    let le = |i: usize| u16::from_le_bytes([h[i], h[i + 1]]) as u32;
    if h.starts_with(b"\x89PNG\r\n\x1a\n") && n >= 24 {
        return Some((u32::from_be_bytes(h[16..20].try_into().ok()?), u32::from_be_bytes(h[20..24].try_into().ok()?)));
    }
    if (h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a")) && n >= 10 {
        return Some((le(6), le(8)));
    }
    if h.starts_with(b"RIFF") && h.get(8..12) == Some(b"WEBP") && n >= 30 {
        let tri = |i: usize| h[i] as u32 | (h[i + 1] as u32) << 8 | (h[i + 2] as u32) << 16;
        return match &h[12..16] {
            b"VP8 " => Some((le(26) & 0x3fff, le(28) & 0x3fff)),
            b"VP8L" => {
                let b = u32::from_le_bytes(h[21..25].try_into().ok()?);
                Some(((b & 0x3fff) + 1, ((b >> 14) & 0x3fff) + 1))
            }
            b"VP8X" => Some((tri(24) + 1, tri(27) + 1)),
            _ => None,
        };
    }
    if h.starts_with(&[0xff, 0xd8]) {
        f.seek(std::io::SeekFrom::Start(2)).ok()?;
        loop {
            let mut m = [0u8; 2];
            f.read_exact(&mut m).ok()?;
            if m[0] != 0xff {
                return None;
            }
            if m[1] == 0xd8 || m[1] == 0x01 || (0xd0..=0xd7).contains(&m[1]) {
                continue;
            }
            let mut l = [0u8; 2];
            f.read_exact(&mut l).ok()?;
            let len = u16::from_be_bytes(l) as i64;
            if (0xc0..=0xcf).contains(&m[1]) && ![0xc4, 0xc8, 0xcc].contains(&m[1]) {
                let mut sof = [0u8; 5];
                f.read_exact(&mut sof).ok()?;
                return Some((u16::from_be_bytes([sof[3], sof[4]]) as u32, u16::from_be_bytes([sof[1], sof[2]]) as u32));
            }
            f.seek(std::io::SeekFrom::Current(len - 2)).ok()?;
        }
    }
    None
}

/// What the phone looks for to place an image Claude read (the newest line with any of these, newline-separated).
fn anchor_texts(name: &str) -> String {
    let mut v = vec![format!("{name})"), "Read 1 file".to_string()];
    v.extend((2..10).map(|n| format!("Read {n} files")));
    v.join("\n")
}

// ---- libghostty-vt (the mirror) ------------------------------------------------------------------------------------------

#[repr(C)]
struct GSize {
    rows: u16,
    columns: u16,
    cell_width: u32,
    cell_height: u32,
}

type WritePty = unsafe extern "C" fn(*mut c_void, *mut c_void, *const u8, usize);
type SizeFn = unsafe extern "C" fn(*mut c_void, *mut c_void, *mut GSize) -> bool;
const OPT_USERDATA: i32 = 1;
const OPT_WRITE_PTY: i32 = 2;
const OPT_SIZE: i32 = 7;
const OPT_SCROLLBACK_MAX_BYTES: i32 = 28;
const OPT_SCROLLBACK_MAX_LINES: i32 = 29;

/// The few libghostty-vt calls the mirror needs.
pub struct Ghostty {
    pub version: String,
    terminal_new: unsafe extern "C" fn(*const c_void, *mut *mut c_void, u16, u16) -> i32,
    terminal_free: unsafe extern "C" fn(*mut c_void),
    vt_write: unsafe extern "C" fn(*mut c_void, *const u8, usize),
    resize: unsafe extern "C" fn(*mut c_void, u16, u16, u32, u32) -> i32,
    set: unsafe extern "C" fn(*mut c_void, i32, *const c_void) -> i32,
    snapshot: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut u8, *mut usize) -> i32,
    free: unsafe extern "C" fn(*const c_void, *mut u8, usize),
    formatter_new: unsafe extern "C" fn(*const c_void, *mut *mut c_void, *mut c_void) -> i32,
    formatter_set: unsafe extern "C" fn(*mut c_void, i32, *const c_void) -> i32,
    format: unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut u8, *mut usize) -> i32,
    formatter_free: unsafe extern "C" fn(*mut c_void),
}

/// libghostty-vt.so for the PC: `ghostty_lib` in the config, else the AVS Code checkout's native/pc.
pub fn find_library(cfg: &Config) -> Option<PathBuf> {
    let mut candidates = vec![];
    if !cfg.str("ghostty_lib").is_empty() {
        candidates.push(store::expand(cfg.str("ghostty_lib")));
    }
    candidates.push(store::repo_dir().join("code-app/native/pc/libghostty-vt.so"));
    candidates.push(store::home().join(".local/share/avs/libghostty/pc/libghostty-vt.so"));
    candidates.into_iter().find(|p| p.is_file())
}

impl Ghostty {
    pub fn load(path: &Path) -> Option<Ghostty> {
        let c = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
        let lib = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return None;
        }
        let sym = |name: &str| -> Option<*mut c_void> {
            let n = CString::new(name).ok()?;
            let p = unsafe { libc::dlsym(lib, n.as_ptr()) };
            (!p.is_null()).then_some(p)
        };
        unsafe {
            let version: unsafe extern "C" fn() -> *const libc::c_char = std::mem::transmute(sym("ghostty_version")?);
            Some(Ghostty {
                version: std::ffi::CStr::from_ptr(version()).to_string_lossy().into_owned(),
                terminal_new: std::mem::transmute(sym("ghostty_terminal_new")?),
                terminal_free: std::mem::transmute(sym("ghostty_terminal_free")?),
                vt_write: std::mem::transmute(sym("ghostty_terminal_vt_write")?),
                resize: std::mem::transmute(sym("ghostty_terminal_resize")?),
                set: std::mem::transmute(sym("ghostty_terminal_set")?),
                snapshot: std::mem::transmute(sym("ghostty_snapshot_encode_alloc")?),
                free: std::mem::transmute(sym("ghostty_free")?),
                formatter_new: std::mem::transmute(sym("ghostty_formatter_terminal_new")?),
                formatter_set: std::mem::transmute(sym("ghostty_formatter_set")?),
                format: std::mem::transmute(sym("ghostty_formatter_format_alloc")?),
                formatter_free: std::mem::transmute(sym("ghostty_formatter_free")?),
            })
        }
    }
}

/// What the mirror's callbacks reach through their userdata pointer.
struct MirrorState {
    replies: Vec<u8>,
    size: Size,
}

unsafe extern "C" fn on_write_pty(_t: *mut c_void, user: *mut c_void, data: *const u8, len: usize) {
    if user.is_null() || data.is_null() {
        return;
    }
    let st = unsafe { &mut *(user as *mut MirrorState) };
    st.replies.extend_from_slice(unsafe { std::slice::from_raw_parts(data, len) });
}

unsafe extern "C" fn on_size(_t: *mut c_void, user: *mut c_void, out: *mut GSize) -> bool {
    if user.is_null() || out.is_null() {
        return false;
    }
    let st = unsafe { &*(user as *const MirrorState) };
    unsafe {
        *out = GSize { rows: st.size[1] as u16, columns: st.size[0] as u16, cell_width: st.size[2], cell_height: st.size[3] };
    }
    true
}

/// A libghostty-vt terminal fed every pty byte. Replies to the program's queries go back into the pty.
pub struct Mirror {
    g: Rc<Ghostty>,
    t: *mut c_void,
    state: Box<MirrorState>,
}

impl Mirror {
    fn new(g: Rc<Ghostty>, size: Size) -> Option<Mirror> {
        let mut t = std::ptr::null_mut();
        if unsafe { (g.terminal_new)(std::ptr::null(), &mut t, size[0] as u16, size[1] as u16) } != 0 || t.is_null() {
            return None;
        }
        let mut state = Box::new(MirrorState { replies: vec![], size });
        unsafe {
            (g.set)(t, OPT_USERDATA, &mut *state as *mut MirrorState as *const c_void);
            (g.set)(t, OPT_WRITE_PTY, on_write_pty as WritePty as *const c_void);
            (g.set)(t, OPT_SIZE, on_size as SizeFn as *const c_void);
            let lines: usize = SCROLLBACK_LINES;
            let unlimited: usize = usize::MAX;
            (g.set)(t, OPT_SCROLLBACK_MAX_LINES, &lines as *const usize as *const c_void);
            (g.set)(t, OPT_SCROLLBACK_MAX_BYTES, &unlimited as *const usize as *const c_void);
        }
        let mut m = Mirror { g, t, state };
        m.resize(size);
        Some(m)
    }

    /// Feed bytes; returns what the terminal wants written back to the program.
    fn write(&mut self, data: &[u8]) -> Vec<u8> {
        unsafe { (self.g.vt_write)(self.t, data.as_ptr(), data.len()) };
        std::mem::take(&mut self.state.replies)
    }

    fn resize(&mut self, s: Size) {
        self.state.size = s;
        unsafe { (self.g.resize)(self.t, s[0] as u16, s[1] as u16, s[2], s[3]) };
    }

    fn snapshot(&self) -> Option<Vec<u8>> {
        let (mut ptr, mut n) = (std::ptr::null_mut(), 0usize);
        if unsafe { (self.g.snapshot)(self.t, std::ptr::null(), &mut ptr, &mut n) } != 0 {
            return None;
        }
        let out = if ptr.is_null() { vec![] } else { unsafe { std::slice::from_raw_parts(ptr, n) }.to_vec() };
        unsafe { (self.g.free)(std::ptr::null(), ptr, n) };
        Some(out)
    }

    /// Everything on screen and in scrollback as VT text (styles kept, soft wraps joined so it re-wraps at any width):
    /// what a session is saved as, to be written into a new terminal after AVS restarts.
    fn write_history(&self, out: &mut impl Write) -> std::io::Result<()> {
        let mut f = std::ptr::null_mut();
        if unsafe { (self.g.formatter_new)(std::ptr::null(), &mut f, self.t) } != 0 {
            return Err(std::io::Error::other("Terminal history formatting failed"));
        }
        let r = (|| {
            let (vt, yes, none): (i32, bool, u32) = (1, true, 0);
            unsafe {
                (self.g.formatter_set)(f, 1, &vt as *const i32 as *const c_void); // EMIT: VT
                (self.g.formatter_set)(f, 2, &yes as *const bool as *const c_void); // UNWRAP
                (self.g.formatter_set)(f, 5, &none as *const u32 as *const c_void); // EXTRAS: none
            }
            let (mut ptr, mut n) = (std::ptr::null_mut(), 0usize);
            if unsafe { (self.g.format)(f, std::ptr::null(), &mut ptr, &mut n) } != 0 {
                return Err(std::io::Error::other("Terminal history formatting failed"));
            }
            let r = if ptr.is_null() { Ok(()) } else { out.write_all(unsafe { std::slice::from_raw_parts(ptr, n) }) };
            unsafe { (self.g.free)(std::ptr::null(), ptr, n) };
            r
        })();
        unsafe { (self.g.formatter_free)(f) };
        r
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        unsafe { (self.g.terminal_free)(self.t) };
    }
}

// ---- checkpoints (compatible with the earlier .vt.gz and .json pairs) ------------------------------------------------------

fn save_checkpoint(dir: &Path, meta: &Value, write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>) -> std::io::Result<()> {
    let sid = meta["id"].as_str().unwrap_or("");
    // Private from creation. Keep the previous checkpoint on formatting or disk errors.
    let vt = tempfile::NamedTempFile::new_in(dir)?;
    let info = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut gz = flate2::GzBuilder::new().mtime(0).write(vt.as_file(), flate2::Compression::new(6));
        write(&mut gz)?;
        gz.finish()?;
    }
    info.as_file().write_all(&serde_json::to_vec(meta)?)?;
    vt.persist(dir.join(format!("{sid}.vt.gz"))).map_err(|e| e.error)?;
    info.persist(dir.join(format!("{sid}.json"))).map_err(|e| e.error)?;
    Ok(())
}

/// The saved history, its trailing blank lines trimmed, then the note. Validates the gzip stream first.
fn checkpoint_history(path: &Path, mut replay: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut end = 0usize;
    let mut pos = 0usize;
    let mut src = flate2::read::GzDecoder::new(std::fs::File::open(path)?);
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let block = &buf[..n];
        let trimmed = block.iter().rposition(|&b| b != b'\r' && b != b'\n').map(|i| i + 1).unwrap_or(0);
        if trimmed > 0 {
            end = pos + trimmed;
        }
        pos += n;
    }
    // Rewind the validated file, even if a new checkpoint has replaced its path.
    let mut file = src.into_inner();
    file.rewind()?;
    let mut src = flate2::read::GzDecoder::new(file);
    while end > 0 {
        let n = src.read(&mut buf[..CHUNK.min(end)])?;
        if n == 0 {
            return Err(std::io::Error::other("Short terminal checkpoint"));
        }
        end -= n;
        replay(&buf[..n]);
    }
    replay(NOTE);
    Ok(())
}

// ---- one terminal session ----------------------------------------------------------------------------------------------

/// One phone connection: what it has been sent so far, and its outgoing queue.
pub struct Client {
    sent: Cell<i64>, // stream offset the next bytes frame starts at; -1 until the hello
    marks: Cell<u64>, // how many resize marks it has been given (index into Session.marks)
    queue: Rc<Sub>,
    initial: RefCell<Option<Vec<u8>>>,
    first: Cell<bool>,
    overflow: Cell<bool>,
}

impl Client {
    fn new() -> Rc<Client> {
        Rc::new(Client { sent: Cell::new(-1), marks: Cell::new(0), queue: Sub::new(1024, QUEUE_BYTES), initial: RefCell::default(), first: Cell::new(true), overflow: Cell::new(false) })
    }

    fn put(&self, item: &[u8]) {
        if self.queue.closed() {
            return;
        }
        // A full mirror snapshot can exceed the ordinary backlog budget. Only the very first frame qualifies.
        let initial = self.first.replace(false);
        if initial && item.first() == Some(&SNAPSHOT) {
            *self.initial.borrow_mut() = Some(item.to_vec());
            return;
        }
        if !self.queue.push(item) {
            self.overflow.set(true);
        }
    }

    fn put_json(&self, v: &Value) {
        self.put(&serde_json::to_vec(v).unwrap_or_default());
    }

    fn close(&self) {
        self.initial.borrow_mut().take();
        self.queue.close();
    }

    async fn get(&self) -> Option<Vec<u8>> {
        if let Some(i) = self.initial.borrow_mut().take() {
            return Some(i);
        }
        self.queue.get().await.map(Vec::from)
    }
}

pub struct SudoReq {
    pub id: String,
    prompt: String,
    command: String,
    created: f64,
    answer: RefCell<Option<tokio::sync::oneshot::Sender<Option<String>>>>,
}

impl SudoReq {
    fn message(&self) -> Value {
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").map(|h| h.trim().to_string()).unwrap_or_default();
        json!({"t": "sudo", "id": self.id, "prompt": self.prompt, "command": self.command, "user": std::env::var("USER").unwrap_or_default(),
               "host": host, "expires": (self.created + EXPIRES) as i64})
    }
}

pub struct Session {
    pub id: String,
    pub kind: String,
    cwd: String,
    title: String,
    created: Cell<f64>,
    ring: RefCell<Ring>,
    start: Cell<u64>, // offset of ring[0] (a restored session starts past its old end)
    end: Cell<u64>,   // offset just after the last byte
    pub resume_id: RefCell<String>,
    saved_at_end: Cell<i64>,
    marks: RefCell<VecDeque<(u64, Size)>>,
    last_lost_mark: Cell<i64>,
    mark_base: Cell<u64>,
    inserts: RefCell<Vec<(String, Value)>>,
    shared: Cell<bool>,
    sudo: RefCell<Vec<Rc<SudoReq>>>,
    size: Cell<Size>,
    clients: RefCell<Vec<Rc<Client>>>,
    last_client: Cell<f64>,
    exit_code: Cell<Option<i32>>,
    ended_at: Cell<f64>,
    mirror: RefCell<Option<Mirror>>,
    build: String,
    flush_scheduled: Cell<bool>,
    fd: RefCell<Option<Rc<AsyncFd<OwnedFd>>>>,
    child: Rc<Child>,
    pending: RefCell<Vec<u8>>, // input not yet written to the pty
    drained: Notify,
    writable: Notify,
    input_lock: tokio::sync::Mutex<()>,
    restored: Cell<bool>,
    pub tui_for: RefCell<String>,
    closed: Cell<bool>,
}

impl Session {
    fn running(&self) -> bool {
        self.exit_code.get().is_none()
    }

    pub fn info(&self) -> Value {
        let s = self.size.get();
        json!({"id": self.id, "kind": self.kind, "title": self.title, "cwd": self.cwd, "created": self.created.get() as i64,
               "running": self.running(), "exit": self.exit_code.get(), "attached": self.clients.borrow().len(),
               "inserts": self.inserts.borrow().len(), "shared": self.shared.get(), "sudo": self.sudo.borrow().len(),
               "restored": self.restored.get(), "cols": s[0], "rows": s[1]})
    }

    fn master(&self) -> Option<Rc<AsyncFd<OwnedFd>>> {
        self.fd.borrow().clone()
    }

    fn try_write(&self, data: &[u8]) -> Option<usize> {
        let fd = self.master()?;
        let n = unsafe { libc::write(fd.as_raw_fd(), data.as_ptr().cast(), data.len()) };
        if n >= 0 {
            return Some(n as usize);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::EINTR) => Some(0),
            _ => None,
        }
    }

    /// Queue bytes for the pty. Returns false when input is closed or more than 256 KiB would be waiting.
    fn submit(&self, data: &[u8]) -> bool {
        if self.closed.get() || self.master().is_none() {
            return false;
        }
        let mut pending = self.pending.borrow_mut();
        if pending.len() + data.len() > WRITE_LIMIT {
            return false;
        }
        if !pending.is_empty() {
            pending.extend_from_slice(data);
            return true;
        }
        let Some(sent) = self.try_write(data) else { return false };
        if sent < data.len() {
            pending.extend_from_slice(&data[sent..]);
            self.writable.notify_one();
        }
        true
    }

    /// The phone's input: one paste stays one operation even with several phones attached.
    async fn send_input(&self, data: &[u8]) -> Result<(), ()> {
        let _g = self.input_lock.lock().await;
        for chunk in data.chunks(CHUNK) {
            if !self.pending.borrow().is_empty() {
                let wait = async {
                    loop {
                        let n = self.drained.notified();
                        if self.pending.borrow().is_empty() || self.closed.get() {
                            break;
                        }
                        n.await;
                    }
                };
                if tokio::time::timeout(Duration::from_secs(30), wait).await.is_err() {
                    return Err(());
                }
            }
            if !self.submit(chunk) {
                return Err(());
            }
        }
        Ok(())
    }

    fn input(&self, data: &[u8]) {
        if self.running() && !data.is_empty() && !self.submit(data) {
            self.broadcast(&json!({"t": "error", "error": "Terminal input unavailable."}));
        }
    }

    fn broadcast(&self, v: &Value) {
        for c in self.clients.borrow().iter() {
            c.put_json(v);
        }
    }

    fn append(self: &Rc<Self>, data: &[u8]) {
        let retained = self.ring.borrow_mut().append(data, RING_BYTES);
        self.end.set(self.end.get() + data.len() as u64);
        if self.end.get() - retained as u64 > self.start.get() {
            self.start.set(self.end.get() - retained as u64);
            let mut marks = self.marks.borrow_mut();
            while marks.front().is_some_and(|(o, _)| *o < self.start.get()) {
                marks.pop_front();
                self.mark_base.set(self.mark_base.get() + 1);
            }
        }
        let reply = self.mirror.borrow_mut().as_mut().map(|m| m.write(data)).unwrap_or_default();
        if !reply.is_empty() {
            self.submit(&reply);
        }
        let behind = self.clients.borrow().iter().filter(|c| c.sent.get() >= 0).map(|c| c.sent.get() as u64).min().unwrap_or(self.end.get());
        if self.end.get() - behind >= BATCH_BYTES {
            self.flush();
        } else if !self.flush_scheduled.replace(true) {
            let s = self.clone();
            tokio::task::spawn_local(async move {
                tokio::time::sleep(Duration::from_secs_f64(BATCH_SECONDS)).await;
                if s.flush_scheduled.get() {
                    s.flush();
                }
            });
        }
    }

    fn read_ring(&self, offset: u64, len: u64) -> Vec<u8> {
        let mut buf = vec![0u8; len as usize];
        let ok = self.ring.borrow().read((offset - self.start.get()) as usize, &mut buf);
        if ok { buf } else { vec![] }
    }

    /// Send every phone what it has not had yet: bytes and resize marks, in stream order.
    fn flush(&self) {
        self.flush_scheduled.set(false);
        let clients: Vec<Rc<Client>> = self.clients.borrow().clone();
        for c in clients {
            if c.sent.get() < 0 || c.queue.closed() {
                continue;
            }
            if (c.sent.get() as u64) < self.start.get() {
                // fell behind the ring (a very slow phone): catch it up from the mirror
                let build = self.build.clone();
                self.position(&c, -1, &build);
            }
            while !c.queue.closed() {
                let marks = self.marks.borrow();
                let next = self.mark_base.get() + marks.len() as u64;
                let index = c.marks.get().saturating_sub(self.mark_base.get()) as usize;
                let pending = marks.get(index).copied();
                drop(marks);
                let stop = pending.map(|p| p.0).unwrap_or(self.end.get());
                while (c.sent.get() as u64) < stop && !c.queue.closed() {
                    let sent = c.sent.get() as u64;
                    let n = (stop - sent).min(SEND_LIMIT);
                    c.put(&frame(BYTES, sent, &self.read_ring(sent, n)));
                    c.sent.set((sent + n) as i64);
                }
                let Some((o, s)) = pending else {
                    c.marks.set(next);
                    break;
                };
                c.put(&frame(RESIZE, o, &size_payload(s)));
                c.marks.set(self.mark_base.get() + index as u64 + 1);
            }
        }
    }

    /// Where a phone starts: at `offset` if the ring still has it (replay), else at a mirror snapshot, else (no mirror
    /// or a different libghostty on the phone) from the oldest byte the ring has.
    fn position(&self, c: &Client, offset: i64, build: &str) {
        let (start, end) = (self.start.get() as i64, self.end.get() as i64);
        if self.last_lost_mark.get() < offset && start <= offset && offset <= end {
            c.sent.set(offset);
            let before = self.marks.borrow().iter().filter(|(o, _)| (*o as i64) < offset).count() as u64;
            c.marks.set(self.mark_base.get() + before); // marks at the offset again: resizing is idempotent
            return;
        }
        let snap = if build == self.build { self.mirror.borrow().as_ref().and_then(Mirror::snapshot) } else { None };
        if let Some(snap) = snap {
            c.put(&frame(SNAPSHOT, self.end.get(), &snap));
            c.sent.set(end);
            c.marks.set(self.mark_base.get() + self.marks.borrow().len() as u64);
        } else if start == 0 && self.last_lost_mark.get() < 0 {
            // the ring holds the whole session, starting with its first size mark
            c.sent.set(0);
            c.marks.set(self.mark_base.get());
        } else {
            if build != self.build {
                c.put_json(&json!({"t": "error", "error": "The phone's terminal library differs from the PC's; showing recent output only. Update AVS Code or the PC."}));
            }
            c.put(&frame(RESIZE, self.start.get(), &size_payload(self.size.get())));
            c.sent.set(start);
            c.marks.set(self.mark_base.get() + self.marks.borrow().len() as u64);
        }
    }

    fn resize(&self, cols: i64, rows: i64, cw: i64, ch: i64) {
        let s: Size = [cols.clamp(2, 1000) as u32, rows.clamp(1, 500) as u32, cw.clamp(0, 1000) as u32, ch.clamp(0, 1000) as u32];
        if s == self.size.get() {
            return;
        }
        self.flush(); // bytes before the mark go out before it
        self.size.set(s);
        {
            let mut marks = self.marks.borrow_mut();
            marks.push_back((self.end.get(), s));
            // Resizing a quiet shell produces no PTY bytes to age out old marks.
            if marks.len() > MAX_MARKS {
                self.last_lost_mark.set(marks.pop_front().map(|m| m.0 as i64).unwrap_or(-1));
                self.mark_base.set(self.mark_base.get() + 1);
            }
        }
        if let Some(m) = self.mirror.borrow_mut().as_mut() {
            m.resize(s);
        }
        if self.running()
            && let Some(fd) = self.master()
        {
            let _ = avs_chat::ptyio::resize(fd.as_raw_fd(), dimensions(s));
        }
        self.flush();
    }

    /// The hello. Runs without awaiting, so no pty bytes can land between the snapshot (or replay point) and the live stream.
    fn attach(&self, c: &Rc<Client>, offset: i64, build: &str) {
        self.flush();
        self.clients.borrow_mut().push(c.clone());
        self.last_client.set(store::now());
        self.position(c, offset, build);
        self.flush();
        for (_, ins) in self.inserts.borrow().iter() {
            c.put_json(ins); // the phone keeps those it already has (by id)
        }
        for req in self.sudo.borrow().iter() {
            c.put_json(&req.message()); // still waiting for a password: ask again
        }
        if let Some(code) = self.exit_code.get() {
            c.put_json(&json!({"t": "exit", "code": code}));
        }
    }

    fn detach(&self, c: &Rc<Client>) {
        self.clients.borrow_mut().retain(|x| !Rc::ptr_eq(x, c));
        c.close();
        self.last_client.set(store::now());
    }

    /// A tool call Claude Code just finished (`avs hook term`). An image it read becomes an insert: the phone finds the
    /// tool's line in its own terminal and draws the image under it, sized before it loads.
    fn event(&self, tool: &str, inp: &Value, cwd: &str) -> Option<Value> {
        let file = inp.get("file_path").and_then(Value::as_str).filter(|_| tool == "Read")?;
        let mut path = store::expand(file);
        if !path.is_absolute() {
            path = Path::new(if cwd.is_empty() { self.cwd.as_str() } else { cwd }).join(path);
        }
        let name = path.file_name()?.to_string_lossy().into_owned();
        let ext = store::split_suffix(&name).1.to_lowercase();
        if ![".png", ".jpg", ".jpeg", ".gif", ".webp"].contains(&ext.as_str()) || !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= IMAGE_MAX) {
            return None;
        }
        let (w, h) = image_size(&path).filter(|(w, h)| *w > 0 && *h > 0)?;
        let id = store::token_hex::<5>();
        let ins = json!({"t": "insert", "id": id, "kind": "image", "at": self.end.get(), "needle": anchor_texts(&name), "after": 0,
                         "w": w, "h": h, "name": name, "path": path.to_string_lossy()});
        {
            let mut inserts = self.inserts.borrow_mut();
            inserts.push((id, ins.clone()));
            while inserts.len() > 200 {
                inserts.remove(0);
            }
        }
        self.flush(); // the tool's lines go out before the insert that anchors on them
        self.broadcast(&ins);
        Some(ins)
    }

    /// Hang up, as closing a terminal window does; programs that ignore that (Claude Code does) get SIGTERM after 3 s
    /// and SIGKILL after 6 s.
    fn kill(&self) {
        if !self.running() || !self.child.running() {
            return;
        }
        let pid = self.child.pid;
        let child = self.child.clone();
        unsafe { libc::killpg(pid, libc::SIGHUP) };
        tokio::task::spawn_local(async move {
            for (wait, sig) in [(3, libc::SIGTERM), (3, libc::SIGKILL)] {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                if !child.running() {
                    return;
                }
                unsafe { libc::killpg(pid, sig) };
            }
        });
    }

    fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        self.flush_scheduled.set(false);
        self.pending.borrow_mut().clear();
        self.drained.notify_waiters();
        self.writable.notify_one();
        self.kill();
        self.fd.borrow_mut().take();
        self.mirror.borrow_mut().take();
        // Reader and child tasks may still own the session until the PTY exits.
        self.ring.take();
        self.start.set(self.end.get());
        self.marks.borrow_mut().clear();
    }
}

fn dimensions(s: Size) -> [u16; 4] {
    [s[1] as u16, s[0] as u16, (s[0] * s[2]).min(65535) as u16, (s[1] * s[3]).min(65535) as u16]
}

async fn pty_reader(s: Rc<Session>, fd: Rc<AsyncFd<OwnedFd>>) {
    let mut buf = vec![0u8; CHUNK];
    loop {
        let Ok(mut guard) = fd.readable().await else { break };
        if s.closed.get() {
            return;
        }
        let n = avs_chat::ptyio::read(fd.as_raw_fd(), &mut buf);
        if n == -(libc::EAGAIN as isize) {
            guard.clear_ready();
            continue;
        }
        if n <= 0 {
            break; // the program ended (EIO on the master) or the pty closed
        }
        s.append(&buf[..n as usize]);
    }
    // the end of the program's output
    s.flush();
}

async fn pty_writer(s: Rc<Session>) {
    loop {
        s.writable.notified().await;
        while !s.pending.borrow().is_empty() && !s.closed.get() {
            let Some(fd) = s.master() else { break };
            let Ok(mut guard) = fd.writable().await else { break };
            let chunk: Vec<u8> = s.pending.borrow().iter().take(CHUNK).copied().collect();
            match s.try_write(&chunk) {
                Some(0) => guard.clear_ready(),
                Some(n) => {
                    s.pending.borrow_mut().drain(..n);
                }
                None => {
                    s.pending.borrow_mut().clear();
                    s.fd.borrow_mut().take();
                    s.drained.notify_waiters();
                    return;
                }
            }
        }
        s.drained.notify_waiters();
        if s.closed.get() {
            return;
        }
    }
}

// ---- all sessions ------------------------------------------------------------------------------------------------------

pub struct Restore {
    pub id: String,
    pub resume_id: String,
    pub shared: bool,
    pub created: Option<f64>,
    pub history: Option<PathBuf>,
    pub base: u64,
}

pub struct Host {
    cfg: Config,
    sessions: RefCell<Vec<Rc<Session>>>,
    ghostty: Option<Rc<Ghostty>>,
    socket: RefCell<Option<PathBuf>>, // the askpass socket, once started
    real_sudo: Option<PathBuf>,
    started: Cell<bool>,
}

impl Host {
    pub fn new(cfg: &Config) -> Host {
        let ghostty = find_library(cfg).and_then(|p| Ghostty::load(&p)).map(Rc::new);
        Host { cfg: cfg.clone(), sessions: RefCell::default(), ghostty, socket: RefCell::default(), real_sudo: store::which("sudo"), started: Cell::new(false) }
    }

    fn terminal_cfg(&self) -> Map<String, Value> {
        self.cfg.section("terminal")
    }

    pub fn build(&self) -> String {
        self.ghostty.as_ref().map(|g| g.version.clone()).unwrap_or_default()
    }

    fn allowed_kinds(&self) -> Vec<&'static str> {
        let t = self.terminal_cfg();
        KINDS.iter().copied().filter(|k| t.get(*k).is_none_or(|v| store::truthy(Some(v)))).collect()
    }

    pub fn get(&self, sid: &str) -> Option<Rc<Session>> {
        self.sessions.borrow().iter().find(|s| s.id == sid).cloned()
    }

    fn running_count(&self) -> usize {
        self.sessions.borrow().iter().filter(|s| s.running()).count()
    }

    fn argv_for(&self, kind: &str) -> Result<Vec<String>, String> {
        let t = self.terminal_cfg();
        let name = |k: &str, d: &str| if self.cfg.str(k).is_empty() { d.to_string() } else { self.cfg.str(k).to_string() };
        match kind {
            "claude" => {
                let binary = store::which(&name("claude", "claude")).ok_or("Claude Code (claude) is not installed on the PC")?;
                let avs = std::env::current_exe().map_err(|e| e.to_string())?;
                let run = json!([{"type": "command", "command": format!("{} hook term", shell_quote(&avs.to_string_lossy())), "timeout": 5}]);
                // Read: images to draw inline; SessionStart: the conversation's id (it changes on /clear), to resume it later
                let hook = json!({"hooks": {"PostToolUse": [{"matcher": "Read", "hooks": run}], "SessionStart": [{"hooks": run}]}});
                Ok(vec![binary.to_string_lossy().into_owned(), "--settings".into(), avs_chat::transcript::py_dumps(&hook)])
            }
            "codex" => {
                let binary = store::which(&name("codex", "codex")).ok_or("Codex (codex) is not installed on the PC")?;
                Ok(vec![binary.to_string_lossy().into_owned(), "--no-alt-screen".into()]) // inline: finished output goes to scrollback
            }
            _ => {
                if let Some(shell) = t.get("shell").filter(|v| store::truthy(Some(v))) {
                    // a launch command of the person's own, e.g. ["fish", "-l", "--private"]
                    return Ok(match shell {
                        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect(),
                        other => shell_split(other.as_str().unwrap_or("")),
                    });
                }
                let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).or_else(|| store::which("bash").map(|p| p.to_string_lossy().into_owned())).unwrap_or_else(|| "/bin/sh".into());
                let mut argv = vec![shell.clone(), "-l".into()];
                if !store::truthy(t.get("greeting")) && Path::new(&shell).file_name().is_some_and(|n| n == "fish") {
                    // No welcome message (CachyOS's fish greeting is fastfetch: a screen of colour on a phone).
                    argv.extend(["-C".into(), "function fish_greeting; end".into()]);
                }
                Ok(argv)
            }
        }
    }

    fn askpass_env(&self) -> Vec<(OsString, OsString)> {
        let (Some(real), Some(sock)) = (&self.real_sudo, self.socket.borrow().clone()) else { return vec![] };
        let repo = store::repo_dir();
        let path = format!("{}:{}", repo.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let helper = repo.join("hooks/avs-askpass");
        vec![
            ("PATH".into(), path.into()),
            ("AVS_REAL_SUDO".into(), real.clone().into()),
            ("AVS_ASKPASS_SOCK".into(), sock.into()),
            ("AVS_ASKPASS_HELPER".into(), helper.into()),
        ]
    }

    pub fn create(&self, kind: &str, cwd: &str, size: [i64; 4], restore: Option<Restore>) -> Result<Rc<Session>, String> {
        if !self.allowed_kinds().contains(&kind) {
            return Err(format!("{kind} sessions are switched off in the AVS config"));
        }
        let max = self.terminal_cfg().get("max").and_then(Value::as_u64).unwrap_or(8) as usize;
        if self.running_count() >= max {
            return Err("Too many terminal sessions are running".into());
        }
        let d = if cwd.is_empty() {
            if self.cfg.str("claude_directory").is_empty() { store::home() } else { store::expand(self.cfg.str("claude_directory")) }
        } else {
            store::expand(cwd)
        };
        if !d.is_dir() {
            return Err(format!("No such folder: {}", d.display()));
        }
        let id = restore.as_ref().map(|r| r.id.clone()).unwrap_or_else(store::token_hex::<6>);
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err("Invalid terminal session ID".into());
        }
        if self.get(&id).is_some() {
            return Err("Terminal session already exists".into());
        }
        let mut argv = self.argv_for(kind)?;
        let mut resume_id = String::new();
        if kind == "claude" {
            // a session id of our own, so the conversation can be resumed after AVS restarts (--resume once it exists)
            let asked = restore.as_ref().map(|r| r.resume_id.clone()).unwrap_or_default();
            resume_id = if asked.is_empty() { super::cc::uuid4() } else { asked.clone() };
            if !asked.is_empty() && avs_chat::claude::transcript(&asked).is_some() {
                argv.extend(["--resume".into(), resume_id.clone()]);
            } else {
                argv.extend(["--session-id".into(), resume_id.clone()]);
            }
        }
        let size: Size = [size[0].clamp(2, 1000) as u32, size[1].clamp(1, 500) as u32, size[2].clamp(0, 1000) as u32, size[3].clamp(0, 1000) as u32];
        let mut env: Vec<(OsString, OsString)> = super::child::environment()
            .into_iter()
            .filter(|(k, _)| !["AVS_TOKEN", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "AVS_CODE", "AVS_CLAUDE_SESSION_ID"].iter().any(|x| k == x))
            .collect();
        let mut set = |k: &str, v: OsString| {
            env.retain(|(a, _)| a != k);
            env.push((k.into(), v));
        };
        for (k, v) in [("TERM", "xterm-256color"), ("COLORTERM", "truecolor"), ("TERM_PROGRAM", "avs-code")] {
            set(k, v.into());
        }
        set("AVS_TERM_SESSION", id.clone().into());
        if !store::truthy(self.terminal_cfg().get("greeting")) {
            set("AVS_TERM_QUIET", "1".into());
        }
        for (k, v) in self.askpass_env() {
            set(&k.to_string_lossy(), v); // sudo asks the phone
        }
        let base = restore.as_ref().map(|r| r.base).unwrap_or(0);
        let mut mirror = self.ghostty.clone().and_then(|g| Mirror::new(g, size));
        let mut ring = Ring::default();
        let (mut end, mut retained) = (base, 0);
        if let Some(path) = restore.as_ref().and_then(|r| r.history.as_deref()) {
            // Rebuild the screen and retained tail before starting a program.
            // Historical device queries must never send input to the new PTY.
            checkpoint_history(path, |block| {
                retained = ring.append(block, RING_BYTES);
                end += block.len() as u64;
                if let Some(m) = mirror.as_mut() {
                    let _ = m.write(block);
                }
            }).map_err(|e| e.to_string())?;
        }
        let start = end - retained as u64;
        let argv_os: Vec<OsString> = argv.iter().map(Into::into).collect();
        let cmd = avs_chat::process::build(&argv_os, Some(&d), &env).map_err(|e| e.to_string())?;
        let ws = dimensions(size);
        let win = libc::winsize { ws_row: ws[0], ws_col: ws[1], ws_xpixel: ws[2], ws_ypixel: ws[3] };
        let (pid, master, pidfd) = avs_chat::process::spawn_pty(cmd, &win).map_err(|e| format!("{e}"))?;
        let child = Child::adopt(pid, pidfd).map_err(|e| e.to_string())?;
        #[allow(deprecated)]
        let fd = Rc::new(AsyncFd::new(master).map_err(|e| e.to_string())?);
        let title = argv.first().and_then(|a| Path::new(a).file_name()).map(|n| n.to_string_lossy().split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_else(|| kind.to_string());
        let s = Rc::new(Session {
            id: id.clone(),
            kind: kind.into(),
            cwd: d.to_string_lossy().into_owned(),
            title,
            created: Cell::new(store::now()),
            ring: RefCell::new(ring),
            start: Cell::new(start),
            end: Cell::new(end),
            resume_id: RefCell::new(resume_id),
            saved_at_end: Cell::new(-1),
            marks: RefCell::new(if start == base { VecDeque::from([(base, size)]) } else { VecDeque::new() }),
            last_lost_mark: Cell::new(-1),
            mark_base: Cell::new(0),
            inserts: RefCell::default(),
            shared: Cell::new(false),
            sudo: RefCell::default(),
            size: Cell::new(size),
            clients: RefCell::default(),
            last_client: Cell::new(store::now()),
            exit_code: Cell::new(None),
            ended_at: Cell::new(0.),
            mirror: RefCell::new(mirror),
            build: self.build(),
            flush_scheduled: Cell::new(false),
            fd: RefCell::default(),
            child,
            pending: RefCell::default(),
            drained: Notify::new(),
            writable: Notify::new(),
            input_lock: tokio::sync::Mutex::new(()),
            restored: Cell::new(false),
            tui_for: RefCell::default(),
            closed: Cell::new(false),
        });
        *s.fd.borrow_mut() = Some(fd.clone());
        if let Some(r) = &restore {
            s.restored.set(true);
            s.shared.set(r.shared);
            if let Some(c) = r.created {
                s.created.set(c);
            }
        }
        tokio::task::spawn_local(pty_reader(s.clone(), fd));
        tokio::task::spawn_local(pty_writer(s.clone()));
        let s2 = s.clone();
        tokio::task::spawn_local(async move {
            let code = s2.child.wait().await;
            s2.exit_code.set(Some(code));
            s2.ended_at.set(store::now());
            s2.flush();
            s2.broadcast(&json!({"t": "exit", "code": code}));
        });
        self.sessions.borrow_mut().push(s.clone());
        Ok(s)
    }

    /// The person's shared shell: one shell in the home folder that the terminal button in every chat's header opens.
    fn shared(&self, size: [i64; 4]) -> Result<Rc<Session>, String> {
        if let Some(s) = self.sessions.borrow().iter().find(|s| s.shared.get() && s.running()) {
            return Ok(s.clone());
        }
        let s = self.create("shell", &store::home().to_string_lossy(), size, None)?;
        s.shared.set(true);
        Ok(s)
    }

    pub fn remove(&self, sid: &str) {
        let s = {
            let mut sessions = self.sessions.borrow_mut();
            let pos = sessions.iter().position(|s| s.id == sid);
            pos.map(|p| sessions.remove(p))
        };
        self.forget(sid);
        if let Some(s) = s {
            for c in s.clients.borrow().iter() {
                c.close();
            }
            s.close();
            drop(s);
            unsafe { libc::malloc_trim(0) }; // give the freed history back to the system
        }
    }

    fn listing(&self) -> Vec<Value> {
        let mut v: Vec<Value> = self.sessions.borrow().iter().map(|s| s.info()).collect();
        v.sort_by(|a, b| b["created"].as_i64().cmp(&a["created"].as_i64()));
        v
    }

    fn expire(&self, now: f64) {
        let due: Vec<String> = self
            .sessions
            .borrow()
            .iter()
            .filter(|s| {
                s.clients.borrow().is_empty()
                    && match s.exit_code.get() {
                        None => now - s.last_client.get() > IDLE_SECONDS,
                        Some(_) => now - s.ended_at.get().max(s.last_client.get()) > EXITED_KEEP,
                    }
            })
            .map(|s| s.id.clone())
            .collect();
        for sid in due {
            self.remove(&sid);
        }
    }

    fn state_dir(&self) -> PathBuf {
        if self.cfg.str("terminal_state").is_empty() {
            store::config_path().parent().map(|d| d.join("terms")).unwrap_or_else(|| "terms".into())
        } else {
            store::expand(self.cfg.str("terminal_state"))
        }
    }

    fn save(&self, s: &Session, force: bool) -> std::io::Result<()> {
        if !s.running() || s.mirror.borrow().is_none() || (s.end.get() as i64 == s.saved_at_end.get() && !force) {
            return Ok(());
        }
        let d = self.state_dir();
        std::fs::create_dir_all(&d)?;
        std::fs::set_permissions(&d, std::os::unix::fs::PermissionsExt::from_mode(0o700))?; // a terminal's contents are private
        let mut cwd = s.cwd.clone();
        if s.kind == "shell"
            && let Ok(c) = std::fs::read_link(format!("/proc/{}/cwd", s.child.pid))
        {
            cwd = c.to_string_lossy().into_owned();
        }
        let meta = json!({"id": s.id, "kind": s.kind, "cwd": cwd, "shared": s.shared.get(), "resume_id": *s.resume_id.borrow(),
                          "size": s.size.get(), "created": s.created.get(), "end": s.end.get(), "saved": store::now()});
        let mirror = s.mirror.borrow();
        let m = mirror.as_ref().expect("checked above");
        save_checkpoint(&d, &meta, |out| m.write_history(&mut WriteRef(out)))?;
        s.saved_at_end.set(s.end.get() as i64);
        Ok(())
    }

    pub fn save_all(&self, force: bool, stopping: bool) {
        let sessions: Vec<Rc<Session>> = self.sessions.borrow().clone();
        for s in sessions {
            if !s.running() {
                // its program ended: nothing to bring back. Not while AVS stops: systemd ends the whole service's
                // processes (shells too) at the same time, and those must come back
                if !stopping {
                    self.forget(&s.id);
                }
                continue;
            }
            if let Err(e) = self.save(&s, force) {
                eprintln!("avs: could not save terminal session {}: {e}", s.id);
            }
        }
    }

    fn forget(&self, sid: &str) {
        for ext in [".json", ".vt.gz"] {
            let _ = std::fs::remove_file(self.state_dir().join(format!("{sid}{ext}")));
        }
    }

    /// AVS is stopping: save every running session, then end them (their programs would end with AVS anyway).
    pub fn shutdown(&self, _app: &App) {
        self.save_all(true, true);
        let sessions: Vec<Rc<Session>> = self.sessions.borrow_mut().drain(..).collect();
        for s in sessions {
            for c in s.clients.borrow().iter() {
                c.close();
            }
            s.close();
        }
        if let Some(p) = self.socket.borrow_mut().take() {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Brings back the sessions saved before AVS last stopped.
    fn restore(&self) -> usize {
        let d = self.state_dir();
        let mut files: Vec<PathBuf> = std::fs::read_dir(&d).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json")).collect()).unwrap_or_default();
        files.sort();
        let mut n = 0;
        for f in files {
            let r = (|| -> Result<bool, String> {
                let meta: Value = serde_json::from_slice(&std::fs::read(&f).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                let id = meta["id"].as_str().ok_or("no id")?.to_string();
                let kind = meta["kind"].as_str().unwrap_or("").to_string();
                if self.get(&id).is_some() || !self.allowed_kinds().contains(&kind.as_str()) {
                    return Ok(false);
                }
                if f.file_stem().is_none_or(|s| s != id.as_str()) {
                    return Err("Terminal checkpoint ID mismatch".into());
                }
                let size: Vec<i64> = meta["size"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
                let size = [size.first().copied().unwrap_or(80), size.get(1).copied().unwrap_or(24), size.get(2).copied().unwrap_or(0), size.get(3).copied().unwrap_or(0)];
                let cwd = meta["cwd"].as_str().filter(|c| Path::new(c).is_dir()).unwrap_or("").to_string();
                self.create(&kind, &cwd, size, Some(Restore {
                    id: id.clone(),
                    resume_id: meta["resume_id"].as_str().unwrap_or("").to_string(),
                    shared: store::truthy(meta.get("shared")),
                    created: meta["created"].as_f64(),
                    history: Some(d.join(format!("{id}.vt.gz"))),
                    base: meta["end"].as_u64().unwrap_or(0) + (1 << 20),
                }))?;
                Ok(true)
            })();
            match r {
                Ok(true) => n += 1,
                Ok(false) => {}
                Err(e) => eprintln!("avs: could not restore terminal session from {}: {e}", f.file_name().unwrap_or_default().to_string_lossy()),
            }
        }
        n
    }

    /// End the terminal a chat was moved into for a slash command (the next chat message takes the chat back).
    pub fn close_tui(&self, _app: &App, sid: &str) {
        let ids: Vec<String> = self.sessions.borrow().iter().filter(|t| t.kind == "claude" && *t.resume_id.borrow() == sid && *t.tui_for.borrow() == sid).map(|t| t.id.clone()).collect();
        for id in ids {
            self.remove(&id);
        }
    }

    pub fn claude_running(&self, sid: &str) -> bool {
        self.sessions.borrow().iter().any(|t| t.kind == "claude" && *t.resume_id.borrow() == sid && t.running())
    }

    pub async fn tui(&self, app: &Shared, sid: &str, command: &str, cwd: &str, size: [i64; 4]) -> Resp {
        start_askpass(app).await;
        let existing = self.sessions.borrow().iter().find(|t| !sid.is_empty() && *t.tui_for.borrow() == sid && t.running()).cloned();
        if let Some(t) = existing {
            // one interface per chat: reuse it if it is still running
            t.input(format!("{command}\r").as_bytes());
            return json(t.info());
        }
        let restore = (!sid.is_empty()).then(|| Restore { id: store::token_hex::<6>(), resume_id: sid.to_string(), shared: false, created: None, history: None, base: 0 });
        let t = match self.create("claude", cwd, size, restore) {
            Ok(t) => t,
            Err(e) => return error(400, &e),
        };
        t.restored.set(false);
        *t.tui_for.borrow_mut() = sid.to_string();
        let (t2, line) = (t.clone(), format!("{command}\r"));
        tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(3500)).await; // once the interface is up
            t2.input(line.as_bytes());
        });
        json(t.info())
    }
}

struct WriteRef<'a>(&'a mut dyn Write);
impl Write for WriteRef<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}


fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// shlex.split for a configured shell command: whitespace, quotes and backslashes.
fn shell_split(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut any = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                any = true;
                for d in chars.by_ref() {
                    if d == '\'' {
                        break;
                    }
                    cur.push(d);
                }
            }
            '"' => {
                any = true;
                while let Some(d) = chars.next() {
                    match d {
                        '"' => break,
                        '\\' => {
                            if let Some(e) = chars.next() {
                                cur.push(e);
                            }
                        }
                        _ => cur.push(d),
                    }
                }
            }
            '\\' => {
                if let Some(e) = chars.next() {
                    cur.push(e);
                    any = true;
                }
            }
            c if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ---- sudo asks the phone -------------------------------------------------------------------------------------------------
// Each session's PATH starts with bin, whose `sudo` runs the real sudo with -A and SUDO_ASKPASS=hooks/avs-askpass.
// The helper connects to this server's private Unix socket (a 0700 folder, peer uid checked), sends {sid, prompt, command}
// and waits. The phone answers once over direct pinned TLS or the sealed channel; the password goes from that message
// straight to the waiting helper: never into the pty, the ring, snapshots, logs or notifications.

fn socket_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("/tmp/avs-{}", unsafe { libc::getuid() })));
    base.join("avs").join(format!("askpass-{}.sock", std::process::id()))
}

async fn start_askpass(app: &Shared) {
    if app.terms.socket.borrow().is_some() {
        return;
    }
    let path = socket_path();
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() || std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700)).is_err() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(dir) {
        for old in rd.flatten() {
            // left by an AVS that was killed
            let name = old.file_name().to_string_lossy().into_owned();
            if let Some(pid) = name.strip_prefix("askpass-").and_then(|n| n.strip_suffix(".sock")).and_then(|p| p.parse::<u32>().ok())
                && (pid == std::process::id() || !Path::new(&format!("/proc/{pid}")).exists())
            {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    let Ok(listener) = tokio::net::UnixListener::bind(&path) else { return };
    let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
    *app.terms.socket.borrow_mut() = Some(path);
    let app = app.clone();
    tokio::task::spawn_local(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::task::spawn_local(helper(app.clone(), stream));
        }
    });
}

async fn helper(app: Shared, stream: tokio::net::UnixStream) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    if stream.peer_cred().map(|c| c.uid()).ok() != Some(unsafe { libc::getuid() }) {
        return;
    }
    let (r, mut w) = stream.into_split();
    let mut r = tokio::io::BufReader::new(r);
    let mut line = String::new();
    if tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut line)).await.map_or(true, |x| x.is_err()) {
        return;
    }
    let ask: Value = serde_json::from_str(if line.trim().is_empty() { "{}" } else { &line }).unwrap_or(json!({}));
    let s = match app.terms.get(&super::codex::text(ask.as_object().unwrap_or(&Map::new()), "sid")) {
        Some(s) if s.running() => s,
        _ => return,
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let req = Rc::new(SudoReq {
        id: store::token_urlsafe::<12>(),
        prompt: store::chars(ask["prompt"].as_str().unwrap_or(""), 200),
        command: store::chars(ask["command"].as_str().unwrap_or(""), 500),
        created: store::now(),
        answer: RefCell::new(Some(tx)),
    });
    s.sudo.borrow_mut().push(req.clone());
    s.broadcast(&req.message());
    if s.clients.borrow().is_empty() {
        app.notify("Sudo password needed", "A terminal on your PC is waiting for your password.");
    }
    let mut probe = [0u8; 1];
    let gone = r.read(&mut probe); // EOF: sudo was interrupted, the helper is gone
    let answer = tokio::select! {
        a = rx => a.ok().flatten(),
        _ = gone => None,
        _ = tokio::time::sleep(Duration::from_secs_f64((req.created + EXPIRES - store::now()).max(1.))) => None,
    };
    let reply = match answer {
        Some(pw) => format!("{}\n", json!({"password": pw})),
        None => "{\"cancel\": true}\n".to_string(),
    };
    let _ = w.write_all(reply.as_bytes()).await;
    s.sudo.borrow_mut().retain(|x| x.id != req.id);
    s.broadcast(&json!({"t": "sudo-done", "id": req.id}));
}

/// The phone's single reply to one live request of this session; "" when taken, else why not.
fn askpass_answer(s: &Session, rid: &str, password: Option<String>) -> String {
    let req = {
        let mut sudo = s.sudo.borrow_mut();
        let pos = sudo.iter().position(|r| r.id == rid && r.answer.borrow().is_some());
        pos.map(|p| sudo.remove(p)) // single use: a duplicate or late reply finds nothing
    };
    let Some(req) = req else { return "This request is no longer waiting.".into() };
    if let Some(tx) = req.answer.borrow_mut().take() {
        let _ = tx.send(password);
    }
    String::new()
}

// ---- start and stop --------------------------------------------------------------------------------------------------------

/// Bring back the terminal sessions saved when AVS last stopped, and keep saving and expiring them.
pub async fn start(app: &Shared) {
    let host = &app.terms;
    if host.started.replace(true) {
        return;
    }
    if host.terminal_cfg().get("restore").is_none_or(|v| store::truthy(Some(v))) {
        start_askpass(app).await;
        host.restore();
    }
    let app = app.clone();
    tokio::task::spawn_local(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            app.terms.save_all(false, false); // what changed since the last pass, for a restart (or a crash)
            app.terms.expire(store::now());
        }
    });
}

// ---- routes -----------------------------------------------------------------------------------------------------------------

fn num(b: &Map<String, Value>, k: &str, d: i64) -> Result<i64, String> {
    match b.get(k) {
        None => Ok(d),
        Some(v) => v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).ok_or_else(|| format!("invalid literal for int(): {v}")),
    }
}

fn sizes(b: &Map<String, Value>) -> Result<[i64; 4], String> {
    Ok([num(b, "cols", 80)?, num(b, "rows", 24)?, num(b, "cw", 0)?, num(b, "ch", 0)?])
}

pub async fn route(app: &Shared, req: &mut Req, seg: &[&str], m: &Method) -> Resp {
    let host = &app.terms;
    let get = m == Method::GET || m == Method::HEAD;
    let post = m == Method::POST;
    match seg {
        [] if get => json(json!({"build": host.build(), "kinds": host.allowed_kinds(), "sessions": host.listing(),
                                 "directory": if app.cfg.borrow().str("claude_directory").is_empty() { store::home().to_string_lossy().into_owned() } else { app.cfg.borrow().str("claude_directory").to_string() }})),
        ["new"] if post => {
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            start_askpass(app).await;
            let kind = match b.get("kind") {
                None => "claude".to_string(),
                Some(v) => v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
            };
            let cwd = super::codex::text(&b, "cwd");
            match sizes(&b).and_then(|s| host.create(&kind, &cwd, s, None)) {
                Ok(s) => json(s.info()),
                Err(e) => error(400, &e),
            }
        }
        ["shared"] if post => {
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            start_askpass(app).await;
            match sizes(&b).and_then(|s| host.shared(s)) {
                Ok(s) => json(s.info()),
                Err(e) => error(400, &e),
            }
        }
        [sid, "kill"] if post => match host.get(sid) {
            Some(s) => {
                s.kill();
                json(s.info())
            }
            None => error(404, "Not Found"),
        },
        [sid, "event"] if post => {
            let Some(s) = host.get(sid) else { return error(404, "Not Found") };
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            let session_id = super::codex::text(&b, "session_id");
            if s.kind == "claude" && avs_chat::claude::is_sid(&session_id) {
                *s.resume_id.borrow_mut() = session_id; // the conversation now (after /clear it is a new one): resumed after a restart
            }
            let inp = b.get("input").filter(|v| v.is_object()).cloned().unwrap_or(json!({}));
            let ins = s.event(&super::codex::text(&b, "tool"), &inp, &super::codex::text(&b, "cwd"));
            json(json!({"insert": ins.map(|i| i["id"].clone())}))
        }
        [sid, "image", iid] if get => {
            let path = host.get(sid).and_then(|s| s.inserts.borrow().iter().find(|(i, _)| i == iid).map(|(_, v)| v["path"].as_str().unwrap_or("").to_string()));
            match path {
                Some(p) => http::file(Path::new(&p), req.header("range"), None, None).await,
                None => error(404, "Not Found"),
            }
        }
        [sid, "close"] if post => {
            host.remove(sid);
            http::ok()
        }
        _ => error(404, "Not Found"),
    }
}

/// One phone's view of one terminal: the hello first, then pty bytes out and keys in.
pub fn socket(app: &Shared, req: &mut Req, sid: &str) -> Resp {
    let Some(s) = app.terms.get(sid) else { return error(403, "") };
    let secure = req.secure;
    let sid = sid.to_string();
    http::upgrade(req, move |ws| async move {
        let c = Client::new();
        let (tx, mut rx) = ws.split();
        let channel: Rc<RefCell<Option<Channel>>> = Rc::default();
        let mut sender: Option<tokio::task::JoinHandle<()>> = None;
        let start_sender = |tx: futures_util::stream::SplitSink<http::Ws, Message>, c: Rc<Client>, channel: Rc<RefCell<Option<Channel>>>| {
            tokio::task::spawn_local(async move {
                let mut tx = tx;
                let mut timed_out = false;
                while let Some(m) = c.get().await {
                    let msg = if m.first() == Some(&b'{') {
                        let mut v: Value = serde_json::from_slice(&m).unwrap_or(Value::Null);
                        if v["t"] == "sudo"
                            && let Some(ch) = channel.borrow().as_ref()
                        {
                            v = ch.prompt(&v);
                        }
                        Message::text(v.to_string())
                    } else {
                        Message::binary(m)
                    };
                    match tokio::time::timeout(SEND_TIMEOUT, tx.send(msg)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => break,
                        Err(_) => {
                            timed_out = true;
                            break;
                        }
                    }
                }
                if timed_out {
                    c.close();
                    c.overflow.set(true);
                }
                let code: u16 = if c.overflow.get() { 1013 } else { 4410 };
                let _ = tokio::time::timeout(Duration::from_secs(5), tx.send(Message::Close(Some(CloseFrame { code: code.into(), reason: "".into() })))).await;
            })
        };
        let mut tx_slot = Some(tx);
        while let Some(Ok(msg)) = rx.next().await {
            match msg {
                Message::Binary(b) => {
                    if s.send_input(&b).await.is_err() {
                        break;
                    }
                }
                Message::Text(t) => {
                    let Ok(Value::Object(j)) = serde_json::from_str::<Value>(&t) else { continue };
                    let kind = j.get("t").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "hello" if sender.is_none() => {
                            if j.contains_key("cols") && j.contains_key("rows") {
                                // resize first, so the replay ends at the phone's size
                                if let Ok(sz) = sizes(&j) {
                                    s.resize(sz[0], sz[1], sz[2], sz[3]);
                                }
                            }
                            let mut welcome = json!({"t": "welcome", "session": s.info(), "build": s.build});
                            if j.contains_key("sudoKey") {
                                // A failed handshake must never turn into a plaintext password path.
                                if let Ok(ch) = Channel::new(&sid, &j["sudoKey"]) {
                                    welcome["sudoChannel"] = ch.welcome.clone();
                                    *channel.borrow_mut() = Some(ch);
                                }
                            }
                            let Some(mut tx) = tx_slot.take() else { break };
                            if tx.send(Message::text(welcome.to_string())).await.is_err() {
                                break;
                            }
                            let offset = num(&j, "offset", -1).unwrap_or(-1);
                            s.attach(&c, offset, &super::codex::text(&j, "build"));
                            sender = Some(start_sender(tx, c.clone(), channel.clone()));
                        }
                        "resize" => {
                            if let Ok(sz) = sizes(&j) {
                                s.resize(sz[0], sz[1], sz[2], sz[3]);
                            }
                        }
                        "input" => {
                            if let Some(text) = j.get("text").and_then(Value::as_str)
                                && s.send_input(text.as_bytes()).await.is_err()
                            {
                                break;
                            }
                        }
                        "ping" => c.put_json(&json!({"t": "pong", "at": j.get("at").cloned().unwrap_or(Value::Null)})),
                        "sudo-reply" => {
                            let rid = super::codex::text(&j, "id");
                            let why = if store::truthy(j.get("cancel")) {
                                askpass_answer(&s, &rid, None)
                            } else {
                                let waiting = s.sudo.borrow().iter().any(|r| r.id == rid);
                                let pw = match channel.borrow().as_ref() {
                                    Some(ch) if waiting => ch.password(&rid, j.get("sealed").unwrap_or(&Value::Null)).ok(),
                                    Some(_) => None,
                                    None if secure => j.get("password").and_then(Value::as_str).map(str::to_string), // direct TLS to AVS
                                    None => None,
                                };
                                match pw {
                                    None => "An encrypted connection to the paired PC is required.".to_string(),
                                    Some(pw) if pw.chars().count() > 1024 || pw.contains(['\r', '\n', '\0']) => "That password cannot be sent.".to_string(),
                                    Some(pw) => askpass_answer(&s, &rid, Some(pw)),
                                }
                            };
                            c.put_json(&json!({"t": "sudo-result", "id": rid, "ok": why.is_empty(), "message": why}));
                        }
                        _ => {}
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        s.detach(&c);
        if let Some(h) = sender {
            let _ = tokio::time::timeout(Duration::from_secs(6), h).await;
        }
    })
}


#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[test]
    fn bounded_replay_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.gz");
        let mut gz = flate2::write::GzEncoder::new(std::fs::File::create(&path).unwrap(), flate2::Compression::fast());
        let mut expected = vec![b'x'; RING_BYTES + CHUNK + 3];
        expected.extend_from_slice(b"\r\nlast");
        gz.write_all(&expected).unwrap();
        gz.write_all(&vec![b'\n'; CHUNK * 3]).unwrap();
        gz.finish().unwrap();
        expected.extend_from_slice(NOTE);
        let mut seen = 0;
        checkpoint_history(&path, |part| {
            assert!(part.len() <= CHUNK);
            assert_eq!(part, &expected[seen..seen + part.len()]);
            seen += part.len();
        }).unwrap();
        assert_eq!(seen, expected.len());
        let len = path.metadata().unwrap().len();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 4).unwrap();
        assert!(checkpoint_history(&path, |_| panic!("replayed corrupt checkpoint")).is_err());
    }
}
