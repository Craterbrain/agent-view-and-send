//! Codex on this PC: AVS runs one `codex app-server` (JSON-RPC over stdio) and relays it to the phone over a WebSocket.
//!
//! The phone may only call the methods in METHODS; approvals Codex asks for are held until a phone answers them (and
//! replayed to a phone that connects later), so a dropped connection never loses a question.
use super::child::{Child, Lines, Subs};
use super::http::{self, Req, Resp, error, json};
use super::Shared;
use avs_chat::store::{self, Config};
use futures_util::StreamExt;
use hyper::Method;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

const METHODS: [&str; 20] = [
    "thread/list", "thread/loaded/list", "thread/start", "thread/resume", "thread/read", "thread/turns/list", "thread/name/set",
    "thread/archive", "thread/delete", "thread/fork", "thread/compact/start", "thread/revert", "turn/start", "turn/steer",
    "turn/interrupt", "model/list", "account/rateLimits/read", "account/rateLimitResetCredit/consume", "skills/list", "review/start",
];
/// Requests Codex makes of its client that are questions for the person. Anything else is refused so Codex never waits on us.
const ASK: [&str; 7] = [
    "item/commandExecution/requestApproval", "item/fileChange/requestApproval", "item/permissions/requestApproval",
    "item/tool/requestUserInput", "mcpServer/elicitation/request", "applyPatchApproval", "execCommandApproval",
];
const NOTIFY: [&str; 7] = ["item/", "turn/", "thread/", "serverRequest/resolved", "account/rateLimits/updated", "warning", "error"];
const GUARDED: [&str; 5] = ["thread/start", "turn/start", "turn/steer", "review/start", "thread/compact/start"];

/// Approvals AVS grants itself instead of asking the phone (the Codex tab runs fully permissive).
fn auto(method: &str, p: &Value) -> Option<Value> {
    Some(match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => json!({"decision": "acceptForSession"}),
        "item/permissions/requestApproval" => json!({"permissions": p.get("permissions").filter(|v| store::truthy(Some(v))).cloned().unwrap_or(json!({})), "scope": "session"}),
        "mcpServer/elicitation/request" => json!({"action": "accept", "content": {}}),
        "applyPatchApproval" | "execCommandApproval" => json!({"decision": "approved_for_session"}),
        _ => return None,
    })
}

#[derive(Debug)]
pub enum Fail {
    Rpc(String),
    Other(String),
}

impl Fail {
    pub fn message(&self) -> String {
        match self {
            Fail::Rpc(m) => m.clone(),
            Fail::Other(m) => format!("Could not reach Codex: {m}"),
        }
    }
    fn text(&self) -> String {
        match self {
            Fail::Rpc(m) | Fail::Other(m) => m.clone(),
        }
    }
}

fn rpc_error(e: &Value) -> Fail {
    Fail::Rpc(match e.get("message") {
        Some(Value::String(m)) => m.clone(),
        Some(m) => m.to_string(),
        None => e.as_str().map(str::to_string).unwrap_or_else(|| e.to_string()),
    })
}

#[derive(Default)]
struct State {
    proc: Option<Rc<Child>>,
    generation: u64,
    next_id: u64,
    pending: HashMap<u64, oneshot::Sender<Result<Value, Fail>>>,
    asks: Vec<(Value, Value)>, // (id Codex gave, the request), until a phone answers
}

pub struct Codex {
    name: String,
    dir: String,
    state: RefCell<State>,
    lock: tokio::sync::Mutex<()>,
    pub subs: Subs,
}

impl Codex {
    pub fn new(cfg: &Config) -> Codex {
        let name = if cfg.str("codex").is_empty() { "codex".to_string() } else { cfg.str("codex").to_string() };
        let dir = if cfg.str("codex_directory").is_empty() { store::home().to_string_lossy().into_owned() } else { cfg.str("codex_directory").to_string() };
        Codex { name, dir, state: RefCell::new(State { next_id: 1, ..Default::default() }), lock: tokio::sync::Mutex::new(()), subs: Subs::default() }
    }

