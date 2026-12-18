//! Local restart coordinator. The worker runs outside avs.service (a transient systemd unit) so the requesting turn can finish.
use avs_chat::{claude, store};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

pub struct Blocked(pub String);
type R<T> = Result<T, Blocked>;

fn blocked<T>(s: impl Into<String>) -> R<T> {
    Err(Blocked(s.into()))
}

impl<E: std::fmt::Display> From<E> for Blocked {
    fn from(e: E) -> Self {
        Blocked(e.to_string())
    }
}

pub fn service_pid() -> R<String> {
    let out = Command::new("systemctl").args(["--user", "show", "avs.service", "-p", "MainPID", "--value"]).output()?;
    let pid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || pid.parse::<u64>().map_or(true, |p| p < 1) {
        return blocked("AVS is not running.");
    }
    Ok(pid)
}

/// Include detached commands still in AVS's systemd group, even after a turn ended.
fn background_jobs(pid: &str, own: &str) -> R<Vec<String>> {
    let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let group = cg.split("0::").nth(1).and_then(|s| s.lines().next()).unwrap_or("").to_string();
    if !group.ends_with("/avs.service") {
        return blocked("Cannot identify the AVS service group.");
    }
    let procs = std::fs::read_to_string(Path::new("/sys/fs/cgroup").join(group.trim_start_matches('/')).join("cgroup.procs"))?;
    let mut jobs = std::collections::BTreeSet::new();
    for proc in procs.split_whitespace() {
        let Ok(env) = std::fs::read(format!("/proc/{proc}/environ")) else { continue };
        for entry in env.split(|&b| b == 0) {
            if let Some(thread) = entry.strip_prefix(b"CODEX_THREAD_ID=") {
                let thread = String::from_utf8_lossy(thread).into_owned();
                if !thread.is_empty() && thread != own {
                    jobs.insert(format!("Codex {} has a running command", short(&thread)));
                }
            }
        }
    }
    Ok(jobs.into_iter().collect())
}

fn short(s: &str) -> &str {
    &s[..s.char_indices().nth(12).map_or(s.len(), |(i, _)| i)]
}

type Ws = tokio_tungstenite::WebSocketStream<TcpStream>;

pub struct Local {
    port: u16,
    token: String,
    claude: bool,
}

async fn recv(ws: &mut Ws, limit: Duration) -> R<Value> {
    loop {
        let m = tokio::time::timeout(limit, ws.next()).await.map_err(|_| Blocked("timed out".into()))?;
        match m {
            Some(Ok(Message::Text(t))) => return Ok(serde_json::from_str(&t)?),
            Some(Ok(Message::Binary(b))) => return Ok(serde_json::from_slice(&b)?),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return blocked(e.to_string()),
            None => return blocked("AVS closed the connection"),
        }
    }
}

impl Local {
    pub fn new(cfg: &store::Config) -> Self {
        let claude = store::which(if cfg.str("claude").is_empty() { "claude" } else { cfg.str("claude") }).is_some();
        Local { port: cfg.port(), token: super::serve::devices::local_token(cfg), claude }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>, secs: u64) -> R<Value> {
        let url = format!("http://127.0.0.1:{}{path}", self.port);
        let cookie = format!("avs={}", self.token);
        let mut headers = vec![("Cookie", cookie.as_str())];
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let body = body.map(|b| serde_json::to_vec(&b).unwrap_or_default()).unwrap_or_default();
        let r = avs_chat::net::fetch(method, &url, &headers, body, Duration::from_secs(secs)).await?;
        if r.status >= 400 {
            return blocked(format!("HTTP Error {}: {}", r.status, String::from_utf8_lossy(&r.body).trim()));
        }
        r.json().ok_or_else(|| Blocked("AVS sent something that is not JSON".into()))
    }

    pub async fn get(&self, path: &str) -> R<Value> {
        self.call("GET", path, None, 10).await
    }

    async fn socket(&self, path: &str) -> R<Ws> {
        let mut req = format!("ws://127.0.0.1:{}{path}", self.port).into_client_request()?;
        req.headers_mut().insert("cookie", format!("avs={}", self.token).parse()?);
        let fut = async {
            let tcp = TcpStream::connect(("127.0.0.1", self.port)).await?;
            let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default().max_message_size(Some(32 << 20));
            let (ws, _) = tokio_tungstenite::client_async_with_config(req, tcp, Some(config)).await?;
            Ok::<_, Blocked>(ws)
        };
        tokio::time::timeout(Duration::from_secs(8), fut).await.map_err(|_| Blocked("timed out".into()))?
    }

