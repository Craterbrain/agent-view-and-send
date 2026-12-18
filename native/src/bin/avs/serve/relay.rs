//! Reach the PC from anywhere with nothing to set up: a Cloudflare quick tunnel (cloudflared, no account) gives a public
//! https address that changes each time it starts, and this posts the current address to a secret ntfy topic. The paired
//! phone knows the topic (it is in the pairing QR) and reads the newest message to find the PC again. The access token
//! is still required for everything.
use avs_chat::store::{self, Config};
use std::cell::RefCell;
use std::process::Stdio;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::io::AsyncBufReadExt;
/// Check the last address published to the paired topic. Never send the pairing token.
pub async fn probe(cfg: &Config) -> bool {
    use avs_chat::{access, net};
    use subtle::ConstantTimeEq;
    if cfg.token().is_empty() || cfg.str("topic").is_empty() {
        return false;
    }
    let feed = format!(
        "{}/{}/json?poll=1&since=12h",
        cfg.str("ntfy").trim_end_matches('/'),
        cfg.str("topic")
    );
    let Ok(response) = net::fetch("GET", &feed, &[], vec![], Duration::from_secs(20)).await else {
        return false;
    };
    if response.status != 200 {
        return false;
    }
    let Some(url) = response.body.split(|b| *b == b'\n').rev().find_map(|line| {
        let event: serde_json::Value = serde_json::from_slice(line).ok()?;
        let msg = event["message"].as_str()?;
        (event["event"] == "message" && tunnel_address(msg).as_deref() == Some(msg))
            .then(|| msg.to_owned())
    }) else {
        return false;
    };
    let host = &url["https://".len()..];
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(4)).await;
        }
        let Ok(uuid) = std::fs::read_to_string("/proc/sys/kernel/random/uuid") else {
            return false;
        };
        let nonce = format!("{}.{}", store::now() as u64, uuid.trim());
        let (ping, pong) = access::challenge(&super::devices::local_token(cfg), host, &nonce);
        if let Ok(r) = net::fetch(
            "GET",
            &format!("{url}/api/ping"),
            &[("X-AVS-Ping", &ping)],
            vec![],
            Duration::from_secs(15),
        )
        .await
            && r.status == 200
            && r.headers
                .get("x-avs-pong")
                .is_some_and(|h| bool::from(h.as_bytes().ct_eq(pong.as_bytes())))
        {
            return true;
        }
    }
    false
}

fn tunnel_address(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start + 8..];
    let end = rest
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.'))
        .unwrap_or(rest.len());
    let host = &rest[..end];
    let name = host.strip_suffix(".trycloudflare.com")?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
    .then(|| format!("https://{host}"))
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
            .args([
                "tunnel",
                "--no-autoupdate",
                "--url",
                &format!("http://127.0.0.1:{}", cfg.port()),
            ])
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
                if store::publish(
                    cfg.str("ntfy"),
                    cfg.str("topic"),
                    &now,
                    "AVS address",
                    "link",
                    15,
                )
                .await
                {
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
        assert_eq!(
            super::tunnel_address(l).as_deref(),
            Some("https://brave-cat-sits-here.trycloudflare.com")
        );
        assert_eq!(super::tunnel_address("https://example.com"), None);
    }
}