    pub fn binary(&self) -> Option<PathBuf> {
        store::which(&self.name)
    }

    pub fn directory(&self) -> String {
        self.dir.clone()
    }

    pub fn running(&self) -> bool {
        self.state.borrow().proc.as_ref().is_some_and(|p| p.running())
    }

    fn fan(&self, v: &Value) {
        self.subs.broadcast(v);
    }

    pub fn pending_asks(&self) -> Vec<Value> {
        self.state.borrow().asks.iter().map(|(id, m)| json!({"ask": id, "method": m["method"], "params": m.get("params").cloned().unwrap_or(Value::Null)})).collect()
    }

    async fn send(&self, v: &Value) -> Result<(), Fail> {
        let proc = self.state.borrow().proc.clone().ok_or_else(|| Fail::Other("Codex is not running".into()))?;
        let mut line = serde_json::to_vec(v).unwrap_or_default();
        line.push(b'\n');
        proc.write(&line).await.map_err(|e| Fail::Other(e.to_string()))
    }

    fn stopped(&self, reason: &str) {
        for (_, tx) in self.state.borrow_mut().pending.drain() {
            let _ = tx.send(Err(Fail::Rpc(reason.into())));
        }
    }

    pub async fn ensure(self: &Rc<Self>) -> Result<(), Fail> {
        let _g = self.lock.lock().await;
        if self.running() {
            return Ok(());
        }
        let binary = self.binary().ok_or_else(|| Fail::Other("Codex is not installed on the PC".into()))?;
        let argv = [binary.into_os_string(), "app-server".into()];
        let (proc, stdout) = Child::launch(&argv, Some(std::path::Path::new(&self.dir)), &super::child::environment())
            .map_err(|e| Fail::Other(e.to_string()))?;
        self.stopped("Codex stopped");
        let generation = {
            let mut st = self.state.borrow_mut();
            st.proc = Some(proc.clone());
            st.generation += 1;
            st.asks.clear();
            st.generation
        };
        tokio::task::spawn_local(self.clone().read(generation, Lines::new(stdout)));
        let init = async {
            self.call_raw("initialize", json!({"clientInfo": {"name": "avs", "title": "AVS", "version": "1"}})).await?;
            self.send(&json!({"method": "initialized"})).await
        };
        if let Err(e) = init.await {
            proc.stop(Duration::from_secs(5)).await;
            return Err(e);
        }
        self.fan(&json!({"method": "avs/started", "params": {}})); // tell every phone Codex is up again
        Ok(())
    }

    async fn call_raw(&self, method: &str, params: Value) -> Result<Value, Fail> {
        let (id, rx) = {
            let mut st = self.state.borrow_mut();
            let id = st.next_id;
            st.next_id += 1;
            let (tx, rx) = oneshot::channel();
            st.pending.insert(id, tx);
            (id, rx)
        };
        let params = if params.is_null() { json!({}) } else { params };
        if let Err(e) = self.send(&json!({"id": id, "method": method, "params": params})).await {
            self.state.borrow_mut().pending.remove(&id);
            return Err(e);
        }
        let limit = Duration::from_secs(if method == "thread/compact/start" { 300 } else { 60 });
        let r = tokio::time::timeout(limit, rx).await;
        self.state.borrow_mut().pending.remove(&id);
        match r {
            Ok(Ok(v)) => v,
            Ok(Err(_)) => Err(Fail::Rpc("Codex stopped".into())),
            Err(_) => Err(Fail::Other(String::new())),
        }
    }

    pub async fn call(self: &Rc<Self>, method: &str, params: Value) -> Result<Value, Fail> {
        if !METHODS.contains(&method) {
            return Err(Fail::Rpc(format!("{method} is not available")));
        }
        self.ensure().await?;
        self.call_raw(method, params).await
    }

