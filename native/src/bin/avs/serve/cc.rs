//! Claude Code on this PC, for the AVS Code app.
//!
//! Each open chat is one `claude` process in stream-json mode, started with --permission-prompt-tool stdio so that
//! whatever Claude Code would ask a person comes to us as a control request, held as an "ask" until the phone answers.
//!
//! History is read from Claude Code's own transcripts (~/.claude/projects/*/<session>.jsonl, append-only). Every
//! displayable entry is keyed by its line number, so the phone keeps what it has and asks only for lines after the last
//! one it holds; while a chat runs, new lines are pushed as they are written, plus text deltas for the reply in progress.
use super::child::{Child, Lines, Subs};
use super::http::{self, Req, Resp, error, json};
use super::{Shared, files, procs};
use avs_chat::claude::{self as transcripts_fs, transcript};
use avs_chat::store::{self, Config};
use futures_util::StreamExt;
use hyper::Method;
use serde_json::{Map, Value, json};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, Read, Seek};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

const MODES: [&str; 5] = ["auto", "default", "acceptEdits", "plan", "bypassPermissions"];
pub const DEFAULT_MODE: &str = "bypassPermissions"; // the user's choice (2026-12-09); questions from Claude still reach the phone
const EFFORTS: [&str; 6] = ["", "low", "medium", "high", "xhigh", "max"];

fn models() -> Value {
    json!([["", "Default"], ["opus", "Opus"], ["sonnet", "Sonnet"], ["haiku", "Haiku"], ["fable", "Fable"]])
}

fn mode_or_default(mode: &str) -> String {
    if MODES.contains(&mode) { mode.to_string() } else { DEFAULT_MODE.to_string() }
}

fn clip(s: &str, n: usize) -> String {
    avs_chat::transcript::clip_value(&json!(s), n)
}

// ---- transcripts ----------------------------------------------------------------------------------------------------------

/// Reads transcripts incrementally: where each file's last read ended, so a delta never re-reads the whole file.
#[derive(Default)]
pub struct Transcripts {
    pos: HashMap<PathBuf, (u64, u64, u64)>, // path -> (inode, complete lines read, byte offset after them)
    meta: HashMap<PathBuf, (f64, u64, Value)>,
}

impl Transcripts {
    pub fn items(&mut self, sid: &str, after: u64) -> Value {
        let Some(p) = transcript(sid) else { return json!({"items": [], "last": 0, "missing": true}) };
        let Ok(st) = std::fs::metadata(&p) else { return json!({"items": [], "last": 0, "missing": true}) };
        let (ino, mut lines, mut off) = self.pos.get(&p).copied().unwrap_or((st.ino(), 0, 0));
        let replaced = ino != st.ino() || off > st.size(); // a different file now, or a shorter one: lines were renumbered
        if replaced || after < lines {
            lines = 0;
            off = 0;
        }
        let mut out = vec![];
        if let Ok(f) = std::fs::File::open(&p) {
            let mut f = std::io::BufReader::with_capacity(1 << 16, f);
            if f.seek(std::io::SeekFrom::Start(off)).is_ok() {
                // Stop at this snapshot even if Claude keeps appending. Retry an unfinished line next time.
                let mut limited = f.take(st.size() - off);
                let mut raw = Vec::new();
                loop {
                    raw.clear();
                    let Ok(n) = limited.read_until(b'\n', &mut raw) else { break };
                    if n == 0 || raw.last() != Some(&b'\n') {
                        break;
                    }
                    if lines >= after {
                        out.extend(avs_chat::transcript::items(&raw[..raw.len() - 1], lines));
                    }
                    off += n as u64;
                    lines += 1;
                }
            }
        }
        self.pos.insert(p, (st.ino(), lines, off));
        let mut r = json!({"items": out, "last": lines, "file": st.ino().to_string()}); // the phone reloads when the file is a different one
        if replaced {
            r["replaced"] = json!(true);
        }
        r
    }

    pub fn info(&mut self, p: &Path) -> Option<Value> {
        let st = std::fs::metadata(p).ok()?;
        let mtime = st.modified().map(store::secs).unwrap_or(0.);
        if let Some((m, s, v)) = self.meta.get(p)
            && *m == mtime
            && *s == st.size()
        {
            return Some(v.clone());
        }
        let (mut title, mut ai, mut first, mut cwd, mut n) = (String::new(), String::new(), String::new(), String::new(), 0u64);
        let f = std::io::BufReader::new(std::fs::File::open(p).ok()?);
        for raw in f.split(b'\n') {
            let Ok(raw) = raw else { break };
            n += 1;
            let has = |s: &[u8]| raw.windows(s.len()).any(|w| w == s);
            if !has(b"\"custom-title\"") && !has(b"\"ai-title\"") && !has(b"\"summary\"") && !first.is_empty() && !cwd.is_empty() {
                continue;
            }
            let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw) else { continue };
            let s = |k: &str| m.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
            let t = s("type").unwrap_or_default();
            if t == "custom-title" {
                title = s("customTitle").unwrap_or(title);
            } else if t == "ai-title" || t == "summary" {
                ai = s("aiTitle").or_else(|| s("summary")).unwrap_or(ai);
            }
            if cwd.is_empty()
                && let Some(c) = s("cwd")
            {
                cwd = c;
            }
            if first.is_empty() && t == "user" && !store::truthy(m.get("isMeta")) && !store::truthy(m.get("isSidechain")) {
                let c = m.get("message").and_then(|x| x.get("content"));
                let text = match c {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(a)) => a.iter().find(|b| b["type"] == "text").and_then(|b| b["text"].as_str()).unwrap_or("").to_string(),
                    _ => String::new(),
                };
                if !text.is_empty() && !text.starts_with('<') {
                    first = store::chars(text.trim().lines().next().unwrap_or(""), 120);
                }
            }
        }
        let title = [title, ai, first].into_iter().find(|t| !t.is_empty()).unwrap_or_else(|| "(no messages)".into());
        let id = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let info = json!({"id": id, "title": title, "cwd": cwd, "updated": mtime, "lines": n});
        self.meta.insert(p.to_path_buf(), (mtime, st.size(), info.clone()));
        Some(info)
    }

    /// The chats AVS Code lists, newest first: those updated in the last `keep_days`, or, when that is less, the
    /// `keep_hours` before the newest one. Older transcripts stay on the PC; they are only left out here.
    pub fn sessions(&mut self, limit: usize, keep_days: f64, keep_hours: f64) -> Vec<Value> {
        let mut files: Vec<(f64, PathBuf)> = vec![];
        if let Ok(dirs) = std::fs::read_dir(transcripts_fs::projects()) {
            for d in dirs.flatten() {
                let Ok(rd) = std::fs::read_dir(d.path()) else { continue };
                for e in rd.flatten() {
                    let p = e.path();
                    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    if p.extension().is_some_and(|x| x == "jsonl") && transcripts_fs::is_sid(&stem)
                        && let Ok(m) = std::fs::metadata(&p)
                    {
                        files.push((m.modified().map(store::secs).unwrap_or(0.), p));
                    }
                }
            }
        }
        files.sort_by(|a, b| b.0.total_cmp(&a.0));
        files.truncate(limit);
        if let Some((newest, _)) = files.first() {
            let cutoff = avs_chat::cutoff(store::now(), *newest, keep_days, keep_hours);
            files.retain(|(m, _)| *m >= cutoff);
        }
        files.iter().filter_map(|(_, p)| self.info(p)).filter(|i| i["title"] != "(no messages)").collect()
    }
}

