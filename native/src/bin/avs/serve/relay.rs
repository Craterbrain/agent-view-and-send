//! Reach the PC from anywhere with nothing to set up: a Cloudflare quick tunnel (cloudflared, no account) gives a public
//! https address that changes each time it starts, and this posts the current address to a secret ntfy topic. The paired
//! phone knows the topic (it is in the pairing QR) and reads the newest message to find the PC again. The access token
//! is still required for everything.
use avs_chat::store::{self, Config};
use std::process::Stdio;
use std::rc::Rc;
use std::cell::RefCell;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;

fn tunnel_address(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start + 8..];
    let end = rest.find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')).unwrap_or(rest.len());
    let host = &rest[..end];
    let name = host.strip_suffix(".trycloudflare.com")?;
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')).then(|| format!("https://{host}"))
}

/// Keep a tunnel to the local server alive; post its address whenever it changes and every 30 minutes (ntfy keeps
/// messages ~12 h).
pub async fn run_forever(cfg: Config) {
    let Some(exe) = store::which("cloudflared") else {
        eprintln!("avs: cloudflared is not installed, so only the home network works.");
        return;
    };
    loop {
        let child = tokio::process::Command::new(&exe)
            .args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{}", cfg.port())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();
        let Ok(mut child) = child else {
            tokio::time::sleep(Duration::from_secs(10)).await;
            continue;
        };
        let url: Rc<RefCell<String>> = Rc::default();
        if let Some(err) = child.stderr.take() {
            let url = url.clone();
            tokio::task::spawn_local(async move {
                let mut lines = tokio::io::BufReader::new(err).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(u) = tunnel_address(&line) {
                        *url.borrow_mut() = u;
                    }
                }
            });
        }
        let mut last: Option<Instant> = None;
        let mut posted = String::new();
        while child.try_wait().ok().flatten().is_none() {
            let now = url.borrow().clone();
            let due = last.is_none_or(|t| t.elapsed() > Duration::from_secs(1800)) || now != posted;
            if !now.is_empty() && due {
                if store::publish(cfg.str("ntfy"), cfg.str("topic"), &now, "AVS address", "link", 15).await {
                    last = Some(Instant::now());
                    posted = now;
                } else {
                    last = Some(Instant::now() - Duration::from_secs(1700)); // try again in ~100 s
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_the_address() {
        let l = "2026-12-17T10:00:00Z INF |  https://brave-cat-sits-here.trycloudflare.com                    |";
        assert_eq!(super::tunnel_address(l).as_deref(), Some("https://brave-cat-sits-here.trycloudflare.com"));
        assert_eq!(super::tunnel_address("https://example.com"), None);
    }
}