    pub async fn codex(&self) -> R<Option<Codex>> {
        if !store::truthy(self.get("/api/state").await?.get("codex")) {
            return Ok(None);
        }
        Ok(Some(Codex { ws: self.socket("/codex-ws").await?, number: 0 }))
    }

    async fn claude_snapshot(&self) -> R<Value> {
        let mut ws = self.socket("/cc-ws").await?;
        let v = recv(&mut ws, Duration::from_secs(10)).await;
        let _ = ws.close(None).await;
        v
    }

    async fn claude_status(&self, sid: &str) -> R<bool> {
        let snap = self.claude_snapshot().await?;
        let chat = chats(&snap).into_iter().find(|c| c["sid"] == sid);
        let Some(chat) = chat.filter(|c| store::truthy(c.get("running"))) else {
            return blocked("The requesting Claude chat is no longer running in AVS.");
        };
        if waiting(&snap).contains(&sid.to_string()) {
            return blocked("Claude is waiting for a response.");
        }
        Ok(store::truthy(chat.get("busy")))
    }

    /// The chat's session now: a /clear moves a running chat to a new session id, but the process keeps the
    /// AVS_CLAUDE_SESSION_ID it was started with.
    async fn current_claude(&self, sid: &str) -> R<String> {
        for chat in chats(&self.claude_snapshot().await?) {
            let was = chat.get("was").and_then(Value::as_array).is_some_and(|w| w.iter().any(|x| x == sid));
            if chat["sid"] == sid || was {
                return Ok(chat["sid"].as_str().unwrap_or(sid).to_string());
            }
        }
        Ok(sid.to_string())
    }

    async fn compact_claude(&self, sid: &str) -> R<()> {
        let r = self.call("POST", "/api/cc/control", Some(json!({"sid": sid, "action": "compact"})), 320).await?;
        if !store::truthy(r.get("ok")) || r["sid"] != sid || claude::compacted_boundary(sid).is_none() {
            return blocked("Could not confirm a saved Claude summary.");
        }
        Ok(())
    }

    async fn other_work(&self, exclude_claude: &str) -> R<Vec<String>> {
        let mut reasons = vec![];
        if store::truthy(self.get("/api/state").await?.get("claude")) {
            reasons.push("Claude is waiting for a response".to_string());
        }
        let terms = self.get("/api/term").await?;
        for t in terms.get("sessions").and_then(Value::as_array).into_iter().flatten() {
            if store::truthy(t.get("running")) {
                // Terminal restoration replays the display, but cannot resume an arbitrary program.
                let state = if store::truthy(t.get("sudo")) { "waiting for sudo" } else { "running, interruption safety unknown" };
                reasons.push(format!("{} terminal {} is {state}", t["kind"].as_str().unwrap_or(""), t["id"].as_str().unwrap_or("")));
            }
        }
        if !self.claude {
            return Ok(reasons);
        }
        let snap = self.claude_snapshot().await?;
        let waiting = waiting(&snap);
        for chat in chats(&snap) {
            let sid = chat["sid"].as_str().unwrap_or("").to_string();
            if waiting.contains(&sid) {
                reasons.push(format!("Claude {} is waiting for a response", short(&sid)));
            } else if store::truthy(chat.get("busy")) {
                if sid != exclude_claude {
                    reasons.push(format!("Claude {} is busy", short(&sid)));
                }
            } else if store::truthy(chat.get("running"))
                && self.get(&format!("/api/cc/procs/{sid}")).await?.get("count").and_then(Value::as_u64).unwrap_or(0) > 0
            {
                reasons.push(format!("Claude {} has a running command", short(&sid)));
            }
        }
        Ok(reasons)
    }
}