/// The bytes and type of an image in a transcript: content block `block` of line `line`, or item `sub` inside that block
/// when it is a tool result (an image Claude read).
pub fn image_of(sid: &str, line: u64, block: usize, sub: i64) -> Option<(Vec<u8>, String)> {
    use base64::Engine;
    let p = transcript(sid)?;
    let f = std::io::BufReader::new(std::fs::File::open(p).ok()?);
    let raw = f.split(b'\n').nth(line as usize)?.ok()?;
    let m: Value = serde_json::from_slice(&raw).ok()?;
    let content = if m["type"] == "attachment" { &m["attachment"]["prompt"] } else { &m["message"]["content"] };
    let mut b = content.get(block)?;
    if sub >= 0 {
        b = b.get("content")?.get(sub as usize)?;
    }
    let src = b.get("source").filter(|_| b["type"] == "image")?;
    if src["type"] != "base64" {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD.decode(src["data"].as_str()?).ok()?;
    let media = src.get("media_type").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("image/png");
    Some((data, media.to_string()))
}

fn commands_file() -> PathBuf {
    store::home().join(".cache/avs/claude-commands.json")
}

fn load_commands() -> Vec<String> {
    std::fs::read(commands_file()).ok().and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok()).map(|v| v.into_iter().filter_map(|c| c.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn save_commands(names: &[String]) {
    let p = commands_file();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, serde_json::to_vec(names).unwrap_or_default());
}

// ---- running chats ----------------------------------------------------------------------------------------------------------

/// One `claude` process for one session.
pub struct Chat {
    sid: RefCell<String>,
    cwd: String,
    resume: Cell<bool>,
    model: RefCell<String>,
    mode: RefCell<String>,
    effort: RefCell<String>,
    proc: RefCell<Option<Rc<Child>>>,
    generation: Cell<u64>,
    busy: Cell<bool>,
    compaction: RefCell<Option<oneshot::Sender<bool>>>,
    compacting: Cell<bool>,
    pending: RefCell<HashMap<String, oneshot::Sender<Result<Value, String>>>>,
    counter: Cell<u64>,
    cost: Cell<f64>,
    context: Cell<Option<u64>>,
    lock: tokio::sync::Mutex<()>, // one start at a time: two quick sends must not start two writers
    was: RefCell<Vec<String>>,    // earlier session ids of this process (before a /clear)
}

impl Chat {
    pub fn sid(&self) -> String {
        self.sid.borrow().clone()
    }

    pub fn running(&self) -> bool {
        self.proc.borrow().as_ref().is_some_and(|p| p.running())
    }

    pub fn busy(&self) -> bool {
        self.busy.get()
    }

    pub fn pid(&self) -> Option<u32> {
        self.proc.borrow().as_ref().filter(|p| p.running()).map(|p| p.pid as u32)
    }

    pub fn state(&self) -> Value {
        json!({"sid": self.sid(), "busy": self.busy.get(), "running": self.running(), "model": *self.model.borrow(),
               "mode": *self.mode.borrow(), "effort": *self.effort.borrow(), "cwd": self.cwd,
               "cost": (self.cost.get() * 1e4).round() / 1e4, "was": *self.was.borrow()})
    }

    fn fail_pending(&self, reason: &str) {
        for (_, tx) in self.pending.borrow_mut().drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    }

    async fn write(&self, m: &Value) -> Result<(), String> {
        let proc = self.proc.borrow().clone().ok_or("Claude Code is not running")?;
        let mut line = serde_json::to_vec(m).unwrap_or_default();
        line.push(b'\n');
        proc.write(&line).await.map_err(|e| e.to_string())
    }

    async fn control(&self, request: Value, timeout: u64) -> Result<Value, String> {
        self.counter.set(self.counter.get() + 1);
        let rid = format!("avs_{}_{}", self.counter.get(), store::token_hex::<3>());
        let (tx, rx) = oneshot::channel();
        self.pending.borrow_mut().insert(rid.clone(), tx);
        let msg = json!({"type": "control_request", "request_id": rid, "request": request});
        if let Err(e) = self.write(&msg).await {
            self.pending.borrow_mut().remove(&rid);
            return Err(e);
        }
        let r = tokio::time::timeout(Duration::from_secs(timeout), rx).await;
        self.pending.borrow_mut().remove(&rid);
        match r {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => Err("Claude Code stopped".into()),
            Err(_) => Err(String::new()),
        }
    }

    async fn stop_proc(&self) {
        let proc = self.proc.borrow().clone();
        if let Some(p) = proc {
            p.stop(Duration::from_secs(5)).await;
        }
    }
}

pub struct Hub {
    name: String,
    pub chats: RefCell<Vec<Rc<Chat>>>,
    asks: RefCell<Vec<(String, Rc<Chat>, Value)>>, // request id, chat, request: what Claude Code would ask a person
    pub subs: Subs,
    pub transcripts: Arc<Mutex<Transcripts>>,
    sent: RefCell<HashMap<String, u64>>, // session -> transcript lines already pushed
    commands: RefCell<Vec<String>>,      // the last list Claude Code reported, kept across restarts
    pub inject_lock: tokio::sync::Mutex<()>, // one typed message at a time
    usage: RefCell<Option<(f64, Value)>>,
}

impl Hub {
    pub fn new(cfg: &Config) -> Hub {
        let name = if cfg.str("claude").is_empty() { "claude".to_string() } else { cfg.str("claude").to_string() };
        Hub {
            name,
            chats: RefCell::default(),
            asks: RefCell::default(),
            subs: Subs::default(),
            transcripts: Arc::default(),
            sent: RefCell::default(),
            commands: RefCell::new(load_commands()),
            inject_lock: tokio::sync::Mutex::new(()),
            usage: RefCell::default(),
        }
    }

    pub fn binary(&self) -> Option<PathBuf> {
        store::which(&self.name)
    }

    pub fn fan(&self, v: &Value) {
        self.subs.broadcast(v);
    }

    pub fn get(&self, sid: &str) -> Option<Rc<Chat>> {
        self.chats.borrow().iter().find(|c| *c.sid.borrow() == sid).cloned()
    }

    fn remove(&self, sid: &str) {
        self.chats.borrow_mut().retain(|c| *c.sid.borrow() != sid);
    }

    fn has_ask(&self, chat: &Rc<Chat>) -> bool {
        self.asks.borrow().iter().any(|(_, c, _)| Rc::ptr_eq(c, chat))
    }

    pub async fn transcripts<T: Send + 'static>(&self, f: impl FnOnce(&mut Transcripts) -> T + Send + 'static) -> T {
        let t = self.transcripts.clone();
        tokio::task::spawn_blocking(move || f(&mut t.lock().unwrap_or_else(|e| e.into_inner()))).await.expect("transcript task")
    }

    fn ask_message(rid: &str, chat: &Chat, r: &Value) -> Value {
        let s = |k: &str| r.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or("").to_string();
        let reason = if s("decision_reason").is_empty() { s("description") } else { s("decision_reason") };
        json!({"t": "ask", "id": rid, "sid": chat.sid(), "tool": s("tool_name"), "title": s("title"), "reason": reason,
               "input": r.get("input").filter(|v| store::truthy(Some(v))).cloned().unwrap_or(json!({})),
               "always": store::truthy(r.get("permission_suggestions")), "question": r["tool_name"] == "AskUserQuestion"})
    }

    pub fn hello(&self, extra: Vec<Value>) -> Vec<Value> {
        let asks = self.asks.borrow();
        let mut out = vec![json!({"t": "hello", "waiting": asks.iter().map(|(_, c, _)| c.sid()).collect::<Vec<_>>(),
            "chats": self.chats.borrow().iter().map(|c| c.state()).collect::<Vec<_>>(), "models": models(), "modes": MODES,
            "efforts": EFFORTS, "commands": *self.commands.borrow()})];
        out.extend(asks.iter().map(|(rid, c, r)| Self::ask_message(rid, c, r)));
        out.extend(extra);
        out
    }

    fn add_ask(&self, app: &Shared, chat: &Rc<Chat>, rid: &str, request: Value) {
        let msg = Self::ask_message(rid, chat, &request);
        self.asks.borrow_mut().push((rid.to_string(), chat.clone(), request.clone()));
        self.fan(&msg);
        if self.subs.is_empty() {
            let tool = request["tool_name"].as_str().unwrap_or("");
            app.notify("Claude Code asks you", &if tool == "AskUserQuestion" { "A question".to_string() } else { format!("Allow {tool}?") });
        }
    }

    fn resolve(&self, rid: &str) {
        let had = {
            let mut asks = self.asks.borrow_mut();
            let n = asks.len();
            asks.retain(|(r, _, _)| r != rid);
            asks.len() != n
        };
        if had {
            self.fan(&json!({"t": "resolved", "id": rid}));
        }
    }

    fn drop_asks(&self, chat: &Rc<Chat>) {
        let ids: Vec<String> = self.asks.borrow().iter().filter(|(_, c, _)| Rc::ptr_eq(c, chat)).map(|(r, _, _)| r.clone()).collect();
        for rid in ids {
            self.resolve(&rid);
        }
    }

    /// The process went on in a new session (/clear starts one): the chat follows it, and the phone switches over.
    fn moved(&self, chat: &Rc<Chat>, new: &str) {
        let old = chat.sid();
        self.remove(&old);
        self.remove(new);
        self.chats.borrow_mut().push(chat.clone());
        chat.was.borrow_mut().push(old.clone());
        *chat.sid.borrow_mut() = new.to_string();
        chat.resume.set(true); // a restart resumes the new session, not the cleared one
        self.sent.borrow_mut().insert(new.to_string(), 0); // the new transcript is pushed from its first line
        let mut st = chat.state();
        st["t"] = json!("state");
        st["sid"] = json!(old);
        st["running"] = json!(false);
        st["busy"] = json!(false);
        st["was"] = json!([]);
        self.fan(&st);
        let mut mv = chat.state();
        mv["t"] = json!("moved");
        mv["from"] = json!(old);
        self.fan(&mv);
    }

    fn fan_state(&self, chat: &Chat) {
        let mut st = chat.state();
        st["t"] = json!("state");
        self.fan(&st);
    }

    pub async fn answer(&self, rid: &str, ans: &Map<String, Value>) -> bool {
        let found = self.asks.borrow().iter().find(|(r, _, _)| r == rid).map(|(_, c, r)| (c.clone(), r.clone()));
        let Some((chat, r)) = found else { return false };
        let inp = r.get("input").filter(|v| store::truthy(Some(v))).cloned().unwrap_or(json!({}));
        let resp = if r["tool_name"] == "AskUserQuestion" && ans.get("answers").is_some_and(Value::is_object) {
            let known: Vec<Value> = inp.get("questions").and_then(Value::as_array).into_iter().flatten().map(|q| q.get("question").cloned().unwrap_or(Value::Null)).collect();
            let answers: Map<String, Value> = ans["answers"]
                .as_object()
                .expect("object")
                .iter()
                .filter(|(k, _)| known.contains(&json!(k)))
                .map(|(k, v)| (k.clone(), json!(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))))
                .collect();
            let mut updated = inp.clone();
            updated["answers"] = Value::Object(answers);
            json!({"behavior": "allow", "updatedInput": updated})
        } else if store::truthy(ans.get("allow")) {
            let mut resp = json!({"behavior": "allow", "updatedInput": inp});
            if store::truthy(ans.get("always")) && store::truthy(r.get("permission_suggestions")) {
                resp["updatedPermissions"] = r["permission_suggestions"].clone();
            }
            resp
        } else {
            let msg = ans.get("message").filter(|m| store::truthy(Some(m))).map(|m| m.as_str().map(str::to_string).unwrap_or_else(|| m.to_string()));
            json!({"behavior": "deny", "message": store::chars(&msg.unwrap_or_else(|| "The person declined this on their phone.".into()), 500)})
        };
        let out = json!({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": resp}});
        if chat.write(&out).await.is_err() {
            return true; // a failed write keeps the ask
        }
        self.resolve(rid); // only once Claude Code has it
        true
    }

    pub async fn chat(&self, sid: Option<&str>, cwd: Option<&str>, model: &str, mode: &str, effort: &str) -> Result<Rc<Chat>, (u16, String)> {
        if let Some(sid) = sid
            && let Some(c) = self.get(sid)
        {
            if !c.running() {
                // stopped: it starts again with what the phone asks for now
                *c.model.borrow_mut() = model.into();
                *c.mode.borrow_mut() = mode_or_default(mode);
                *c.effort.borrow_mut() = effort.into();
            }
            return Ok(c);
        }
        let (sid, cwd, resume) = match sid {
            Some(sid) => {
                let Some(p) = transcript(sid) else { return Err((404, "'no such chat'".into())) };
                let info = self.transcripts(move |t| t.info(&p)).await.unwrap_or(Value::Null);
                let cwd = info["cwd"].as_str().filter(|c| !c.is_empty()).map(str::to_string).unwrap_or_else(|| store::home().to_string_lossy().into_owned());
                (sid.to_string(), cwd, true)
            }
            None => {
                let d = store::expand(cwd.filter(|c| !c.is_empty()).unwrap_or(&store::home().to_string_lossy()));
                if !d.is_dir() {
                    return Err((404, "'no such folder'".into()));
                }
                (uuid4(), d.to_string_lossy().into_owned(), false)
            }
        };
        let c = Rc::new(Chat {
            sid: RefCell::new(sid),
            cwd,
            resume: Cell::new(resume),
            model: RefCell::new(model.into()),
            mode: RefCell::new(mode_or_default(mode)),
            effort: RefCell::new(effort.into()),
            proc: RefCell::default(),
            generation: Cell::new(0),
            busy: Cell::new(false),
            compaction: RefCell::default(),
            compacting: Cell::new(false),
            pending: RefCell::default(),
            counter: Cell::new(0),
            cost: Cell::new(0.),
            context: Cell::new(None),
            lock: tokio::sync::Mutex::new(()),
            was: RefCell::default(),
        });
        self.chats.borrow_mut().push(c.clone());
        Ok(c)
    }

    pub fn title(&self, sid: &str) -> String {
        let Some(p) = transcript(sid) else { return String::new() };
        self.transcripts.lock().map(|mut t| t.info(&p).map(|i| i["title"].as_str().unwrap_or("").to_string()).unwrap_or_default()).unwrap_or_default()
    }

    pub async fn close(&self) {
        let chats: Vec<Rc<Chat>> = self.chats.borrow().clone();
        futures_util::future::join_all(chats.iter().map(|c| async move {
            let _g = c.lock.lock().await;
            c.stop_proc().await;
        }))
        .await;
    }
}

pub fn uuid4() -> String {
    let mut b = store::random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

// The chat's lifecycle needs the app (to notify, to reach the hub), so it lives in free functions.

async fn start(app: &Shared, c: &Rc<Chat>) -> Result<(), String> {
    let hub = &app.cc;
    let binary = hub.binary().ok_or("Claude Code (claude) is not installed on the PC")?;
    let sid = c.sid();
    let mut args: Vec<String> = ["--output-format", "stream-json", "--verbose", "--input-format", "stream-json", "--include-partial-messages",
        "--permission-prompt-tool", "stdio", "--allow-dangerously-skip-permissions", "--permission-mode"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    args.push(c.mode.borrow().clone());
    if c.resume.get() {
        args.extend(["--resume".into(), sid.clone()]);
    } else {
        args.extend(["--session-id".into(), sid.clone()]);
    }
    if !c.model.borrow().is_empty() {
        args.extend(["--model".into(), c.model.borrow().clone()]);
    }
    if !c.effort.borrow().is_empty() {
        args.extend(["--effort".into(), c.effort.borrow().clone()]);
    }
    // AVS_CODE=1: `avs hook claude` leaves this process alone; its prompts come here instead
    let mut env = super::child::environment();
    env.retain(|(k, _)| k != "AVS_CODE" && k != "AVS_CLAUDE_SESSION_ID");
    env.push(("AVS_CODE".into(), "1".into()));
    env.push(("AVS_CLAUDE_SESSION_ID".into(), sid.clone().into()));
    let argv: Vec<std::ffi::OsString> = std::iter::once(binary.into_os_string()).chain(args.into_iter().map(Into::into)).collect();
    let (proc, stdout) = Child::launch(&argv, Some(Path::new(&c.cwd)), &env).map_err(|e| e.to_string())?;
    *c.proc.borrow_mut() = Some(proc.clone());
    c.generation.set(c.generation.get() + 1);
    c.fail_pending("Claude Code stopped");
    if c.resume.get() && !hub.sent.borrow().contains_key(&sid) {
        // a resumed chat: push only what is written from now on
        let s = sid.clone();
        let last = hub.transcripts(move |t| t.items(&s, 1 << 30)["last"].as_u64().unwrap_or(0)).await;
        hub.sent.borrow_mut().insert(sid.clone(), last);
    }
    let generation = c.generation.get();
    tokio::task::spawn_local(read(app.clone(), c.clone(), generation, Lines::new(stdout)));
    tokio::task::spawn_local(tail(app.clone(), c.clone(), generation));
    let init = c.control(json!({"subtype": "initialize", "hooks": null}), 60).await?;
    let names: Vec<String> = init.get("commands").and_then(Value::as_array).into_iter().flatten().filter_map(|x| x.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).map(String::from)).collect();
    if !names.is_empty() {
        *hub.commands.borrow_mut() = names;
    }
    save_commands(&hub.commands.borrow());
    Ok(())
}

async fn ensure_locked(app: &Shared, c: &Rc<Chat>) -> Result<(), String> {
    if c.running() {
        return Ok(());
    }
    if let Err(e) = start(app, c).await {
        c.stop_proc().await;
        return Err(e);
    }
    app.cc.fan_state(c);
    Ok(())
}

/// Resume on open or first send. Concurrent callers share the same start.
pub async fn ensure(app: &Shared, c: &Rc<Chat>, restart: bool) -> Result<(), String> {
    let _g = c.lock.lock().await;
    if restart && c.running() {
        if c.busy.get() || app.cc.has_ask(c) {
            return Err("Claude is working in this chat".into());
        }
        c.stop_proc().await;
    }
    ensure_locked(app, c).await
}

async fn submit(app: &Shared, c: &Rc<Chat>, text: &str) -> Result<(), String> {
    let was_busy = c.busy.get();
    c.busy.set(true);
    app.cc.fan_state(c);
    let msg = json!({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": null, "session_id": c.sid()});
    if let Err(e) = c.write(&msg).await {
        if !was_busy {
            c.busy.set(false);
            app.cc.fan_state(c);
        }
        return Err(e);
    }
    c.resume.set(true);
    Ok(())
}

pub async fn send(app: &Shared, c: &Rc<Chat>, text: &str) -> Result<(), String> {
    let _g = c.lock.lock().await;
    if c.compacting.get() {
        return Err("Claude is compacting this chat. Try again when it finishes.".into());
    }
    ensure_locked(app, c).await?;
    submit(app, c, text).await
}

async fn boundary(sid: String) -> bool {
    tokio::task::spawn_blocking(move || transcripts_fs::compacted_boundary(&sid).is_some()).await.unwrap_or(false)
}

/// Compact only this live process. A successful result alone doesn't prove a summary was saved.
pub async fn compact(app: &Shared, c: &Rc<Chat>) -> Result<bool, String> {
    let rx = {
        let _g = c.lock.lock().await;
        if !c.running() || c.busy.get() || c.compacting.get() || app.cc.has_ask(c) {
            return Err("Claude must be running and idle to compact.".into());
        }
        if boundary(c.sid()).await {
            return Ok(false);
        }
        let (tx, rx) = oneshot::channel();
        *c.compaction.borrow_mut() = Some(tx);
        c.compacting.set(true);
        rx
    };
    let r = async {
        submit(app, c, "/compact").await?;
        match tokio::time::timeout(Duration::from_secs(300), rx).await {
            Ok(Ok(true)) => {}
            Ok(_) => return Err("Claude did not finish compacting.".to_string()),
            Err(_) => return Err("Claude compaction timed out.".to_string()),
        }
        // Claude can flush its JSONL just after the result frame.
        for _ in 0..25 {
            if boundary(c.sid()).await {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err("Claude did not save a completed summary.".to_string())
    }
    .await;
    c.compacting.set(false);
    c.compaction.borrow_mut().take();
    r
}

/// New transcript lines while the process lives (and once more after it ends, for its last lines): pushed as items.
async fn tail(app: Shared, c: Rc<Chat>, generation: u64) {
    let hub = &app.cc;
    let mut last: Option<(u64, u64)> = None;
    loop {
        let alive = c.running();
        tokio::time::sleep(Duration::from_millis(400)).await;
        if c.generation.get() != generation {
            break;
        }
        let sid = c.sid();
        if let Some(p) = transcript(&sid)
            && let Ok(st) = std::fs::metadata(&p)
            && Some((st.ino(), st.size())) != last
        {
            last = Some((st.ino(), st.size()));
            let prev = hub.sent.borrow().get(&sid).copied().unwrap_or(0);
            let s = sid.clone();
            let mut r = hub.transcripts(move |t| t.items(&s, prev)).await;
            let lines = r["last"].as_u64().unwrap_or(0);
            let replaced = r.as_object_mut().and_then(|o| o.remove("replaced")).is_some();
            if replaced {
                hub.sent.borrow_mut().insert(sid.clone(), lines);
                hub.fan(&json!({"t": "reset", "sid": sid}));
            } else if r["items"].as_array().is_some_and(|a| !a.is_empty()) || lines != prev {
                hub.sent.borrow_mut().insert(sid.clone(), lines);
                // "from": the phone appends only if its copy reaches this line, else it fetches the gap
                let mut m = json!({"t": "items", "sid": sid, "from": prev});
                if let (Some(m), Some(r)) = (m.as_object_mut(), r.as_object()) {
                    m.extend(r.clone());
                }
                hub.fan(&m);
            }
        }
        if !alive {
            break;
        }
    }
}

async fn read(app: Shared, c: Rc<Chat>, generation: u64, mut lines: Lines) {
    while let Some(raw) = lines.next().await {
        if c.generation.get() != generation {
            break;
        }
        if raw.len() >= 4096 && !avs_chat::keep(avs_chat::Source::Claude, &raw) {
            continue;
        }
        if let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw) {
            message(&app, &c, m).await;
        }
    }
    if c.generation.get() == generation {
        // an older process of this chat: the current one owns the state
        c.fail_pending("Claude Code stopped");
        if let Some(tx) = c.compaction.borrow_mut().take() {
            let _ = tx.send(false);
        }
        app.cc.drop_asks(&c);
        c.busy.set(false);
        app.cc.fan_state(&c);
    }
}

async fn message(app: &Shared, c: &Rc<Chat>, m: Map<String, Value>) {
    let hub = &app.cc;
    let t = m.get("type").and_then(Value::as_str).unwrap_or("");
    if let Some(new) = m.get("session_id").and_then(Value::as_str)
        && !new.is_empty()
        && new != c.sid()
        && t != "control_response"
    {
        hub.moved(c, new);
    }
    let sid = c.sid();
    match t {
        "stream_event" => {
            let ev = &m["event"];
            if ev["type"] == "content_block_delta" && ev["delta"]["type"] == "text_delta" {
                hub.fan(&json!({"t": "delta", "sid": sid, "text": ev["delta"]["text"].as_str().unwrap_or("")}));
            } else if ev["type"] == "message_start" {
                hub.fan(&json!({"t": "delta", "sid": sid, "reset": true}));
            }
        }
        "control_response" => {
            let r = &m["response"];
            let Some(rid) = r.get("request_id").and_then(Value::as_str) else { return };
            if let Some(tx) = c.pending.borrow_mut().remove(rid) {
                let _ = tx.send(if r["subtype"] == "error" {
                    Err(r.get("error").and_then(Value::as_str).unwrap_or("failed").to_string())
                } else {
                    Ok(r.get("response").cloned().unwrap_or(Value::Null))
                });
            }
        }
        "control_request" => {
            let r = m.get("request").cloned().unwrap_or(Value::Null);
            let rid = m.get("request_id").cloned().unwrap_or(Value::Null);
            if r["subtype"] == "can_use_tool" {
                hub.add_ask(app, c, rid.as_str().unwrap_or(&rid.to_string()), r);
            } else {
                let _ = c.write(&json!({"type": "control_response", "response": {"subtype": "error", "request_id": rid, "error": "not supported by AVS"}})).await;
            }
        }
        "control_cancel_request" => {
            if let Some(rid) = m.get("request_id").and_then(Value::as_str) {
                hub.resolve(rid);
            }
        }
        "system" if m.get("subtype").and_then(Value::as_str) == Some("init") => {
            if let Some(model) = m.get("model").and_then(Value::as_str) {
                *c.model.borrow_mut() = model.into();
            }
            if let Some(mode) = m.get("permissionMode").and_then(Value::as_str) {
                *c.mode.borrow_mut() = mode.into();
            }
            hub.fan_state(c);
        }
        "result" => {
            if let Some(tx) = c.compaction.borrow_mut().take() {
                let _ = tx.send(!store::truthy(m.get("is_error")) && m.get("subtype").and_then(Value::as_str) == Some("success"));
            }
            c.busy.set(false);
            c.cost.set(c.cost.get() + m.get("total_cost_usd").and_then(Value::as_f64).unwrap_or(0.));
            let u = &m["usage"];
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            c.context.set(Some(n("input_tokens") + n("cache_read_input_tokens") + n("cache_creation_input_tokens")));
            let error = store::truthy(m.get("is_error"));
            let mut out = json!({"t": "result", "sid": sid, "error": error, "context": c.context.get(),
                                 "text": if error { clip(m.get("result").and_then(Value::as_str).unwrap_or(""), 300) } else { String::new() }});
            if let (Some(o), Value::Object(st)) = (out.as_object_mut(), c.state()) {
                o.extend(st);
            }
            hub.fan(&out);
            if hub.subs.is_empty() {
                app.notify("Claude Code finished", &hub.title(&sid));
            }
        }
        _ => {}
    }
}

// ---- routes -----------------------------------------------------------------------------------------------------------------

/// One frame per event so a tunnel cannot batch a turn's final status with future output.
pub fn socket(app: &Shared, req: &mut Req) -> Resp {
    if app.cc.binary().is_none() {
        return error(404, "Claude Code (claude) is not installed on the PC");
    }
    let app = app.clone();
    http::upgrade(req, move |ws| async move {
        let initial = hello(&app);
        super::child::socket(ws, &app.cc.subs, initial, true, |mut rx, _, _| async move {
            while let Some(Ok(m)) = rx.next().await {
                if matches!(m, Message::Close(_)) {
                    break;
                }
            }
        })
        .await;
    })
}

fn hello(app: &Shared) -> Vec<Value> {
    let (extra, gone) = app.prompts.asks();
    super::prompts::dropped(app, gone);
    app.cc.hello(extra)
}

/// One long response: Claude Code's events as JSON lines (data: ...), a comment every 15 s to keep proxies open.
fn events(app: &Shared) -> Resp {
    let (tx, mut r) = http::channel(200, "text/event-stream");
    http::header(&mut r, "x-accel-buffering", "no");
    let app = app.clone();
    tokio::task::spawn_local(async move {
        let sub = app.cc.subs.subscribe();
        let line = |b: &[u8]| {
            let mut v = b"data: ".to_vec();
            v.extend_from_slice(b);
            v.extend_from_slice(b"\n\n");
            hyper::body::Bytes::from(v)
        };
        for ev in hello(&app) {
            if tx.send(Ok(line(&super::child::encode(&ev)))).await.is_err() {
                app.cc.subs.remove(&sub);
                return;
            }
        }
        loop {
            let frame = match tokio::time::timeout(Duration::from_secs(15), sub.get()).await {
                Ok(Some(f)) => line(&f),
                Ok(None) => break,
                Err(_) => hyper::body::Bytes::from_static(b": ping\n\n"),
            };
            if tx.send(Ok(frame)).await.is_err() {
                break;
            }
        }
        app.cc.subs.remove(&sub);
    });
    r
}

fn text(b: &Map<String, Value>, k: &str) -> String {
    super::codex::text(b, k)
}

async fn usage(app: &Shared) -> Resp {
    if let Some((at, v)) = app.cc.usage.borrow().clone()
        && at > store::now() - 60.
    {
        return json(v);
    }
    let cred: Value = std::fs::read(store::home().join(".claude/.credentials.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let cred = cred.get("claudeAiOauth").cloned().unwrap_or(json!({}));
    let auth = format!("Bearer {}", cred.get("accessToken").and_then(Value::as_str).unwrap_or(""));
    let headers = [("Authorization", auth.as_str()), ("anthropic-beta", "oauth-2025-04-20"), ("User-Agent", "avs")];
    let r = avs_chat::net::fetch("GET", "https://api.anthropic.com/api/oauth/usage", &headers, vec![], Duration::from_secs(10)).await;
    let d = match r {
        Ok(r) if r.status == 401 => return error(502, "Claude Code's login on the PC needs a refresh: use Claude Code once on the PC."),
        Ok(r) if r.status >= 400 => return error(502, &format!("Usage is not available now ({}).", r.status)),
        Ok(r) => match r.json() {
            Some(d) => d,
            None => return error(502, "Usage is not available now."),
        },
        Err(_) => return error(502, "Usage is not available now."),
    };
    let names = [("five_hour", "Session (5 hours)"), ("seven_day", "Week"), ("seven_day_opus", "Week, Opus"), ("seven_day_sonnet", "Week, Sonnet")];
    let limits: Vec<Value> = names
        .iter()
        .filter(|(k, _)| store::truthy(d.get(*k)))
        .map(|(k, label)| {
            let w = &d[*k];
            json!({"name": label, "percent": w.get("utilization_precise").cloned().unwrap_or_else(|| w.get("utilization").cloned().unwrap_or(Value::Null)),
                   "resets": w.get("resets_at").cloned().unwrap_or(Value::Null)})
        })
        .collect();
    let out = json!({"plan": cred.get("subscriptionType").and_then(Value::as_str).unwrap_or(""), "limits": limits});
    *app.cc.usage.borrow_mut() = Some((store::now(), out.clone()));
    json(out)
}

async fn send_route(app: &Shared, req: &mut Req) -> Resp {
    let b = match req.object().await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let message = text(&b, "text").trim().to_string();
    if message.is_empty() {
        return error(400, "Nothing to send");
    }
    let hub = &app.cc;
    let Some(binary) = hub.binary() else { return error(404, "Claude Code (claude) is not installed on the PC") };
    let sid = b.get("sid").filter(|s| store::truthy(Some(s))).map(|s| s.as_str().map(str::to_string).unwrap_or_else(|| s.to_string()));
    if let Some(sid) = &sid {
        // this chat was opened in Claude Code's own interface (/api/cc/tui): end that
        app.terms.close_tui(app, sid);
    }
    let ours = sid.as_ref().and_then(|s| hub.get(s)).is_some_and(|c| c.running());
    if let Some(sid) = sid.clone().filter(|_| !ours) {
        // Running as a background session elsewhere: type the message into that session instead of starting a second
        // Claude Code on the same conversation.
        let (s2, b2) = (sid.clone(), binary.clone());
        if let Some(bid) = tokio::task::spawn_blocking(move || procs::background_id(&s2, &b2)).await.ok().flatten() {
            let _g = hub.inject_lock.lock().await;
            let p = transcript(&sid);
            let before = p.as_ref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len()).unwrap_or(0);
            let (t2, b2) = (message.clone(), binary.clone());
            match tokio::task::spawn_blocking(move || procs::type_into(&bid, &t2, &b2)).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return error(500, &format!("Could not reach that session: {e}")),
                Err(e) => return error(500, &format!("Could not reach that session: {e}")),
            }
            // Success only when the message shows up in the transcript: attach may have shown something other than the
            // message box (a menu, a dialog), and then the text went nowhere.
            let probe = store::chars(procs::clean(&message).trim(), 60);
            let escaped = serde_json::to_string(&probe).unwrap_or_default();
            let ascii: String = escaped.chars().map(|ch| if ch.is_ascii() { ch.to_string() } else if (ch as u32) < 0x10000 { format!("\\u{:04x}", ch as u32) } else {
                let v = ch as u32 - 0x10000;
                format!("\\u{:04x}\\u{:04x}", 0xd800 + (v >> 10), 0xdc00 + (v & 0x3ff))
            }).collect();
            let forms = [escaped[1..escaped.len() - 1].to_string(), ascii[1..ascii.len() - 1].to_string()];
            for _ in 0..40 {
                if let Some(p) = &p
                    && let Ok(m) = std::fs::metadata(p)
                    && m.len() > before
                    && let Ok(mut f) = std::fs::File::open(p)
                    && f.seek(std::io::SeekFrom::Start(before)).is_ok()
                {
                    let mut added = vec![];
                    let _ = f.read_to_end(&mut added);
                    if forms.iter().any(|form| added.windows(form.len()).any(|w| w == form.as_bytes())) {
                        return json(json!({"sid": sid, "external": true, "busy": true, "running": false}));
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            return error(502, "The session did not take the message (it may be showing a dialog on the PC). Nothing was sent.");
        }
    }
    let cwd = b.get("cwd").and_then(Value::as_str);
    let mode = text(&b, "mode");
    let c = match hub.chat(sid.as_deref(), cwd, &text(&b, "model"), if mode.is_empty() { DEFAULT_MODE } else { &mode }, &text(&b, "effort")).await {
        Ok(c) => c,
        Err((code, e)) => return error(code, &e),
    };
    if let Err(e) = send(app, &c, &message).await {
        return error(500, &format!("Could not start Claude Code: {e}"));
    }
    let mut out = json!({"sid": c.sid()});
    if let (Some(o), Value::Object(st)) = (out.as_object_mut(), c.state()) {
        o.extend(st);
    }
    json(out)
}

fn with_state(mut base: Value, c: &Chat) -> Value {
    if let (Some(o), Value::Object(st)) = (base.as_object_mut(), c.state()) {
        o.extend(st);
    }
    base
}

async fn control(app: &Shared, req: &mut Req) -> Resp {
    let b = match req.object().await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let hub = &app.cc;
    let sid = text(&b, "sid");
    let action = text(&b, "action");
    let mut c = hub.get(&sid);
    let mode = text(&b, "mode");
    let mode = if mode.is_empty() { DEFAULT_MODE.to_string() } else { mode };
    if action == "start" || action == "restart" {
        if !transcripts_fs::is_sid(&sid) {
            return error(400, "An existing Claude chat is required");
        }
        if !c.as_ref().is_some_and(|c| c.running()) {
            if transcript(&sid).is_none() {
                return error(404, "No such chat");
            }
            // Opening a transcript must never take over an interactive or background session.
            let terminal = app.terms.claude_running(&sid);
            let elsewhere = terminal || {
                let (s, bin) = (sid.clone(), hub.binary());
                tokio::task::spawn_blocking(move || procs::claude_pid(&s, None).is_some() || bin.is_some_and(|b| procs::background_id(&s, &b).is_some())).await.unwrap_or(false)
            };
            if elsewhere {
                let current = hub.get(&sid);
                if !current.is_some_and(|c| c.running()) {
                    return json(json!({"sid": sid, "external": true, "running": false}));
                }
            }
            c = match hub.chat(Some(&sid), None, &text(&b, "model"), &mode, &text(&b, "effort")).await {
                Ok(c) => Some(c),
                Err((code, e)) => return error(code, &e),
            };
        }
        let c = c.expect("chat");
        if let Err(e) = ensure(app, &c, action == "restart").await {
            return error(if c.busy() { 409 } else { 502 }, &format!("Could not start Claude Code: {e}"));
        }
        return json(with_state(json!({"ok": true}), &c));
    }
    let Some(c) = c else {
        if action == "set" {
            return http::ok(); // not running: the next start uses it
        }
        return error(404, "That chat is not running");
    };
    match action.as_str() {
        "compact" => match compact(app, &c).await {
            Ok(changed) => json(with_state(json!({"ok": true, "compacted": changed}), &c)),
            Err(e) => error(409, &e),
        },
        "interrupt" => {
            if c.running()
                && let Err(e) = c.control(json!({"subtype": "interrupt"}), 30).await
            {
                return error(500, &e);
            }
            json(with_state(json!({"ok": true}), &c))
        }
        "stop" => {
            hub.remove(&c.sid());
            let _g = c.lock.lock().await;
            c.stop_proc().await;
            json(with_state(json!({"ok": true}), &c))
        }
        "set" => {
            if let Some(model) = b.get("model").filter(|v| !v.is_null()) {
                let model = model.as_str().map(str::to_string).unwrap_or_else(|| model.to_string());
                *c.model.borrow_mut() = model.clone();
                if c.running()
                    && let Err(e) = c.control(json!({"subtype": "set_model", "model": if model.is_empty() { Value::Null } else { json!(model) }}), 30).await
                {
                    return error(500, &e);
                }
            }
            if let Some(mode) = b.get("mode").and_then(Value::as_str).filter(|m| MODES.contains(m)) {
                *c.mode.borrow_mut() = mode.into();
                if c.running()
                    && let Err(e) = c.control(json!({"subtype": "set_permission_mode", "mode": mode}), 30).await
                {
                    return error(500, &e);
                }
            }
            hub.fan_state(&c);
            json(with_state(json!({"ok": true}), &c))
        }
        _ => error(400, "Unknown action"),
    }
}

/// A slash command the chat's headless Claude Code does not support (/rc, /permissions, ...): the chat moves into Claude
/// Code's own interface in a terminal (claude --resume, same conversation), where it is typed and runs.
async fn tui(app: &Shared, req: &mut Req) -> Resp {
    let b = match req.object().await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let (sid, command) = (text(&b, "sid"), text(&b, "command").trim().to_string());
    if (!sid.is_empty() && !(sid.len() == 36 && sid.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase() || c == '-')))
        || !command.starts_with('/')
        || command.contains('\n')
    {
        return error(400, "A slash command is needed");
    }
    let hub = &app.cc;
    if hub.binary().is_none() {
        return error(404, "Claude Code (claude) is not installed on the PC");
    }
    if let Some(c) = (!sid.is_empty()).then(|| hub.get(&sid)).flatten() {
        if c.busy() {
            return error(409, "Claude is working in this chat. Try again when it has finished.");
        }
        hub.remove(&sid);
        let _g = c.lock.lock().await;
        c.stop_proc().await;
    }
    let num = |k: &str, d: i64| b.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(d);
    let cwd = if text(&b, "cwd").is_empty() && !sid.is_empty() {
        match transcript(&sid) {
            Some(p) => hub.transcripts(move |t| t.info(&p)).await.and_then(|i| i["cwd"].as_str().map(String::from)).unwrap_or_default(),
            None => String::new(),
        }
    } else {
        text(&b, "cwd")
    };
    app.terms.tui(app, &sid, &command, &cwd, [num("cols", 80), num("rows", 24), num("cw", 0), num("ch", 0)]).await
}

async fn delete(app: &Shared, req: &mut Req) -> Resp {
    let b = match req.object().await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let sid = text(&b, "sid");
    let Some(p) = transcript(&sid) else { return error(404, "No such chat") };
    let hub = &app.cc;
    let c = hub.get(&sid);
    if c.as_ref().is_some_and(|c| c.busy()) {
        return error(409, "Claude is working in this chat. Stop it first.");
    }
    let age = std::fs::metadata(&p).ok().and_then(|m| m.modified().ok()).map(|m| store::now() - store::secs(m)).unwrap_or(1e9);
    if c.is_none() && age < 120. {
        return error(409, "This chat is in use on the PC right now.");
    }
    if let Some(c) = c {
        hub.remove(&sid);
        let _g = c.lock.lock().await;
        c.stop_proc().await;
    }
    let dest = store::home().join(".local/share/avs/deleted-chats").join(p.parent().and_then(|d| d.file_name()).unwrap_or_default());
    let moved = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(&dest)?;
        move_path(&p, &dest.join(p.file_name().unwrap_or_default()))?;
        let side = p.with_extension(""); // its subagents and tool results, if any
        if side.is_dir() {
            move_path(&side, &dest.join(side.file_name().unwrap_or_default()))?;
        }
        Ok(())
    })();
    match moved {
        Ok(()) => http::ok(),
        Err(e) => error(500, &e.to_string()),
    }
}

fn move_path(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if from.is_dir() {
        store::copy_tree(from, to)?;
        std::fs::remove_dir_all(from)
    } else {
        store::copy2(from, to)?;
        std::fs::remove_file(from)
    }
}

async fn answer(app: &Shared, req: &mut Req) -> Resp {
    let b = match req.object().await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let rid = text(&b, "id");
    if let Some(pid) = rid.strip_prefix("h:") {
        // a prompt the AVS hook holds
        if !app.prompts.exists(pid) {
            return error(404, "Already answered, or Claude Code stopped waiting");
        }
        let ans = if b.get("answers").is_some_and(Value::is_object) {
            json!({"answers": b["answers"]})
        } else {
            json!({"allow": b.get("allow") == Some(&Value::Bool(true)), "note": text(&b, "message")})
        };
        if !app.prompts.answer(pid, &ans) {
            return error(404, "Already answered, or Claude Code stopped waiting");
        }
        app.cc.fan(&json!({"t": "resolved", "id": rid}));
        return http::ok();
    }
    if !app.cc.answer(&rid, &b).await {
        return error(404, "Already answered, or Claude Code stopped waiting");
    }
    http::ok()
}

fn chat_root(app: &Shared, sid: &str) -> Option<u32> {
    let known = app.cc.get(sid).and_then(|c| c.pid());
    procs::claude_pid(sid, known)
}

pub async fn route(app: &Shared, req: &mut Req, seg: &[&str], m: &Method) -> Resp {
    let hub = &app.cc;
    let get = m == Method::GET || m == Method::HEAD;
    let post = m == Method::POST;
    // the routes that need Claude Code itself
    let needs = matches!(seg, ["events"] | ["sessions"] | ["items", _] | ["send"] | ["answer"] | ["procs", ..] | ["delete"] | ["control"]);
    if needs && hub.binary().is_none() {
        return error(404, "Claude Code (claude) is not installed on the PC");
    }
    match seg {
        ["events"] if get => events(app),
        ["sessions"] if get => {
            let running: HashMap<String, Value> = hub.chats.borrow().iter().map(|c| (c.sid(), c.state())).collect();
            let (days, hours) = app.keep_days();
            let (keep, dirs) = hub
                .transcripts(move |t| {
                    let keep = t.sessions(150, days, hours);
                    let mut seen = vec![];
                    for s in t.sessions(300, 7., 20.) {
                        let cwd = s["cwd"].as_str().unwrap_or("").to_string();
                        if !cwd.is_empty() && !seen.contains(&cwd) && Path::new(&cwd).is_dir() {
                            seen.push(cwd);
                        }
                    }
                    seen.truncate(40);
                    (keep, seen)
                })
                .await;
            let sessions: Vec<Value> = keep
                .into_iter()
                .map(|mut s| {
                    let live = running.get(s["id"].as_str().unwrap_or("")).cloned().unwrap_or(Value::Null);
                    s["live"] = live;
                    s
                })
                .collect();
            json(json!({"sessions": sessions, "dirs": dirs}))
        }
        ["usage"] if get => usage(app).await,
        ["image", sid, line, block] if get => {
            let (Ok(line), Ok(block)) = (line.parse::<u64>(), block.parse::<usize>()) else { return error(422, "Not a number") };
            let sub = req.q("sub").and_then(|s| s.parse::<i64>().ok()).unwrap_or(-1);
            let sid = sid.to_string();
            match tokio::task::spawn_blocking(move || image_of(&sid, line, block, sub)).await.ok().flatten() {
                Some((data, media)) => http::respond(200, Some(&media), data),
                None => error(404, "Not Found"),
            }
        }
        ["items", sid] if get => {
            let after = req.q("after").and_then(|a| a.parse::<i64>().ok()).unwrap_or(0).max(0) as u64;
            let s = sid.to_string();
            let mut r = hub.transcripts(move |t| t.items(&s, after)).await;
            if store::truthy(r.get("missing")) {
                return error(404, "No such chat");
            }
            let age = transcript(sid).and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok()).map(|m| ((store::now() - store::secs(m)) * 10.).round() / 10.);
            r["age"] = json!(age); // seconds since anything wrote to it
            json(r)
        }
        ["send"] if post => send_route(app, req).await,
        ["upload"] if post => files::upload(app, req, true).await,
        ["file"] if get => {
            let boxdir = app.root.join("code-inbox");
            let _ = std::fs::create_dir_all(&boxdir);
            let wanted = PathBuf::from(req.q("path").unwrap_or(""));
            match (boxdir.canonicalize(), wanted.canonicalize()) {
                (Ok(b), Ok(f)) if f.parent() == Some(b.as_path()) && f.is_file() => http::file(&f, req.header("range"), None, None).await,
                _ => error(404, "Not Found"),
            }
        }
        ["tui"] if post => tui(app, req).await,
        ["answer"] if post => answer(app, req).await,
        ["procs", sid] if get => {
            let Some(root) = chat_root(app, sid) else { return error(404, "Claude Code is not running for this chat") };
            let ps = tokio::task::spawn_blocking(move || procs::listing(root)).await.unwrap_or_default();
            let count = ps.iter().filter(|p| p["depth"] == 1).count();
            json(json!({"processes": ps, "count": count}))
        }
        ["procs", sid, "stop"] if post => {
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(root) = chat_root(app, sid) else { return error(404, "Claude Code is not running for this chat") };
            let pid = b.get("pid").and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0) as u32;
            if !procs::stop(root, pid) {
                return error(404, "That process is not running under this chat");
            }
            http::ok()
        }
        ["delete"] if post => delete(app, req).await,
        ["control"] if post => control(app, req).await,
        _ => error(404, "Not Found"),
    }
}

/// Hourly: AVS Code's inbox drops what no kept chat needs (a file stays while a kept chat refers to it, or while it is
/// newer than the cutoff).
pub async fn sweep_code_inbox(app: Shared) {
    loop {
        let (days, hours) = app.keep_days();
        let (root, t) = (app.root.clone(), app.cc.transcripts.clone());
        let _ = tokio::task::spawn_blocking(move || clean_code_inbox(&root, &t, days, hours)).await;
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

pub fn clean_code_inbox(root: &Path, t: &Mutex<Transcripts>, keep_days: f64, keep_hours: f64) -> Vec<String> {
    let d = root.join("code-inbox");
    if !d.is_dir() {
        return vec![];
    }
    let kept = t.lock().map(|mut t| t.sessions(150, keep_days, keep_hours)).unwrap_or_default();
    let now = store::now();
    let newest = kept.iter().filter_map(|s| s["updated"].as_f64()).fold(f64::NAN, f64::max);
    let newest = if newest.is_nan() { now } else { newest };
    let cutoff = (now - keep_days * 86400.).min(newest - keep_hours * 3600.);
    let old: Vec<PathBuf> = std::fs::read_dir(&d)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.modified().map(store::secs).unwrap_or(0.) < cutoff)).collect())
        .unwrap_or_default();
    if old.is_empty() {
        return vec![];
    }
    // Each old file is looked for by its full name in the kept chats' transcripts (names can have spaces); the
    // transcripts are JSON, so the escaped spelling counts too.
    let wanted: Vec<(String, [Vec<u8>; 2])> = old
        .iter()
        .map(|f| {
            let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let plain = format!("code-inbox/{name}");
            let esc = serde_json::to_string(&plain).unwrap_or_default();
            let ascii: String = esc.chars().map(|c| if c.is_ascii() { c.to_string() } else { format!("\\u{:04x}", c as u32) }).collect();
            (name, [plain.into_bytes(), ascii[1..ascii.len() - 1].as_bytes().to_vec()])
        })
        .collect();
    let mut used: Vec<String> = vec![];
    for s in &kept {
        if used.len() == wanted.len() {
            break;
        }
        let Some(p) = transcript(s["id"].as_str().unwrap_or("")) else { continue };
        let Ok(data) = std::fs::read(p) else { continue };
        for (n, forms) in &wanted {
            if !used.contains(n) && forms.iter().any(|x| data.windows(x.len()).any(|w| w == x.as_slice())) {
                used.push(n.clone());
            }
        }
    }
    let mut gone = vec![];
    for f in old {
        let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if !used.contains(&name) && std::fs::remove_file(&f).is_ok() {
            gone.push(name);
        }
    }
    gone
}

/// Restart managed chat children only. Terminal sessions have separate owners.
pub async fn restart_idle(app: &Shared) -> Result<String, String> {
    let chats: Vec<_> = app.cc.chats.borrow().iter().filter(|c| c.running()).cloned().collect();
    let mut guards = vec![];
    for c in &chats {
        guards.push(c.lock.try_lock().map_err(|_| "Claude is changing sessions")?);
        if c.busy() || c.compacting.get() || app.cc.has_ask(c) {
            return Err("Claude has an active turn, compaction or question".into());
        }
    }
    for c in &chats {
        c.stop_proc().await;
        ensure_locked(app, c).await?;
    }
    Ok(format!("Restarted {} managed Claude chats", chats.len()))
}
