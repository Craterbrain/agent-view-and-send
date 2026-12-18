//! The processes a chat's Claude Code has started (its Bash commands, background tasks, servers), for AVS Code's running
//! processes sheet, read from /proc; and typing a message into a Claude Code session already running elsewhere on this PC.
//! Only descendants of a chat's own `claude` process are ever listed or signalled.
use serde_json::{Value, json};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

fn clk_tck() -> f64 {
    unsafe { libc::sysconf(libc::_SC_CLK_TCK) as f64 }
}

fn page_size() -> f64 {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as f64 }
}

/// (ppid, utime+stime ticks, start ticks, rss pages) of a process.
fn stat(pid: u32) -> Option<(u32, u64, u64, u64)> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<&str> = raw.get(raw.rfind(')')? + 2..)?.split_whitespace().collect();
    let n = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok());
    Some((n(1)? as u32, n(11)? + n(12)?, n(19)?, n(21)?))
}

fn cmd(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| b.split(|&c| c == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

fn pids() -> Vec<u32> {
    std::fs::read_dir("/proc")
        .map(|rd| rd.flatten().filter_map(|e| e.file_name().to_str().and_then(|n| n.parse().ok())).collect())
        .unwrap_or_default()
}

fn children() -> HashMap<u32, Vec<u32>> {
    let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
    for p in pids() {
        if let Some(st) = stat(p) {
            kids.entry(st.0).or_default().push(p);
        }
    }
    kids
}

/// (pid, depth) of every process under root, parents before their children.
pub fn descendants(root: u32) -> Vec<(u32, usize)> {
    let kids = children();
    let mut out = vec![];
    let mut stack = vec![(root, 0)];
    while let Some((pid, depth)) = stack.pop() {
        let mut ks = kids.get(&pid).cloned().unwrap_or_default();
        ks.sort_unstable_by(|a, b| b.cmp(a));
        for k in ks {
            out.push((k, depth + 1));
            stack.push((k, depth + 1));
        }
    }
    out
}

/// The chat's `claude` process: the one AVS runs, else one started with this session id on the PC.
pub fn claude_pid(sid: &str, known: Option<u32>) -> Option<u32> {
    if let Some(k) = known
        && Path::new(&format!("/proc/{k}")).exists()
    {
        return Some(k);
    }
    pids().into_iter().find(|&p| {
        let c = cmd(p);
        c.contains(sid) && c.split(' ').next().unwrap_or("").contains("claude")
    })
}

/// A shell Claude Code started for a Bash command runs from Claude Code's shell snapshot.
fn is_command(cmd: &str) -> bool {
    cmd.contains("/shell-snapshots/")
}

/// Claude Code wraps each command as `zsh -c source <snapshot> ... && eval '<command>' && pwd -P >| ...`: the command.
fn shown(cmd: &str) -> String {
    if !is_command(cmd) {
        return cmd.to_string();
    }
    let Some(start) = cmd.find("&& eval '") else { return cmd.to_string() };
    let body = &cmd[start + 9..];
    let end = ["' < /dev/null && pwd -P", "' && pwd -P"].iter().filter_map(|t| body.rfind(t)).max();
    match end {
        Some(e) => body[..e].replace("'\"'\"'", "'").trim().to_string(),
        None => cmd.to_string(),
    }
}

/// Every command this chat's Claude Code is running and what each started; helpers it keeps (MCP servers) are left out.
pub fn listing(root: u32) -> Vec<Value> {
    let uptime: f64 = std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split_whitespace().next()?.parse().ok()).unwrap_or(0.);
    let (hz, page) = (clk_tck(), page_size());
    let mut out = vec![];
    let mut inside = false;
    for (pid, depth) in descendants(root) {
        let c = cmd(pid);
        if depth == 1 {
            inside = is_command(&c);
        }
        if !inside {
            continue;
        }
        let Some(st) = stat(pid) else { continue };
        if c.is_empty() {
            continue;
        }
        let age = (uptime - st.2 as f64 / hz).max(0.);
        let cpu = if age > 0. { (1000. * (st.1 as f64 / hz) / age).round() / 10. } else { 0. };
        out.push(json!({"pid": pid, "depth": depth, "command": avs_chat::store::chars(&shown(&c), 400), "seconds": age as u64,
                        "cpu": cpu, "mb": (st.3 as f64 * page / 1048576. * 10.).round() / 10.}));
    }
    out
}

/// SIGTERM to pid and everything under it, only when pid is under root.
pub fn stop(root: u32, pid: u32) -> bool {
    if !descendants(root).iter().any(|(p, _)| *p == pid) {
        return false;
    }
    for p in std::iter::once(pid).chain(descendants(pid).into_iter().map(|(q, _)| q)) {
        unsafe { libc::kill(p as i32, libc::SIGTERM) };
    }
    true
}

// ---- typing into a background session ------------------------------------------------------------------------------------
// Claude Code has no command for "send this text to session X", but `claude attach <id>` opens a background session's own
// terminal UI. We run it in a pseudo-terminal, paste the text (bracketed paste, so line breaks stay inside one message),
// press Enter, and close our client again; the session keeps running and takes the text as if it had been typed at the PC.

/// The short id `claude attach` takes, for a running background session with this transcript id.
pub fn background_id(sid: &str, binary: &Path) -> Option<String> {
    let mut child = std::process::Command::new(binary)
        .args(["agents", "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    let list: Vec<Value> = serde_json::from_str(if out.trim().is_empty() { "[]" } else { &out }).ok()?;
    list.iter()
        .find(|s| s["sessionId"] == sid && s["kind"] == "background" && s["id"].as_str().is_some_and(|i| !i.is_empty()))
        .and_then(|s| s["id"].as_str().map(str::to_string))
}

/// Control characters other than newline and tab never reach the terminal: a pasted Ctrl-C, ESC (which could end the
/// bracketed paste early), DEL or a C1 control would act on the UI instead of being text.
pub fn clean(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|&c| !matches!(c, '\x00'..='\x08' | '\x0b'..='\x1f' | '\x7f' | '\u{80}'..='\u{9f}'))
        .collect()
}

fn drain(fd: i32, seconds: f64) -> Vec<u8> {
    let mut out = vec![];
    let end = Instant::now() + Duration::from_secs_f64(seconds);
    let mut buf = [0u8; 65536];
    while Instant::now() < end {
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 100) } > 0 {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
    }
    out
}

fn write_all(fd: i32, mut data: &[u8]) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs(20);
    while !data.is_empty() {
        if Instant::now() > end {
            return Err("the session did not take the text".into());
        }
        let mut p = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
        if unsafe { libc::poll(&mut p, 1, 100) } > 0 {
            let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len().min(4096)) };
            if n > 0 {
                data = &data[n as usize..];
            }
        }
        drain(fd, 0.02);
    }
    Ok(())
}

