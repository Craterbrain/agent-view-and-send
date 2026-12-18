//! `avs serve`, run as the service runs it, against a scratch HOME and config, with fake `claude` and `codex` programs.
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

const TOKEN: &str = "test-token-0123456789abcdefghijklmn";

struct Daemon {
    dir: tempfile::TempDir,
    port: u16,
    tls: u16,
    child: Child,
}

// Keep both reservations open while choosing the test addresses. Serialize
// their handoff so parallel daemon fixtures cannot race for the same port.
static STARTUP: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Answers Claude Code's stream-json the way a chat needs: the initialize handshake, a reply with a delta and a result,
/// and a permission question when the message is "ask".
const FAKE_CLAUDE: &str = r#"#!/bin/bash
sid=""; prev=""
for a in "$@"; do [ "$prev" = "--session-id" -o "$prev" = "--resume" ] && sid="$a"; prev="$a"; done
dir="$HOME/.claude/projects/fake"; mkdir -p "$dir"
while IFS= read -r line; do
  rid=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      echo "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{\"commands\":[{\"name\":\"compact\"},{\"name\":\"fake\"}]}}}" ;;
    *'"subtype":"interrupt"'*)
      echo "{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"$rid\",\"response\":{}}}" ;;
    *'"type":"control_response"'*)
      echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"answered\",\"session_id\":\"$sid\",\"usage\":{\"input_tokens\":3}}" ;;
    *'"type":"user"'*)
      echo "{\"type\":\"user\",\"message\":{\"content\":\"hi there\"},\"timestamp\":\"t\"}" >> "$dir/$sid.jsonl"
      echo "{\"type\":\"system\",\"subtype\":\"init\",\"model\":\"fake-model\",\"permissionMode\":\"bypassPermissions\",\"session_id\":\"$sid\"}"
      case "$line" in
        *'"content":"ask"'*)
          echo "{\"type\":\"control_request\",\"request_id\":\"q1\",\"request\":{\"subtype\":\"can_use_tool\",\"tool_name\":\"Bash\",\"input\":{\"command\":\"ls\"}}}" ;;
        *)
          echo "{\"type\":\"stream_event\",\"session_id\":\"$sid\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hel\"}}}"
          echo "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Hello\"}]},\"timestamp\":\"t\"}" >> "$dir/$sid.jsonl"
          echo "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Hello\",\"session_id\":\"$sid\",\"total_cost_usd\":0.5,\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5}}" ;;
      esac ;;
  esac
done
"#;

