//! The small programs other tools run: Claude Code's hooks and sudo's askpass. None of them may ever get in the way: on
//! any error they end quietly and the tool goes on as it would without AVS.
use avs_chat::{net, store};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};

fn local(cfg: &store::Config) -> (String, String) {
    (format!("http://127.0.0.1:{}", cfg.port()), super::serve::devices::local_token(cfg))
}

async fn call(base: &str, token: &str, method: &str, path: &str, body: Option<&Value>, secs: u64) -> Option<Value> {
    let data = body.map(|b| serde_json::to_vec(b).unwrap_or_default()).unwrap_or_default();
    let headers = [("X-AVS-Token", token), ("Content-Type", "application/json")];
    let r = net::fetch(method, &format!("{base}{path}"), &headers, data, Duration::from_secs(secs)).await;
    if let (Err(e), Some(_)) = (&r, std::env::var_os("AVS_DEBUG")) {
        eprintln!("avs hook: {method} {path}: {e}");
    }
    let r = r.ok()?;
    if r.status >= 400 {
        return None;
    }
    Some(serde_json::from_slice(&r.body).unwrap_or(json!({})))
}

/// A short title and the details a person needs to decide.
fn describe(tool: &str, inp: &Value) -> (String, String) {
    let s = |k: &str| inp.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match tool {
        "Bash" => ("run a command?".into(), [s("description"), s("command")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n")),
        "Edit" | "Write" | "NotebookEdit" | "Read" => {
            let p = if s("file_path").is_empty() { s("notebook_path") } else { s("file_path") };
            (format!("{} a file?", tool.to_lowercase()), p)
        }
        "WebFetch" => ("fetch a web page?".into(), s("url")),
        _ => {
            let detail = String::from_utf8(store::pretty(inp)).unwrap_or_default();
            (format!("use {tool}?"), store::chars(&detail, 3000))
        }
    }
}

/// Claude Code hook: send a prompt that would wait on this PC to the AVS app, and answer it from there.
///
/// Wired in ~/.claude/settings.json for PermissionRequest (a permission prompt is about to show; in bypass mode only the
/// few things that still ask) and PreToolUse of AskUserQuestion. It posts the prompt to the local AVS server and waits.
/// The phone's answer becomes the hook's decision; "Answer on PC", no answer within AVS_CLAUDE_WAIT seconds (default
/// 900), or AVS not running all end the hook with no output, and Claude Code then shows its own prompt as usual.
pub async fn claude() -> Option<()> {
    if std::env::var("AVS_CODE").as_deref() == Ok("1") {
        return None; // a chat AVS Code runs: it answers its own prompts
    }
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).ok()?;
    let ev: Value = serde_json::from_str(&raw).ok()?;
    // While the hook waits, Claude Code shows no prompt of its own: only sessions run in bypass mode (the person is away,
    // driving it from the phone) are forwarded, unless AVS_CLAUDE_ALWAYS=1
    if ev["permission_mode"] != "bypassPermissions" && std::env::var("AVS_CLAUDE_ALWAYS").as_deref() != Ok("1") {
        return None;
    }
    let event = ev["hook_event_name"].as_str().unwrap_or("");
    let tool = ev["tool_name"].as_str().unwrap_or("");
    let inp = if ev["tool_input"].is_object() { ev["tool_input"].clone() } else { json!({}) };
    let cwd = ev["cwd"].as_str().filter(|c| !c.is_empty()).unwrap_or(".");
    let where_ = std::path::Path::new(cwd).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let session = match &ev["session_id"] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        v => v.to_string(),
    };
    let prompt = if event == "PermissionRequest" {
        let (title, detail) = describe(tool, &inp);
        json!({"kind": "permission", "title": title, "detail": detail, "where": where_, "session": session})
    } else if event == "PreToolUse" && tool == "AskUserQuestion" {
        if store::truthy(inp.get("answers")) {
            return None; // already answered
        }
        let qs = if inp["questions"].is_array() { inp["questions"].clone() } else { json!([]) };
        json!({"kind": "question", "questions": qs, "where": where_, "session": session})
    } else {
        return None;
    };
    let wait: f64 = std::env::var("AVS_CLAUDE_WAIT").ok().and_then(|v| v.parse().ok()).unwrap_or(900.);
    let (base, token) = local(&store::load_config(false));
    let pid = call(&base, &token, "POST", "/api/claude/ask", Some(&prompt), 10).await?["id"].as_str()?.to_string();

    let cancel = {
        let (base, token, pid) = (base.clone(), token.clone(), pid.clone());
        move || async move {
            let _ = call(&base, &token, "DELETE", &format!("/api/claude/{pid}"), None, 3).await;
        }
    };
    let end = Instant::now() + Duration::from_secs_f64(wait);
    let answer = {
        let poll = async {
            while Instant::now() < end {
                let s = (end - Instant::now()).as_secs_f64().clamp(1., 25.).round();
                match call(&base, &token, "GET", &format!("/api/claude/wait/{pid}?s={s:.0}"), None, 40).await {
                    None => tokio::time::sleep(Duration::from_secs(3)).await, // AVS restarting: try again until the deadline
                    Some(r) if r["state"] == "answered" => return Some(r["answer"].clone()),
                    Some(r) if r["state"] == "gone" => return Some(Value::Null),
                    Some(_) => {}
                }
            }
            None
        };
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok()?;
        tokio::select! {
            a = poll => a,
            _ = term.recv() => None,
            _ = tokio::signal::ctrl_c() => None,
        }
    };
    let Some(answer) = answer else {
        cancel().await;
        return None;
    };
    if answer.is_null() || store::truthy(answer.get("pc")) {
        return None;
    }
    let out = if event == "PermissionRequest" {
        let decision = if store::truthy(answer.get("allow")) {
            json!({"behavior": "allow"})
        } else {
            let note = answer["note"].as_str().filter(|n| !n.is_empty()).map(|n| format!(" {n}")).unwrap_or_default();
            json!({"behavior": "deny", "message": format!("Denied from the phone (AVS).{note}")})
        };
        json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}})
    } else {
        let mut updated = inp.clone();
        updated["answers"] = answer.get("answers").cloned().unwrap_or(json!({}));
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow",
                                      "permissionDecisionReason": "Answered from the phone (AVS)", "updatedInput": updated}})
    };
    println!("{out}");
    Some(())
}

