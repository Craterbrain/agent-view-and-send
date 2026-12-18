//! Read-only chat operations shared by the daemon and future Rust hosts.
use serde::Deserialize;
pub mod access;
pub mod claude;
mod der;
pub mod events;
pub mod net;
mod image;
#[cfg(target_os = "linux")]
pub mod process;
#[cfg(target_os = "linux")]
pub mod ptyio;
pub mod ring;
pub mod session;
pub mod store;
pub mod transcript;
pub mod view;

pub fn cutoff(now: f64, newest: f64, days: f64, hours: f64) -> f64 {
    (now - days * 86400.).min(newest - hours * 3600.)
}

#[derive(Deserialize)]
struct Header<'a> {
    #[serde(borrow, rename = "type")]
    kind: Option<&'a str>,
    #[serde(borrow)]
    method: Option<&'a str>,
    // Even a null id means a request, never a disposable notification.
    #[serde(default, deserialize_with = "present")]
    id: bool,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(d).map(|_| true)
}

pub enum Source {
    Codex,
    Claude,
    Transcript,
}

/// Only discard known irrelevant envelopes. Leave decoding and all decisions
/// about RPCs, approvals and control messages to the provider.
pub fn keep(source: Source, raw: &[u8]) -> bool {
    let Ok(h) = serde_json::from_slice::<Header>(raw) else {
        return true;
    };
    match source {
        Source::Codex => {
            h.id || h.method.is_none_or(|m| {
                [
                    "item/",
                    "turn/",
                    "thread/",
                    "serverRequest/resolved",
                    "account/rateLimits/updated",
                    "warning",
                    "error",
                ]
                .iter()
                .any(|prefix| m.starts_with(prefix))
            })
        }
        Source::Claude => matches!(
            h.kind,
            None | Some(
                "stream_event"
                    | "control_response"
                    | "control_request"
                    | "control_cancel_request"
                    | "system"
                    | "result"
            )
        ),
        Source::Transcript => matches!(
            h.kind,
            None | Some("system" | "attachment" | "user" | "assistant")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_rpc_and_uncertain_input() {
        for s in [
            r#"{"method":"other","id":null}"#,
            r#"{"id":4,"result":{}}"#,
            r#"{"method":"t\u0075rn/start"}"#,
            r#"{"method":"other","method":"item/start"}"#,
            "{",
        ] {
            assert!(keep(Source::Codex, s.as_bytes()));
        }
        assert!(!keep(
            Source::Codex,
            br#"{"method":"other","params":{"id":1}}"#
        ));
    }
    #[test]
    fn provider_context_matters() {
        let row = br#"{"type":"assistant","message":{"content":"hi"}}"#;
        assert!(!keep(Source::Claude, row));
        assert!(keep(Source::Transcript, row));
        assert!(keep(Source::Claude, br#"{"type":"control_request"}"#));
    }
    #[test]
    fn retain_recent_after_absence() {
        assert_eq!(cutoff(1e7, 100000., 7., 20.), 28000.);
        assert_eq!(cutoff(1e7, 1e7, 7., 20.), 1e7 - 604800.);
    }
}
