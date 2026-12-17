//! Pairing policy over normalized request fields. Peer-network and replay
//! checks belong to the listener, not the per-request credential check.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::Sha256;
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

#[derive(Deserialize)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub upgrade: bool,
    pub host: String,
    pub cookie: String,
    pub hook: String,
    pub query_token: String,
    pub ping: String,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Allow,
    Discovery(String),
    Pair,
    Deny(u16),
}

fn matches(candidate: &str, expected: &str) -> bool {
    !candidate.is_empty() && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes()))
}

fn proof(token: &str, domain: &str, host: &str, nonce: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(token.as_bytes()).expect("HMAC accepts all key lengths");
    for part in [domain, "/", host, "/", nonce] {
        mac.update(part.as_bytes());
    }
    URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

fn discover(token: &str, host: &str, ping: &str, now: f64) -> Option<String> {
    if !now.is_finite() || host.is_empty() || ping.len() != 91 || !ping.is_ascii() {
        return None;
    }
    let (nonce, sig) = ping.rsplit_once('.')?;
    let (timestamp, uuid) = nonce.split_once('.')?;
    if timestamp.len() != 10
        || !timestamp.bytes().all(|c| c.is_ascii_digit())
        || uuid.len() != 36
        || !uuid
            .bytes()
            .all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'|b'-'))
        || (now - timestamp.parse::<u64>().ok()? as f64).abs() > 120.
        || !matches(sig, &proof(token, "ping", host, nonce))
    {
        return None;
    }
    Some(proof(token, "pong", host, nonce))
}

pub fn authorize(token: &str, r: &Request, now: f64) -> Decision {
    use Decision::*;
    if token.is_empty() {
        return Deny(403);
    }
    let cookie = || {
        if matches(&r.cookie, token) {
            Allow
        } else {
            Deny(401)
        }
    };
    if r.upgrade {
        return cookie();
    }
    let path = r.path.as_str();
    if path.starts_with("/v/") || path.starts_with("/p/") {
        return if matches(path.split('/').nth(2).unwrap_or(""), token) {
            Allow
        } else {
            Deny(403)
        };
    }
    if path == "/api/ping" && r.method == "GET" && !r.ping.is_empty() {
        return discover(token, &r.host, &r.ping, now).map_or(Deny(401), Discovery);
    }
    if (path.starts_with("/api/claude/")
        || (path.starts_with("/api/term/") && path.ends_with("/event")))
        && matches(&r.hook, token)
    {
        return Allow;
    }
    if path == "/" && r.method == "GET" && matches(&r.query_token, token) {
        return Pair;
    }
    cookie()
}

#[derive(Default)]
pub struct ReplayGuard {
    seen: HashSet<String>,
    expires: VecDeque<(Instant, String)>,
}

impl ReplayGuard {
    pub fn fresh(&mut self, pong: &str, now: Instant) -> bool {
        while self.expires.front().is_some_and(|(at, _)| *at <= now) {
            if let Some((_, old)) = self.expires.pop_front() {
                self.seen.remove(&old);
            }
        }
        if self.seen.len() >= 16384 || !self.seen.insert(pong.to_owned()) {
            return false;
        }
        self.expires
            .push_back((now + Duration::from_secs(241), pong.to_owned()));
        true
    }
}

#[derive(Deserialize)]
struct Check {
    token: String,
    request: Request,
    now: f64,
}

/// # Safety
/// data points to len readable bytes. pong is a separate writable buffer of
/// 43 bytes. Only a verified discovery challenge writes the output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_authorize_v1(data: *const u8, len: usize, pong: *mut u8) -> u16 {
    if data.is_null() || pong.is_null() || len > isize::MAX as usize {
        return 500;
    }
    let raw = unsafe { std::slice::from_raw_parts(data, len) };
    std::panic::catch_unwind(|| {
        let Ok(c) = serde_json::from_slice::<Check>(raw) else {
            return 500;
        };
        match authorize(&c.token, &c.request, c.now) {
            Decision::Allow => 0,
            Decision::Pair => 303,
            Decision::Deny(code) => code,
            Decision::Discovery(value) => {
                unsafe { std::ptr::copy_nonoverlapping(value.as_ptr(), pong, 43) };
                0
            }
        }
    })
    .unwrap_or(500)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_scope() {
        let nonce = "1777777777.12345678-1234-1234-1234-123456789abc";
        let ping = format!("{}.{}", nonce, proof("secret", "ping", "host", nonce));
        let now = 1777777777.;
        assert_eq!(
            discover("secret", "host", &ping, now + 120.),
            Some(proof("secret", "pong", "host", nonce))
        );
        assert!(discover("secret", "host", &ping, now - 121.).is_none());
        assert!(discover("secret", "other", &ping, now).is_none());
        assert!(discover("other", "host", &ping, now).is_none());
    }
    #[test]
    fn replay_expires() {
        let mut cache = ReplayGuard::default();
        let t = Instant::now();
        assert!(cache.fresh("a", t));
        assert!(!cache.fresh("a", t + Duration::from_secs(240)));
        assert!(cache.fresh("a", t + Duration::from_secs(241)));
    }
}