fn chats(snap: &Value) -> Vec<Value> {
    snap.get("chats").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn waiting(snap: &Value) -> Vec<String> {
    snap.get("waiting").and_then(Value::as_array).map(|w| w.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

pub struct Codex {
    ws: Ws,
    number: u64,
}

impl Codex {
    async fn rpc(&mut self, method: &str, params: Value, mut event: impl FnMut(&Value) -> R<()>) -> R<Value> {
        self.number += 1;
        let msg = json!({"id": self.number, "method": method, "params": params});
        self.ws.send(Message::text(msg.to_string())).await?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let m = recv(&mut self.ws, deadline.saturating_duration_since(Instant::now())).await?;
            if m.get("id") == Some(&json!(self.number)) {
                if let Some(e) = m.get("error") {
                    return blocked(e.get("message").and_then(Value::as_str).unwrap_or("Codex error"));
                }
                return Ok(m.get("result").cloned().unwrap_or(Value::Null));
            }
            event(&m)?;
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> R<Value> {
        self.rpc(method, params, |_| Ok(())).await
    }

    async fn status(&mut self, sid: &str) -> R<Value> {
        let r = self.call("thread/read", json!({"threadId": sid, "includeTurns": false})).await?;
        Ok(r["thread"]["status"].clone())
    }

    async fn pages(&mut self, method: &str, params: Value) -> R<Vec<Value>> {
        let mut out = vec![];
        let mut cursor = Value::Null;
        loop {
            let mut p = params.clone();
            p["cursor"] = cursor;
            p["limit"] = json!(100);
            let page = self.call(method, p).await?;
            out.extend(page.get("data").and_then(Value::as_array).cloned().unwrap_or_default());
            cursor = page.get("nextCursor").cloned().unwrap_or(Value::Null);
            if !store::truthy(Some(&cursor)) {
                return Ok(out);
            }
        }
    }

    async fn loaded(&mut self) -> R<Vec<(String, Value)>> {
        match self.pages("thread/loaded/list", json!({})).await {
            Ok(ids) => {
                let mut out = vec![];
                for id in ids {
                    let id = id.as_str().unwrap_or("").to_string();
                    let st = self.status(&id).await?;
                    out.push((id, st));
                }
                Ok(out)
            }
            Err(Blocked(e)) if e == "thread/loaded/list is not available" => {
                // Upgrade from the previous bridge. Include children and all pages, not just recent chats.
                let sources = ["cli", "vscode", "exec", "appServer", "subAgent", "subAgentReview", "subAgentCompact",
                    "subAgentThreadSpawn", "subAgentOther", "unknown"];
                let mut out = vec![];
                for archived in [false, true] {
                    for t in self.pages("thread/list", json!({"sourceKinds": sources, "archived": archived})).await? {
                        if t["status"]["type"] != "notLoaded" {
                            out.push((t["id"].as_str().unwrap_or("").to_string(), t["status"].clone()));
                        }
                    }
                }
                Ok(out)
            }
            Err(e) => Err(e),
        }
    }

    async fn already_compacted(&mut self, sid: &str) -> R<bool> {
        // Summary views omit tool calls and may hide activity after an automatic compaction.
        let turns = self
            .call("thread/turns/list", json!({"threadId": sid, "sortDirection": "desc", "limit": 1, "itemsView": "full"}))
            .await?;
        let Some(latest) = turns["data"].as_array().and_then(|d| d.first()).cloned() else { return Ok(false) };
        let items = latest.get("items").and_then(Value::as_array).cloned().unwrap_or_default();
        Ok(latest["status"] == "completed"
            && latest["itemsView"] == "full"
            && items.last().is_some_and(|i| i["type"] == "contextCompaction"))
    }

    async fn compact(&mut self, sid: &str) -> R<()> {
        // The RPC only acknowledges submission. Require a compaction item AND its successful turn end.
        let seen = std::cell::RefCell::new((std::collections::HashSet::new(), std::collections::HashSet::new()));
        let event = |m: &Value| compaction_event(sid, m, &mut seen.borrow_mut());
        self.rpc("thread/compact/start", json!({"threadId": sid}), event).await?;
        let deadline = Instant::now() + Duration::from_secs(300);
        while seen.borrow().0.is_disjoint(&seen.borrow().1) {
            let m = recv(&mut self.ws, deadline.saturating_duration_since(Instant::now())).await?;
            compaction_event(sid, &m, &mut seen.borrow_mut())?;
        }
        Ok(())
    }
}

type Turns = (std::collections::HashSet<String>, std::collections::HashSet<String>);

/// Notes compaction items (0) and finished turns (1) of one thread.
fn compaction_event(sid: &str, m: &Value, (marked, finished): &mut Turns) -> R<()> {
    let p = m.get("params").cloned().unwrap_or(Value::Null);
    if p["threadId"] != sid {
        return Ok(());
    }
    let method = m["method"].as_str().unwrap_or("");
    if method == "thread/compacted" || (method == "item/completed" && p["item"]["type"] == "contextCompaction") {
        marked.insert(p["turnId"].to_string());
    }
    if method == "turn/completed" {
        if p["turn"]["status"] != "completed" {
            return blocked("Compaction did not complete successfully.");
        }
        finished.insert(p["turn"]["id"].to_string());
    }
    Ok(())
}

fn claude_id(own: &str) -> &str {
    own.strip_prefix("claude:").unwrap_or("")
}

async fn already_compacted(codex: &mut Option<Codex>, own: &str) -> R<bool> {
    let sid = claude_id(own);
    if !sid.is_empty() {
        return Ok(claude::compacted_boundary(sid).is_some());
    }
    match codex {
        Some(c) => c.already_compacted(own).await,
        None => Ok(false),
    }
}

async fn check(local: &Local, codex: &mut Option<Codex>, own: &str, pid: &str, last: bool) -> R<bool> {
    let claude = claude_id(own);
    let mut reasons = local.other_work(if last { "" } else { claude }).await?;
    reasons.extend(background_jobs(pid, own)?);
    let active = if claude.is_empty() { false } else { local.claude_status(claude).await? };
    if active && last {
        reasons.push("The requesting Claude chat is still active".into());
    }
    let states = match codex {
        Some(c) => c.loaded().await?,
        None => vec![],
    };
    for (sid, state) in &states {
        let kind = state["type"].as_str().unwrap_or("");
        if kind == "idle" {
            continue;
        }
        let flags: Vec<&str> = state.get("activeFlags").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        if sid == own && !last && kind == "active" && flags.is_empty() {
            continue;
        }
        reasons.push(format!("Codex {} is {kind} {}", short(sid), flags.join(" ")).trim().to_string());
    }
    if !own.is_empty() && claude.is_empty() && !states.iter().any(|(s, _)| s == own) {
        reasons.push("The requesting Codex thread is not loaded in AVS".into());
    }
    if !reasons.is_empty() {
        return blocked(format!("Restart blocked. {}.", reasons.join(". ")));
    }
    Ok(active || states.iter().any(|(s, st)| s == own && st["type"] == "active"))
}

async fn prepare(local: &Local, codex: &mut Option<Codex>, own: &str, pid: &str, compact: bool) -> R<()> {
    let claude = claude_id(own);
    let active = check(local, codex, own, pid, false).await?;
    if active {
        println!("Waiting for the requesting turn to finish.");
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let still = if claude.is_empty() {
                match codex {
                    Some(c) => c.status(own).await?["type"] == "active",
                    None => false,
                }
            } else {
                local.claude_status(claude).await?
            };
            if !still {
                break;
            }
            if Instant::now() >= deadline {
                return blocked("Requesting turn is still active. Restart cancelled.");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        reconnect(local, codex).await?;
        check(local, codex, own, pid, true).await?;
    }
    if compact && !own.is_empty() {
        if already_compacted(codex, own).await? {
            println!("Skipping compaction. The chat has not changed since its last compaction.");
        } else if !claude.is_empty() {
            println!("Compacting the requesting Claude chat.");
            local.compact_claude(claude).await?;
        } else if let Some(c) = codex {
            println!("Compacting the requesting Codex chat.");
            c.compact(own).await?;
        }
    }
    reconnect(local, codex).await?;
    check(local, codex, own, pid, true).await?;
    if service_pid()? != pid {
        return blocked("AVS already changed during the check.");
    }
    Ok(())
}

/// A fresh Codex socket after a long wait. Nothing reads the old one meanwhile, so its pings go unanswered and the
/// daemon may have closed it (uvicorn closes after 20 s + 20 s).
async fn reconnect(local: &Local, codex: &mut Option<Codex>) -> R<()> {
    if let Some(mut old) = codex.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), old.ws.close(None)).await;
    }
    *codex = local.codex().await?;
    Ok(())
}

fn systemctl_restart() -> R<()> {
    println!("Restarting AVS.");
    let ok = Command::new("systemctl").args(["--user", "restart", "avs.service"]).status()?.success();
    if !ok {
        return blocked("systemctl could not restart avs.service");
    }
    Ok(())
}

/// The phone apps' main paths answer: ping, state, the chat list, the terminal list and the chat socket's hello.
pub async fn health(cfg: &store::Config) -> R<()> {
    let local = Local::new(cfg);
    if local.get("/api/ping").await?["avs"] != 1 {
        return blocked("ping");
    }
    for path in ["/api/state", "/api/term", "/api/cc/sessions"] {
        local.get(path).await?;
    }
    if local.claude_snapshot().await?["t"] != "hello" {
        return blocked("no hello on /cc-ws");
    }
    Ok(())
}

// A cancelled control request can still be finishing on the old server.
// Wait briefly for its shared lock. Never bypass the final work and PID checks.
async fn handoff_lock<T>(mut acquire: impl FnMut() -> Option<T>, wait: Duration) -> R<T> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(lock) = acquire() {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            return blocked("A request is starting work. Try again when it finishes.");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub async fn worker(own: &str, mode: &str, pid: &str) -> R<()> {
    let local = Local::new(&store::load_config(false));
    if mode == "force" {
        systemctl_restart()?;
    } else {
        prepare(&local, &mut local.codex().await?, own, pid, mode == "compact").await?;
        // While doing the last scan, prevent a phone from starting another turn in a chat already checked.
        let lock = handoff_lock(|| {
            let lock = store::restart_lock(true);
            lock.acquired().then_some(lock)
        }, Duration::from_secs(5)).await?;
        check(&local, &mut local.codex().await?, own, pid, true).await?;
        if service_pid()? != pid {
            return blocked("AVS has already restarted.");
        }
        systemctl_restart()?;
        drop(lock);
    }
    for _ in 0..45 {
        let up = matches!(service_pid(), Ok(p) if p != pid) && local.get("/api/ping").await.is_ok_and(|v| v["avs"] == 1);
        if up {
            println!("AVS restarted and ready.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    blocked("AVS did not become ready after restart.")
}

pub async fn request(cfg: &store::Config, check_only: bool, no_compact: bool, force: bool) -> R<()> {
    let mut sid = std::env::var("AVS_CLAUDE_SESSION_ID").unwrap_or_default();
    let mut own = if sid.is_empty() { std::env::var("CODEX_THREAD_ID").unwrap_or_default() } else { format!("claude:{sid}") };
    let mode = if force { "force" } else if no_compact { "skip" } else { "compact" };
    let pid = if force { "0".to_string() } else { service_pid()? };
    if force {
        println!("Forced restart will interrupt running work without compacting.");
        // An explicit override can supersede a job still waiting for the caller or compaction.
        let _ = Command::new("systemctl").args(["--user", "stop", "avs-guarded-restart.service"]).stderr(Stdio::null()).status();
    } else {
        let local = Local::new(cfg);
        if !sid.is_empty() {
            sid = local.current_claude(&sid).await?;
            own = format!("claude:{sid}");
        }
        let mut codex = local.codex().await?;
        let active = check(&local, &mut codex, &own, &pid, false).await?;
        if active {
            println!("The requesting turn will finish first.");
        }
        if own.is_empty() || no_compact {
            println!("No compaction scheduled.");
        } else if active {
            println!("Will check whether compaction is needed after this turn.");
        } else if already_compacted(&mut codex, &own).await? {
            println!("No changes since the last compaction. Would skip compaction.");
        } else if !sid.is_empty() {
            println!("Will compact the requesting Claude chat.");
        } else {
            println!("Will compact the requesting Codex chat.");
        }
        if check_only {
            println!("Checks passed. No restart requested.");
            return Ok(());
        }
    }
    // Waiting here for our own turn to complete would deadlock. A separate unit also survives AVS stopping.
    let exe = std::env::current_exe()?;
    let ok = Command::new("systemd-run")
        .args(["--user", "--collect", "--unit=avs-guarded-restart"])
        .arg(format!("--working-directory={}", store::repo_dir().display()))
        .arg(exe)
        .args(["__restart", &own, mode, &pid])
        .status()?
        .success();
    if !ok {
        return blocked("systemd-run could not queue the restart");
    }
    println!("Restart queued. Follow with journalctl --user -u avs-guarded-restart -f");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn transient_lock_contention_retries_but_persistent_contention_blocks() {
        let mut attempts = 0;
        let result = handoff_lock(|| {
            attempts += 1;
            (attempts == 2).then_some(42)
        }, Duration::from_secs(1)).await;
        assert!(matches!(result, Ok(42)));
        assert!(handoff_lock(|| None::<()>, Duration::ZERO).await.is_err());
    }
}