/// Claude Code hook for AVS Code terminals (PostToolUse of Read, SessionStart): tells the session host what a tool just
/// did, so the phone can draw it inline. Only active in sessions AVS started (AVS_TERM_SESSION is set).
pub async fn term() -> Option<()> {
    let sid = std::env::var("AVS_TERM_SESSION").ok().filter(|s| !s.is_empty())?;
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw).ok()?;
    let ev: Value = serde_json::from_str(&raw).ok()?;
    let inp = if ev["tool_input"].is_object() { ev["tool_input"].clone() } else { json!({}) };
    let body = json!({"tool": ev["tool_name"], "input": inp, "cwd": ev["cwd"].as_str().unwrap_or(""),
                      "session_id": ev["session_id"].as_str().unwrap_or("")});
    let (base, token) = local(&store::load_config(false));
    call(&base, &token, "POST", &format!("/api/term/{sid}/event"), Some(&body), 3).await?;
    Some(())
}

/// SUDO_ASKPASS for AVS terminal sessions (bin/sudo sets it): asks AVS, which asks the phone, and prints the password
/// for sudo. Exits 1 (sudo then fails) on cancel, expiry, or when AVS cannot be reached.
pub fn askpass(prompt: Option<String>) -> i32 {
    let sid = std::env::var("AVS_TERM_SESSION").unwrap_or_default();
    let path = std::env::var("AVS_ASKPASS_SOCK").unwrap_or_default();
    if sid.is_empty() || path.is_empty() {
        return 1;
    }
    let ppid = std::os::unix::process::parent_id();
    let command = std::fs::read(format!("/proc/{ppid}/cmdline"))
        .map(|b| {
            let mut argv: Vec<String> = b.split(|&c| c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
            while argv.first().is_some_and(|a| a.ends_with("sudo") || a.starts_with('-')) {
                argv.remove(0); // the command sudo was asked to run, without sudo and its options
            }
            argv.join(" ")
        })
        .unwrap_or_default();
    let prompt = prompt.unwrap_or_else(|| "Password:".into());
    let reply = (|| -> std::io::Result<Value> {
        let mut s = std::os::unix::net::UnixStream::connect(&path)?;
        s.write_all(format!("{}\n", json!({"sid": sid, "prompt": prompt, "command": command})).as_bytes())?;
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line)?;
        Ok(serde_json::from_str(if line.trim().is_empty() { "{}" } else { &line })?)
    })();
    let Ok(reply) = reply else { return 1 };
    match reply.get("password").and_then(Value::as_str) {
        Some(pw) => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{pw}");
            let _ = out.flush();
            0
        }
        None => {
            if store::truthy(reply.get("cancel")) {
                // End the waiting sudo before it hears "no password": a failed conversation counts as a failed login
                // (pam_faillock locks the account after 3), but a sudo that is gone never records one. sudo's real uid is
                // ours, so it may be signalled; only our direct parent, and only when it is sudo.
                if std::fs::read_to_string(format!("/proc/{ppid}/comm")).is_ok_and(|c| c.trim() == "sudo") {
                    unsafe { libc::kill(ppid as i32, libc::SIGKILL) };
                }
            }
            1
        }
    }
}