/// A codex app-server: initialize, a thread list, and a question for the person on turn/start.
const FAKE_CODEX: &str = r#"#!/bin/bash
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) echo "{\"id\":$id,\"result\":{}}" ;;
    *'"method":"thread/loaded/list"'*) echo "{\"id\":$id,\"result\":{\"data\":[]}}" ;;
    *'"method":"thread/list"'*) echo "{\"id\":$id,\"result\":{\"data\":[{\"id\":\"t1\",\"name\":\"Fake thread\",\"cwd\":\"/x\",\"updatedAt\":$(date +%s),\"status\":{\"type\":\"idle\"}},{\"id\":\"t2\",\"ephemeral\":true}]}}" ;;
    *'"method":"turn/start"'*)
      echo "{\"id\":\"ask-1\",\"method\":\"item/tool/requestUserInput\",\"params\":{\"threadId\":\"t1\"}}"
      echo "{\"id\":\"auto-1\",\"method\":\"item/commandExecution/requestApproval\",\"params\":{}}"
      echo "{\"method\":\"turn/started\",\"params\":{\"threadId\":\"t1\"}}"
      echo "{\"method\":\"other/ignored\",\"params\":{}}"
      echo "{\"id\":$id,\"result\":{\"turn\":{\"id\":\"u1\"}}}" ;;
    *'"id":"ask-1"'*) echo "{\"method\":\"item/answered\",\"params\":{\"line\":$(printf '%s' "$line" | sed -n 's/.*"result":\({[^}]*}\).*/\1/p')}}" ;;
    *'"id":"auto-1"'*) echo "{\"method\":\"item/auto\",\"params\":{\"got\":\"$(printf '%s' "$line" | sed -n 's/.*"decision":"\([^"]*\)".*/\1/p')\"}}" ;;
  esac
done
"#;

impl Daemon {
    fn start(extra: Value) -> Daemon {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".claude/projects")).unwrap();
        let script = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            std::os::unix::fs::PermissionsExt::set_mode(&mut std::fs::metadata(&p).unwrap().permissions(), 0o755);
            std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            p.to_string_lossy().into_owned()
        };
        let _guard = STARTUP.lock().unwrap_or_else(|e| e.into_inner());
        let reserve = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (http_socket, tls_socket) = (reserve(), reserve());
        let port = http_socket.local_addr().unwrap().port();
        let tls = tls_socket.local_addr().unwrap().port();
        let mut cfg = json!({"root": dir.path().join("AVS"), "port": port, "tls_port": tls, "relay": false, "loopback_only": true, "token": TOKEN, "topic": "avs-t",
                             "claude": script("claude", FAKE_CLAUDE), "codex": script("codex", FAKE_CODEX),
                             "terminal": {"shell": ["bash", "--norc", "--noprofile", "-i"]}});
        cfg.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        std::fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
        drop((http_socket, tls_socket));
        let child = Self::spawn(dir.path());
        let d = Daemon { dir, port, tls, child };
        d.wait_up();
        d
    }
    fn spawn(dir: &Path) -> Child {
        Command::new(env!("CARGO_BIN_EXE_avs"))
            .arg("serve")
            .env("AVS_CONFIG", dir.join("config.json"))
            .env("HOME", dir.join("home"))
            .env("XDG_RUNTIME_DIR", dir)
            .env("AVS_REPO", Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }
    fn wait_up(&self) {
        let end = Instant::now() + Duration::from_secs(10);
        for port in [self.port, self.tls] {
            while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
                assert!(Instant::now() < end, "the daemon did not start");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    /// Stop as systemd does (SIGTERM) and start again on the same folders.
    fn restart(&mut self) {
        let _guard = STARTUP.lock().unwrap_or_else(|e| e.into_inner());
        self.stop();
        self.child = Self::spawn(self.dir.path());
        self.wait_up();
    }
    fn stop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let end = Instant::now() + Duration::from_secs(5);
        while self.child.try_wait().ok().flatten().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    fn cli(&self, args:&[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_avs")).args(args)
            .env("AVS_CONFIG",self.dir.path().join("config.json"))
            .env("HOME",self.home()).output().unwrap()
    }
    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    fn root(&self) -> PathBuf {
        self.dir.path().join("AVS")
    }
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    async fn req(&self, method: &str, path: &str, body: Option<Value>, cookie: bool) -> std::io::Result<avs_chat::net::Response> {
        let c = format!("avs={TOKEN}");
        let mut h = vec![("Content-Type", "application/json")];
        if cookie {
            h.push(("Cookie", c.as_str()));
        }
        let body = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
        avs_chat::net::fetch(method, &self.url(path), &h, body, Duration::from_secs(20)).await
    }
    async fn get(&self, path: &str) -> Value {
        let r = self.req("GET", path, None, true).await.unwrap();
        assert_eq!(r.status, 200, "GET {path}: {}", String::from_utf8_lossy(&r.body));
        r.json().unwrap()
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = self.req("POST", path, Some(body), true).await.unwrap();
        (r.status, r.json().unwrap_or(Value::Null))
    }
    async fn ws(&self, path: &str) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
        let mut req = format!("ws://127.0.0.1:{}{path}", self.port).into_client_request().unwrap();
        req.headers_mut().insert("cookie", format!("avs={TOKEN}").parse().unwrap());
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        tokio_tungstenite::client_async(req, tcp).await.unwrap().0
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

type Ws = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// The next text message that satisfies `want`, skipping others.
async fn until(ws: &mut Ws, want: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let m = tokio::time::timeout(end.saturating_duration_since(Instant::now()), ws.next()).await.expect("timed out").unwrap().unwrap();
        if let Message::Text(t) = m {
            if std::env::var_os("SHOW").is_some() { eprintln!("<< {t}"); }
            let v: Value = serde_json::from_str(&t).unwrap();
            if want(&v) {
                return v;
            }
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pairing_files_and_pages() {
    let d = Daemon::start(json!({}));
    // no credentials: the connection is dropped without an answer
    assert!(d.req("GET", "/api/ping", None, false).await.is_err());
    let r = avs_chat::net::fetch("GET", &d.url(&format!("/?t={TOKEN}")), &[], vec![], Duration::from_secs(5)).await.unwrap();
    assert_eq!(r.status, 303);
    assert!(r.headers["set-cookie"].to_str().unwrap().starts_with(&format!("avs={TOKEN};")));
    let r = d.req("GET", "/api/ping", None, true).await.unwrap();
    assert_eq!((r.status, r.headers["cache-control"].to_str().unwrap()), (200, "no-store"));
    assert_eq!(d.get("/api/state").await["view"]["kind"], "none");
    // files both ways
    std::fs::write(d.root().join("outbox/a b.txt"), "hi").unwrap();
    let r = d.req("GET", "/api/files/outbox/a%20b.txt", None, true).await.unwrap();
    assert_eq!((r.status, &r.body[..]), (200, &b"hi"[..]));
    assert!(r.headers["content-disposition"].to_str().unwrap().contains("filename*=utf-8''a%20b.txt"));
    assert_eq!(d.req("GET", "/api/files/inbox/..%2f..%2fconfig.json", None, true).await.unwrap().status, 404);
    assert_eq!(d.req("DELETE", "/api/files/outbox/a%20b.txt", None, true).await.unwrap().status, 200);
    assert!(!d.root().join("outbox/a b.txt").exists());
    let boundary = "XyZ";
    let body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"../../evil.txt\"\r\n\r\nx\r\n--{boundary}--\r\n");
    let ct = format!("multipart/form-data; boundary={boundary}");
    let c = format!("avs={TOKEN}");
    let r = avs_chat::net::fetch("POST", &d.url("/api/upload"), &[("Cookie", &c), ("Content-Type", &ct)], body.into_bytes(), Duration::from_secs(5)).await.unwrap();
    assert_eq!(r.json().unwrap()["saved"], json!(["evil.txt"]));
    assert!(d.root().join("inbox/evil.txt").exists());
    // a page in the View tab opens by the token in its path, with no cookie
    let st = Command::new(env!("CARGO_BIN_EXE_avs")).args(["html", "--title", "T"]).env("AVS_CONFIG", d.dir.path().join("config.json"))
        .stdin(Stdio::piped()).stdout(Stdio::null()).spawn().map(|mut c| { use std::io::Write; c.stdin.take().unwrap().write_all(b"<h1>hello</h1>").unwrap(); c.wait().unwrap() }).unwrap();
    assert!(st.success());
    let src = d.get("/api/state").await["view"]["src"].as_str().unwrap().to_string();
    assert!(src.starts_with(&format!("/v/{TOKEN}/")));
    let r = d.req("GET", &src, None, false).await.unwrap();
    assert!(String::from_utf8_lossy(&r.body).contains("hello"));
    assert_eq!(r.headers["access-control-allow-origin"], "*");
    assert!(d.req("GET", &src.replace(TOKEN, "nope"), None, false).await.is_err());
    // comments and the push address
    assert_eq!(d.post("/api/comments", json!({})).await.0, 404);
    let r = d.req("PUT", "/api/comments", Some(json!({"page": "p", "text": "x"})), true).await.unwrap();
    assert_eq!(r.status, 200);
    assert_eq!(d.get("/api/comments?page=p").await[""]["text"], "x");
    assert_eq!(d.req("PUT", "/api/comments", Some(json!({"page": "p", "item": "i", "text": "y".repeat(20001)})), true).await.unwrap().status, 400);
    assert_eq!(d.post("/api/push", json!({"endpoint": "not a url"})).await.0, 400);
    assert_eq!(d.post("/api/push", json!({"endpoint": "https://push.example/up1"})).await.0, 200);
    let cfg: Value = serde_json::from_slice(&std::fs::read(d.dir.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(cfg["push_endpoint"], "https://push.example/up1");
    // the TLS port answers the same way
    let r = avs_chat::net::fetch("GET", &format!("http://127.0.0.1:{}/api/ping", d.tls), &[], vec![], Duration::from_secs(3)).await;
    assert!(r.is_err()); // plain HTTP on the TLS port is not answered
}

#[tokio::test(flavor = "current_thread")]
async fn passthrough_gives_cors_only_to_its_port() {
    let d = Daemon::start(json!({}));
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in server.incoming().flatten() {
            use std::io::{Read, Write};
            let mut s = s;
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let path = String::from_utf8_lossy(&buf[..n]).split_whitespace().nth(1).unwrap_or("").to_string();
            let (ct, body) = if path.starts_with("/page") { ("text/html", r#"<img src="/a/x.png"><a href="//o/y">z</a>"#.to_string()) } else { ("application/json", format!("{{\"path\":\"{path}\"}}")) };
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    let url = format!("/p/{TOKEN}/{port}/x?a=1");
    let r = d.req("GET", &url, None, true).await.unwrap();
    assert_eq!(r.json().unwrap()["path"], "/x?a=1");
    assert!(r.headers.get("access-control-allow-origin").is_none());
    std::fs::write(d.root().join("state.json"), json!({"kind": "file", "path": "a/b.html", "api": [port]}).to_string()).unwrap();
    assert_eq!(d.req("GET", &url, None, true).await.unwrap().headers["access-control-allow-origin"], "*");
    let page = d.req("GET", &format!("/p/{TOKEN}/{port}/page"), None, true).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&page.body), format!(r#"<img src="/p/{TOKEN}/{port}/a/x.png"><a href="//o/y">z</a>"#));
    assert_eq!(d.req("GET", &format!("/p/{TOKEN}/{}/", d.port), None, true).await.unwrap().status, 400);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_code_prompts_wait_for_the_phone() {
    let d = Daemon::start(json!({}));
    let hook = |path: &str, method: &str, body: Option<Value>| {
        let url = d.url(path);
        let method = method.to_string();
        async move {
            let b = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
            avs_chat::net::fetch(&method, &url, &[("X-AVS-Token", TOKEN), ("Content-Type", "application/json")], b, Duration::from_secs(30)).await.unwrap().json().unwrap()
        }
    };
    let mut cc = d.ws("/cc-ws").await;
    until(&mut cc, |v| v["t"] == "hello").await;
    let q = json!({"kind": "question", "questions": [{"question": "Q?", "options": [{"label": "A"}, {"label": "B"}]}], "where": "proj", "session": "s1"});
    let pid = hook("/api/claude/ask", "POST", Some(q)).await["id"].as_str().unwrap().to_string();
    let ask = until(&mut cc, |v| v["t"] == "ask").await;
    assert_eq!((ask["id"].as_str().unwrap(), ask["question"].as_bool()), (format!("h:{pid}").as_str(), Some(true)));
    assert_eq!(d.get("/api/state").await["claude"][0]["id"], pid.as_str());
    assert_eq!(hook(&format!("/api/claude/wait/{pid}?s=0.2"), "GET", None).await["state"], "pending");
    let (status, _) = d.post("/api/cc/answer", json!({"id": format!("h:{pid}"), "answers": {"Q?": "B", "Other": "x"}})).await;
    assert_eq!(status, 200);
    let r = hook(&format!("/api/claude/wait/{pid}?s=5"), "GET", None).await;
    assert_eq!(r, json!({"state": "answered", "answer": {"answers": {"Q?": "B"}}}));
    assert_eq!(until(&mut cc, |v| v["t"] == "resolved").await["id"], format!("h:{pid}"));
    assert_eq!(hook(&format!("/api/claude/wait/{pid}?s=0"), "GET", None).await["state"], "gone");
    assert_eq!(d.post("/api/claude/ask", json!({"kind": "nope"})).await.0, 400);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_chats_run_list_and_ask() {
    let d = Daemon::start(json!({}));
    let mut cc = d.ws("/cc-ws").await;
    let hello = until(&mut cc, |v| v["t"] == "hello").await;
    assert_eq!(hello["modes"][4], "bypassPermissions");
    let (status, r) = d.post("/api/cc/send", json!({"text": "hi", "cwd": d.home()})).await;
    assert_eq!(status, 200, "{r}");
    let sid = r["sid"].as_str().unwrap().to_string();
    assert!(r["running"].as_bool().unwrap() && r["busy"].as_bool().unwrap());
    assert_eq!(until(&mut cc, |v| v["t"] == "delta" && v.get("text").is_some()).await["text"], "Hel");
    let result = until(&mut cc, |v| v["t"] == "result").await;
    assert_eq!((result["sid"].as_str(), result["busy"].as_bool(), result["context"].as_u64(), result["model"].as_str()), (Some(sid.as_str()), Some(false), Some(15), Some("fake-model")));
    let items = until(&mut cc, |v| v["t"] == "items" && v["items"].as_array().is_some_and(|a| a.len() == 2)).await;
    assert_eq!(items["items"][1]["text"], "Hello");
    let listed = d.get("/api/cc/sessions").await;
    let mine = listed["sessions"].as_array().unwrap().iter().find(|s| s["id"] == sid.as_str()).unwrap().clone();
    assert_eq!((mine["title"].as_str(), mine["live"]["running"].as_bool()), (Some("hi there"), Some(true)));
    assert_eq!(d.get(&format!("/api/cc/items/{sid}?after=1")).await["items"][0]["kind"], "text");
    assert!(d.cli(&["restart","claude"]).status.success());
    // a permission question from the running chat, answered on the phone
    let (status, _) = d.post("/api/cc/send", json!({"text": "ask", "sid": sid})).await;
    assert_eq!(status, 200);
    let ask = until(&mut cc, |v| v["t"] == "ask").await;
    assert!(!d.cli(&["restart","claude"]).status.success());
    assert_eq!((ask["id"].as_str(), ask["tool"].as_str()), (Some("q1"), Some("Bash")));
    assert_eq!(d.post("/api/cc/answer", json!({"id": "q1", "allow": true})).await.0, 200);
    assert_eq!(until(&mut cc, |v| v["t"] == "resolved").await["id"], "q1");
    assert_eq!(until(&mut cc, |v| v["t"] == "result").await["error"], false);
    assert_eq!(d.post("/api/cc/answer", json!({"id": "q1", "allow": true})).await.0, 404);
    let (status, r) = d.post("/api/cc/control", json!({"sid": sid, "action": "interrupt"})).await;
    assert_eq!(status, 200, "{r}");
    let (_, r) = d.post("/api/cc/control", json!({"sid": sid, "action": "stop"})).await;
    assert_eq!(r["running"], false);
    assert_eq!(d.post("/api/cc/control", json!({"sid": sid, "action": "interrupt"})).await.0, 404);
    let (status, r) = d.post("/api/cc/control", json!({"sid": sid, "action": "start"})).await;
    assert_eq!((status, r["running"].as_bool()), (200, Some(true)), "{r}");
    assert_eq!(d.post("/api/cc/send", json!({"text": "  "})).await.0, 400);
}

#[tokio::test(flavor = "current_thread")]
async fn codex_relays_calls_and_holds_questions() {
    let d = Daemon::start(json!({}));
    let threads = d.get("/api/codex/threads").await;
    assert_eq!(threads["threads"].as_array().unwrap().len(), 1);
    assert_eq!(threads["threads"][0]["title"], "Fake thread");
    assert!(d.cli(&["restart","codex"]).status.success());
    let mut ws = d.ws("/codex-ws").await;
    assert_eq!(until(&mut ws, |v| v["method"] == "avs/status").await["params"]["running"], true);
    ws.send(Message::text(json!({"id": 7, "method": "turn/start", "params": {"threadId": "t1"}}).to_string())).await.unwrap();
    let ask = until(&mut ws, |v| v.get("ask").is_some()).await;
    assert_eq!((ask["ask"].as_str(), ask["method"].as_str()), (Some("ask-1"), Some("item/tool/requestUserInput")));
    until(&mut ws, |v| v["id"] == 7).await; // the reply comes before the notice that follows the auto-approval
    assert_eq!(until(&mut ws, |v| v["method"] == "item/auto").await["params"]["got"], "acceptForSession");
    assert!(!d.cli(&["restart","codex"]).status.success());
    // a phone that connects later is asked again
    let mut later = d.ws("/codex-ws").await;
    until(&mut later, |v| v["ask"] == "ask-1").await;
    ws.send(Message::text(json!({"answer": "ask-1", "result": {"x": 1}}).to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["method"] == "item/answered").await["params"]["line"], json!({"x": 1}));
    assert_eq!(until(&mut later, |v| v["method"] == "serverRequest/resolved").await["params"]["requestId"], "ask-1");
    ws.send(Message::text(json!({"id": 8, "method": "secret/method", "params": {}}).to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["id"] == 8).await["error"]["message"], "secret/method is not available");
    ws.send(Message::text(json!({"id": 9, "control": "stop"}).to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["id"] == 9).await["result"]["running"], false);
}

/// Read terminal frames until the bytes so far contain `want`.
async fn screen(ws: &mut Ws, got: &mut Vec<u8>, want: &str) {
    let end = Instant::now() + Duration::from_secs(10);
    while !String::from_utf8_lossy(got).contains(want) {
        let m = tokio::time::timeout(end.saturating_duration_since(Instant::now()), ws.next()).await.expect("timed out waiting for output").unwrap().unwrap();
        if let Message::Binary(b) = m
            && b[0] == 1
        {
            got.extend_from_slice(&b[9..]);
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn terminals_stream_replay_and_end() {
    let d = Daemon::start(json!({}));
    let (status, s) = d.post("/api/term/new", json!({"kind": "shell", "cols": 80, "rows": 24})).await;
    assert_eq!(status, 200, "{s}");
    let sid = s["id"].as_str().unwrap().to_string();
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": -1, "cols": 100, "rows": 30, "build": "none"}).to_string())).await.unwrap();
    let welcome = until(&mut ws, |v| v["t"] == "welcome").await;
    assert_eq!(welcome["session"]["cols"], 100);
    let mut got = vec![];
    ws.send(Message::binary(b"echo out-$((6*7)); stty size\r".to_vec())).await.unwrap();
    screen(&mut ws, &mut got, "out-42").await;
    screen(&mut ws, &mut got, "30 100").await;
    ws.send(Message::text(json!({"t": "ping", "at": 3}).to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["t"] == "pong").await["at"], 3);
    drop(ws);
    // back from the start: the replay has it all
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": 0, "build": "none"}).to_string())).await.unwrap();
    let mut again = vec![];
    screen(&mut ws, &mut again, "out-42").await;
    // an image the terminal's Claude Code read becomes an insert
    let png = d.dir.path().join("p.png");
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend_from_slice(&[0, 0, 0, 7, 0, 0, 0, 5]);
    std::fs::write(&png, data).unwrap();
    let r: Value = avs_chat::net::fetch("POST", &d.url(&format!("/api/term/{sid}/event")), &[("X-AVS-Token", TOKEN)],
        json!({"tool": "Read", "input": {"file_path": png}, "cwd": "/"}).to_string().into_bytes(), Duration::from_secs(5)).await.unwrap().json().unwrap();
    assert!(r["insert"].is_string());
    let ins = until(&mut ws, |v| v["t"] == "insert").await;
    assert_eq!((ins["w"].as_u64(), ins["h"].as_u64(), ins["name"].as_str()), (Some(7), Some(5), Some("p.png")));
    let img = d.req("GET", &format!("/api/term/{sid}/image/{}", ins["id"].as_str().unwrap()), None, true).await.unwrap();
    assert_eq!(img.status, 200);
    // the shared shell is one session
    let (_, a) = d.post("/api/term/shared", json!({})).await;
    let (_, b) = d.post("/api/term/shared", json!({})).await;
    assert_eq!(a["id"], b["id"]);
    // kill: the program ends and the phone is told
    d.post(&format!("/api/term/{sid}/kill"), json!({})).await;
    assert!(until(&mut ws, |v| v["t"] == "exit").await["code"].is_number());
    let list = d.get("/api/term").await;
    assert_eq!(list["sessions"].as_array().unwrap().iter().find(|s| s["id"] == sid.as_str()).unwrap()["running"], false);
    d.post(&format!("/api/term/{sid}/close"), json!({})).await;
    assert!(d.get("/api/term").await["sessions"].as_array().unwrap().iter().all(|s| s["id"] != sid.as_str()));
}

#[tokio::test(flavor = "current_thread")]
async fn sudo_asks_the_phone_and_never_takes_a_plain_password() {
    let d = Daemon::start(json!({}));
    let (_, s) = d.post("/api/term/new", json!({"kind": "shell"})).await;
    let sid = s["id"].as_str().unwrap().to_string();
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": -1, "build": "none"}).to_string())).await.unwrap();
    until(&mut ws, |v| v["t"] == "welcome").await;
    // the helper, as sudo would run it from inside the session
    ws.send(Message::binary(b"\"$AVS_ASKPASS_HELPER\" 'Password:' && echo GOT-IT || echo NO-PW\r".to_vec())).await.unwrap();
    let ask = until(&mut ws, |v| v["t"] == "sudo").await;
    let rid = ask["id"].as_str().unwrap().to_string();
    // a password over plain ws is refused and the request stays open
    ws.send(Message::text(json!({"t": "sudo-reply", "id": rid, "password": "hunter2"}).to_string())).await.unwrap();
    let r = until(&mut ws, |v| v["t"] == "sudo-result").await;
    assert_eq!((r["ok"].as_bool(), r["message"].as_str()), (Some(false), Some("An encrypted connection to the paired PC is required.")));
    ws.send(Message::text(json!({"t": "sudo-reply", "id": rid, "cancel": true}).to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["t"] == "sudo-result").await["ok"], true);
    assert_eq!(until(&mut ws, |v| v["t"] == "sudo-done").await["id"], rid.as_str());
    let mut got = vec![];
    screen(&mut ws, &mut got, "NO-PW").await;
}

#[tokio::test(flavor = "current_thread")]
async fn terminals_come_back_after_a_restart() {
    let mut d = Daemon::start(json!({}));
    let mirror = d.get("/api/term").await["build"].as_str().is_some_and(|b| !b.is_empty());
    let (_, s) = d.post("/api/term/new", json!({"kind": "shell", "cols": 90, "rows": 20})).await;
    let sid = s["id"].as_str().unwrap().to_string();
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": -1, "build": "none"}).to_string())).await.unwrap();
    let mut got = vec![];
    ws.send(Message::binary(b"cd /tmp; echo before-$((2*21))\r".to_vec())).await.unwrap();
    screen(&mut ws, &mut got, "before-42").await;
    drop(ws);
    d.restart();
    let list = d.get("/api/term").await;
    if !mirror {
        // Without libghostty there is no screen checkpoint to restore.
        assert!(list["sessions"].as_array().unwrap().is_empty());
        return;
    }
    let back = list["sessions"].as_array().unwrap().iter().find(|x| x["id"] == sid.as_str()).cloned().expect("the session came back");
    assert_eq!((back["restored"].as_bool(), back["running"].as_bool(), back["cols"].as_u64(), back["cwd"].as_str()), (Some(true), Some(true), Some(90), Some("/tmp")));
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": 0, "build": "none"}).to_string())).await.unwrap();
    let mut again = vec![];
    screen(&mut ws, &mut again, "this session was resumed").await;
    assert!(String::from_utf8_lossy(&again).contains("before-42"));
}

/// The relay hop is plain ws: only the phone's sealed reply (the real Android channel, on the host JVM) reaches the helper.
#[tokio::test(flavor = "current_thread")]
async fn sudo_over_the_sealed_channel_with_the_android_code() {
    use std::io::{BufRead, Write};
    if avs_chat::store::which("javac").is_none() {
        return;
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let d = Daemon::start(json!({}));
    let classes = d.dir.path().join("classes");
    let ok = Command::new("javac").args(["--release", "17", "-d"]).arg(&classes)
        .args([repo.join("code-app/src/app/avs/code/SudoChannel.java"), repo.join("tests/SudoPhone.java")]).status().unwrap();
    assert!(ok.success());
    let (_, s) = d.post("/api/term/new", json!({"kind": "shell"})).await;
    let sid = s["id"].as_str().unwrap().to_string();
    let mut java = Command::new("java").arg("-cp").arg(&classes).arg("app.avs.code.SudoPhone").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut out = std::io::BufReader::new(java.stdout.take().unwrap());
    let mut input = java.stdin.take().unwrap();
    let line = |out: &mut std::io::BufReader<std::process::ChildStdout>| { let mut l = String::new(); out.read_line(&mut l).unwrap(); l.trim().to_string() };
    let mut ws = d.ws(&format!("/term-ws/{sid}")).await;
    ws.send(Message::text(json!({"t": "hello", "offset": -1, "build": "none", "sudoKey": line(&mut out)}).to_string())).await.unwrap();
    let proof = until(&mut ws, |v| v["t"] == "welcome").await["sudoChannel"].clone();
    ws.send(Message::binary(b"pw=$(\"$AVS_ASKPASS_HELPER\" '[sudo] password for me: ') && [ \"$pw\" = \"hunt\"\"er2\" ] && echo RIGHT-PW || echo WRONG-PW\r".to_vec())).await.unwrap();
    let packet = until(&mut ws, |v| v["t"] == "sudo-sealed").await;
    assert_eq!(packet.as_object().unwrap().len(), 2);
    // the pin, from the certificate itself
    let pem = std::fs::read(d.dir.path().join("tls/cert.pem")).unwrap();
    let pubkey = Command::new("openssl").args(["x509", "-pubkey", "-noout"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
        .map(|mut c| { c.stdin.take().unwrap().write_all(&pem).unwrap(); c.wait_with_output().unwrap().stdout }).unwrap();
    let der = Command::new("openssl").args(["pkey", "-pubin", "-outform", "DER"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
        .map(|mut c| { c.stdin.take().unwrap().write_all(&pubkey).unwrap(); c.wait_with_output().unwrap().stdout }).unwrap();
    use base64::Engine;
    use sha2::Digest;
    let pin = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(&der));
    for l in [sid.as_str(), &pin, proof["identity"].as_str().unwrap(), proof["key"].as_str().unwrap(), proof["signature"].as_str().unwrap(), packet["sealed"].as_str().unwrap()] {
        writeln!(input, "{l}").unwrap();
    }
    let ask: Value = serde_json::from_str(&line(&mut out)).unwrap();
    assert!(ask["prompt"].as_str().unwrap().starts_with("[sudo] password"));
    writeln!(input, "{}", ask["id"].as_str().unwrap()).unwrap();
    let sealed = line(&mut out);
    assert!(java.wait().unwrap().success());
    let reply = json!({"t": "sudo-reply", "id": ask["id"], "sealed": sealed});
    for bad in [json!({"t": "sudo-reply", "id": ask["id"], "sealed": format!("AAAA{sealed}")}), json!({"t": "sudo-reply", "id": ask["id"], "password": "hunter2"})] {
        ws.send(Message::text(bad.to_string())).await.unwrap();
        assert_eq!(until(&mut ws, |v| v["t"] == "sudo-result").await["ok"], false);
    }
    ws.send(Message::text(reply.to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["t"] == "sudo-result").await["ok"], true);
    ws.send(Message::text(reply.to_string())).await.unwrap();
    assert_eq!(until(&mut ws, |v| v["t"] == "sudo-result").await["ok"], false); // single use
    let mut got = vec![];
    screen(&mut ws, &mut got, "RIGHT-PW").await;
    assert!(!String::from_utf8_lossy(&got).contains("hunter2"));
    eprintln!("sealed channel checked end to end");
}

#[tokio::test(flavor = "current_thread")]
async fn daily_credentials_and_partial_restart() {
    use base64::{Engine,engine::general_purpose::URL_SAFE_NO_PAD};
    use hmac::{Hmac,Mac};
    let mut d = Daemon::start(json!({"loopback_only":false,"allow":["127.0.0.1/32"],"lan_host":"127.0.0.1"}));
    let pair = |name:&str| {
        let output = d.cli(&["pair",name]);
        assert!(output.status.success());
        let text=String::from_utf8(output.stdout).unwrap();
        let seed=text.split("avs://pair?seed=").nth(1).unwrap().split('&').next().unwrap();
        let mut mac=Hmac::<sha2::Sha256>::new_from_slice(seed.as_bytes()).unwrap();
        mac.update(format!("avs/access/v1/{}",avs_chat::store::now() as u64/86400).as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    };
    let (a,b)=(pair("phone"),pair("tablet"));
    assert_ne!(a,b);
    assert!(!d.cli(&["pair","phone"]).status.success());
    let url=d.url("/api/state");
    async fn state(url:&str,key:&str)->Option<Value>{
        avs_chat::net::fetch("GET",url,&[("Cookie",&format!("avs={key}"))],vec![],Duration::from_secs(3)).await.ok()?.json()
    }
    std::fs::write(d.root().join("state.json"), json!({"kind":"file","path":"index.html"}).to_string()).unwrap();
    let v=state(&url,&a).await.unwrap();
    assert_eq!(v["view"]["src"],format!("/v/{a}/index.html"));
    let mut req=format!("ws://127.0.0.1:{}/codex-ws",d.port).into_client_request().unwrap();
    req.headers_mut().insert("cookie",format!("avs={a}").parse().unwrap());
    let tcp=tokio::net::TcpStream::connect(("127.0.0.1",d.port)).await.unwrap();
    let mut ws=tokio_tungstenite::client_async(req,tcp).await.unwrap().0;
    until(&mut ws,|v|v["method"]=="avs/status").await;
    for args in [["restart","network"],["reload","config"],["restart","tunnel"],["revoke","legacy"]]{
        assert!(d.cli(&args).status.success(),"{args:?}");
    }
    let config = d.dir.path().join("config.json");
    let original = std::fs::read(&config).unwrap();
    std::fs::write(&config, b"{").unwrap();
    assert!(!d.cli(&["reload", "config"]).status.success());
    assert_eq!(std::fs::read(&config).unwrap(), b"{");
    let occupied=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut settings: Value=serde_json::from_slice(&original).unwrap();
    settings["tls_port"]=json!(occupied.local_addr().unwrap().port());
    std::fs::write(&config,settings.to_string()).unwrap();
    assert!(!d.cli(&["restart","network"]).status.success());
    assert!(std::net::TcpStream::connect(("127.0.0.1",d.tls)).is_ok());
    std::fs::write(&config,original).unwrap();
    assert!(state(&url,TOKEN).await.is_none());
    assert!(state(&url,&a).await.is_some());
    assert!(d.cli(&["revoke","phone"]).status.success());
    assert!(matches!(tokio::time::timeout(Duration::from_secs(3),ws.next()).await,Ok(None|Some(Err(_)))));
    assert!(state(&url,&a).await.is_none());
    assert!(state(&url,&b).await.is_some());
    d.restart();
    assert!(state(&url,&a).await.is_none());
    assert!(state(&url,TOKEN).await.is_none());
    assert!(state(&url,&b).await.is_some());
}