/// Blocking: attaches, pastes text, presses Enter, detaches. The caller confirms the message arrived (it shows up in the
/// session's transcript); this cannot see the UI's state well enough to know.
pub fn type_into(short_id: &str, text: &str, binary: &Path) -> Result<(), String> {
    let mut env = super::child::environment();
    env.retain(|(k, _)| k != "TERM");
    env.push(("TERM".into(), "xterm-256color".into()));
    for (k, v) in [("COLUMNS", "120"), ("LINES", "40")] {
        if !env.iter().any(|(a, _)| a == k) {
            env.push((k.into(), v.into()));
        }
    }
    let argv: Vec<OsString> = vec![binary.into(), "attach".into(), short_id.into()];
    let cmd = avs_chat::process::build(&argv, None, &env).map_err(|e| e.to_string())?;
    let size = libc::winsize { ws_row: 40, ws_col: 120, ws_xpixel: 0, ws_ypixel: 0 };
    let (pid, master, pidfd) = avs_chat::process::spawn_pty(cmd, &size).map_err(|e| e.to_string())?;
    let fd = master.as_raw_fd();
    let result = (|| {
        let seen = drain(fd, 4.0); // the UI draws itself
        if avs_chat::process::reap(&pidfd).ok().flatten().is_some() {
            let tail = String::from_utf8_lossy(&seen).into_owned();
            let tail: String = tail.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
            return Err(format!("could not open the session: {tail}"));
        }
        let mut paste = b"\x1b[200~".to_vec();
        paste.extend_from_slice(clean(text).as_bytes());
        paste.extend_from_slice(b"\x1b[201~");
        write_all(fd, &paste)?;
        drain(fd, 0.6);
        write_all(fd, b"\r")?;
        drain(fd, 1.5);
        Ok(())
    })();
    // close our attach client (SIGHUP, as when a terminal closes); the session itself keeps running
    'kill: for (sig, wait) in [(libc::SIGHUP, 2.0), (libc::SIGTERM, 2.0), (libc::SIGKILL, 1.0)] {
        unsafe { libc::kill(pid, sig) };
        let end = Instant::now() + Duration::from_secs_f64(wait);
        while Instant::now() < end {
            if avs_chat::process::reap(&pidfd).map_or(true, |c| c.is_some()) {
                break 'kill;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    drop(master);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn commands_and_cleaning() {
        let c = "/usr/bin/zsh -c source /tmp/fixture/.claude/shell-snapshots/s.sh && eval 'echo '\"'\"'hi'\"'\"'' < /dev/null && pwd -P >| /tmp/x";
        assert_eq!(shown(c), "echo 'hi'");
        assert_eq!(shown("python3 -m http.server"), "python3 -m http.server");
        assert_eq!(clean("a\r\nb\x1b[31m\x03\tc\u{9b}"), "a\nb[31m\tc");
        assert!(descendants(std::process::id()).iter().all(|(_, d)| *d >= 1));
    }
}