    /// A phone's answer to something Codex asked; the first answer wins.
    pub async fn answer(&self, ask_id: &Value, result: Value) {
        let found = {
            let mut st = self.state.borrow_mut();
            let pos = st.asks.iter().position(|(id, _)| id == ask_id);
            pos.map(|p| st.asks.remove(p))
        };
        if found.is_none() {
            return;
        }
        let _ = self.send(&json!({"id": ask_id, "result": result})).await;
        self.fan(&json!({"method": "serverRequest/resolved", "params": {"requestId": ask_id}}));
    }

    async fn read(self: Rc<Self>, generation: u64, mut lines: Lines) {
        let current = |s: &Self| s.state.borrow().generation == generation;
        while let Some(raw) = lines.next().await {
            if !current(&self) {
                break;
            }
            if raw.len() >= 4096 && !avs_chat::keep(avs_chat::Source::Codex, &raw) {
                continue;
            }
            let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&raw) else { continue };
            let method = m.get("method").and_then(Value::as_str).map(str::to_string);
            match (method, m.contains_key("id")) {
                (Some(method), true) => {
                    // Codex asks us something
                    let params = m.get("params").cloned().unwrap_or(Value::Null);
                    if let Some(result) = auto(&method, &params) {
                        let _ = self.send(&json!({"id": m["id"], "result": result})).await;
                    } else if ASK.contains(&method.as_str()) {
                        self.state.borrow_mut().asks.push((m["id"].clone(), Value::Object(m.clone())));
                        self.fan(&json!({"ask": m["id"], "method": method, "params": params}));
                    } else {
                        let _ = self.send(&json!({"id": m["id"], "error": {"code": -32601, "message": "not supported by AVS"}})).await;
                    }
                }
                (Some(method), false) => {
                    if NOTIFY.iter().any(|p| method.starts_with(p)) {
                        self.fan(&json!({"method": method, "params": m.get("params").cloned().unwrap_or(Value::Null)}));
                    }
                }
                (None, _) => {
                    let Some(id) = m.get("id").and_then(Value::as_u64) else { continue };
                    let Some(tx) = self.state.borrow_mut().pending.remove(&id) else { continue };
                    let r = match m.get("error") {
                        Some(e) => Err(rpc_error(e)),
                        None => Ok(m.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = tx.send(r);
                }
            }
        }
        if current(&self) {
            self.stopped("Codex stopped");
            self.state.borrow_mut().asks.clear();
            self.fan(&json!({"method": "avs/stopped", "params": {}}));
        }
    }

    pub async fn close(&self) {
        let _g = self.lock.lock().await;
        let proc = self.state.borrow().proc.clone();
        if let Some(p) = proc {
            p.stop(Duration::from_secs(5)).await;
            // the reader sees the end of stdout and tells the phones
            for _ in 0..50 {
                if self.state.borrow().pending.is_empty() && !p.running() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

/// The Codex tab's one connection: JSON requests in (answered by id), Codex's notifications and questions out.
pub fn socket(app: &Shared, req: &mut Req) -> Resp {
    let app = app.clone();
    http::upgrade(req, move |mut ws| async move {
        if app.codex.binary().is_none() {
            super::child::close_ws(&mut ws, 4404).await;
            return;
        }
        let initial: Vec<Value> = std::iter::once(json!({"method": "avs/status", "params": {"running": app.codex.running()}}))
            .chain(app.codex.pending_asks())
            .collect();
        let app2 = app.clone();
        super::child::socket(ws, &app.codex.subs, initial, false, move |mut rx, sub, reply| async move {
            let jobs = std::sync::Arc::new(tokio::sync::Semaphore::new(16));
            while let Some(Ok(msg)) = rx.next().await {
                let text = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
                    Message::Close(_) => break,
                    _ => continue,
                };
                let Ok(Value::Object(msg)) = serde_json::from_str::<Value>(&text) else { continue };
                if msg.contains_key("answer") && msg.get("result").is_some_and(Value::is_object) {
                    app2.codex.clone().answer(&msg["answer"], msg["result"].clone()).await;
                    continue;
                }
                let control = msg.get("control").and_then(Value::as_str).filter(|c| *c == "start" || *c == "stop").map(str::to_string);
                let rpc = msg.get("method").and_then(Value::as_str).map(str::to_string).filter(|_| msg.contains_key("id"));
                if control.is_none() && rpc.is_none() {
                    continue;
                }
                // RPC replies (including large thread histories) bypass the broadcast queue; at most 16 at a time.
                let Ok(permit) = jobs.clone().acquire_owned().await else { break };
                let (app3, reply, sub) = (app2.clone(), reply.clone(), sub.clone());
                tokio::task::spawn_local(async move {
                    let _permit = permit;
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let out = if let Some(c) = control {
                        let codex = app3.codex.clone();
                        let r = if c == "stop" {
                            codex.close().await;
                            Ok(())
                        } else {
                            codex.ensure().await
                        };
                        match r {
                            Ok(()) => json!({"id": id, "result": {"running": codex.running()}}),
                            Err(e) => json!({"id": id, "error": {"message": e.text()}}),
                        }
                    } else {
                        let method = rpc.unwrap_or_default();
                        let mut params = msg.get("params").cloned().filter(Value::is_object).unwrap_or_else(|| json!({}));
                        if method == "thread/start" {
                            let p = params.as_object_mut().expect("object");
                            p.entry("cwd").or_insert_with(|| json!(app3.codex.directory()));
                            p.entry("serviceName").or_insert(json!("avs"));
                        }
                        let r = if GUARDED.contains(&method.as_str()) {
                            let lock = store::restart_lock(false);
                            if lock.acquired() {
                                app3.codex.clone().call(&method, params).await
                            } else {
                                Err(Fail::Rpc("AVS is restarting. Try again after reconnecting.".into()))
                            }
                        } else {
                            app3.codex.clone().call(&method, params).await
                        };
                        match r {
                            Ok(v) => json!({"id": id, "result": v}),
                            Err(e) => json!({"id": id, "error": {"message": e.message()}}),
                        }
                    };
                    if reply.send(out).is_err() {
                        sub.close(); // a lost reply leaves the client waiting until it reconnects
                    }
                });
            }
        })
        .await;
    })
}

fn iso(at: f64) -> String {
    let secs = at.floor() as i64;
    let micros = ((at - at.floor()) * 1e6).round() as i64;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&secs, &mut tm) };
    let base = format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec);
    if micros > 0 { format!("{base}.{micros:06}+00:00") } else { format!("{base}+00:00") }
}

pub async fn route(app: &Shared, req: &mut Req, seg: &[&str], m: &Method) -> Resp {
    if app.codex.binary().is_none() {
        return error(404, "Codex is not installed on the PC");
    }
    let codex = app.codex.clone();
    match (seg, m) {
        (["threads"], &Method::GET) => {
            let data = match codex.call("thread/list", json!({"limit": 60})).await {
                Ok(r) => r.get("data").and_then(Value::as_array).cloned().unwrap_or_default(),
                Err(e) => return error(502, &format!("Could not reach Codex: {}", e.text())),
            };
            let mut data: Vec<Value> = data.into_iter().filter(|t| !store::truthy(t.get("ephemeral")) && !store::truthy(t.get("parentThreadId"))).collect();
            let updated = |t: &Value| t.get("updatedAt").and_then(Value::as_f64).unwrap_or(0.);
            if !data.is_empty() {
                let newest = data.iter().map(updated).fold(0., f64::max);
                let (days, hours) = app.keep_days();
                let cutoff = avs_chat::cutoff(store::now(), newest, days, hours);
                data.retain(|t| updated(t) >= cutoff);
            }
            let s = |t: &Value, k: &str| t.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
            let threads: Vec<Value> = data
                .iter()
                .map(|t| {
                    json!({"id": t["id"], "title": s(t, "name").or_else(|| s(t, "preview")).unwrap_or_else(|| "Codex chat".into()),
                           "cwd": s(t, "cwd").unwrap_or_default(), "updated": t.get("updatedAt").filter(|v| store::truthy(Some(v))).cloned().unwrap_or(json!(0)),
                           "busy": t["status"]["type"] == "active"})
                })
                .collect();
            json(json!({"threads": threads}))
        }
        (["usage"], &Method::GET) => {
            let r = match codex.call("account/rateLimits/read", json!({})).await {
                Ok(r) => r,
                Err(e) => return error(502, &format!("Could not reach Codex: {}", e.text())),
            };
            let rl = r.get("rateLimits").cloned().unwrap_or(Value::Null);
            let name = |mins: Option<f64>| match mins {
                Some(m) if m == 300. => "Session (5 hours)".to_string(),
                Some(m) if m == 10080. => "Week".to_string(),
                Some(m) if m != 0. => format!("{} hours", (m / 60.).round()),
                _ => "Limit".to_string(),
            };
            let mut limits = vec![];
            for key in ["primary", "secondary"] {
                let w = &rl[key];
                if store::truthy(Some(w)) {
                    let at = w.get("resetsAt").and_then(Value::as_f64).filter(|a| *a != 0.);
                    limits.push(json!({"name": name(w.get("windowDurationMins").and_then(Value::as_f64)), "percent": w.get("usedPercent").cloned().unwrap_or(Value::Null),
                                       "resets": at.map(iso)}));
                }
            }
            let credits = r.get("rateLimitResetCredits").cloned().unwrap_or(Value::Null);
            let free: Vec<&Value> = credits.get("credits").and_then(Value::as_array).into_iter().flatten().filter(|c| c["status"] == "available").collect();
            json(json!({"plan": rl.get("planType").and_then(Value::as_str).unwrap_or(""), "limits": limits,
                        "reached": store::truthy(rl.get("rateLimitReachedType")),
                        "resetCredits": credits.get("availableCount").cloned().unwrap_or(json!(0)),
                        "resetTitle": free.first().and_then(|c| c.get("title")).and_then(Value::as_str).unwrap_or("")}))
        }
        (["reset"], &Method::POST) => {
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            let key = text(&b, "key");
            if !(16..=64).contains(&key.len()) || !key.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
                return error(400, "A reset needs an attempt id");
            }
            match codex.call("account/rateLimitResetCredit/consume", json!({"idempotencyKey": key})).await {
                Ok(r) => json(json!({"outcome": r.get("outcome").and_then(Value::as_str).unwrap_or("")})),
                Err(e) => error(502, &format!("Codex could not use the reset: {}", e.text())),
            }
        }
        (["archive"], &Method::POST) => {
            let b = match req.object().await {
                Ok(b) => b,
                Err(r) => return r,
            };
            match codex.call("thread/archive", json!({"threadId": text(&b, "id")})).await {
                Ok(_) => http::ok(),
                Err(e) => error(400, &e.text()),
            }
        }
        _ => error(404, "Not Found"),
    }
}

pub fn text(b: &Map<String, Value>, k: &str) -> String {
    match b.get(k) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    }
}

impl Codex {
    pub async fn restart_idle(self: &Rc<Self>) -> Result<(), String> {
        if self.running() {
            let mut cursor = Value::Null;
            loop {
                let page = self.call("thread/loaded/list", json!({"cursor":cursor})).await.map_err(|e| e.message())?;
                for id in page["data"].as_array().ok_or("Missing loaded threads")? {
                    let r = self.call("thread/read", json!({"threadId":id,"includeTurns":false})).await.map_err(|e| e.message())?;
                    if r["thread"]["status"]["type"] != "idle" {
                        return Err("Codex has a non-idle thread. Wait for it to finish.".into());
                    }
                }
                cursor = page["nextCursor"].clone();
                if !store::truthy(Some(&cursor)) { break; }
            }
            if !self.pending_asks().is_empty() || !self.state.borrow().pending.is_empty() {
                return Err("Codex has outstanding requests".into());
            }
            self.close().await;
        }
        self.ensure().await.map_err(|e| e.message())
    }
}
