//! Inspect the newest Claude records without materializing tool output or images.
use serde::Deserialize;
use serde_json::value::RawValue;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    subtype: Option<&'a str>,
    is_sidechain: Option<bool>,
    is_compact_summary: Option<bool>,
    is_meta: Option<bool>,
    #[serde(borrow)]
    attachment: Option<Attachment<'a>>,
    #[serde(borrow)]
    message: Option<Body<'a>>,
}
#[derive(Deserialize)]
struct Attachment<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
}
#[derive(Deserialize)]
struct Body<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[repr(u8)]
#[derive(Debug, PartialEq)]
pub enum Action {
    Decode = 0,
    Ignore = 1,
    Activity = 2,
    Summary = 3,
}

pub fn classify(raw: &[u8]) -> Action {
    use Action::*;
    let Ok(r) = serde_json::from_slice::<Record>(raw) else {
        return Decode;
    };
    if r.is_sidechain == Some(true) {
        return Ignore;
    }
    match r.kind {
        Some("system") if r.subtype == Some("compact_boundary") => Decode, // Python needs the UUID
        Some("attachment") if r.attachment.and_then(|a| a.kind) == Some("queued_command") => {
            Activity
        }
        Some("assistant") => Activity,
        Some("user") => {
            let content = r
                .message
                .and_then(|m| m.content)
                .map(RawValue::get)
                .unwrap_or("");
            if r.is_compact_summary == Some(true) {
                return if content.starts_with('"') && content.len() > 2 {
                    Summary
                } else {
                    Decode
                };
            }
            if r.is_meta == Some(true) {
                return Ignore;
            }
            if content.starts_with('"') {
                // Escaped command prefixes need full JSON decoding.
                let Ok(text) = serde_json::from_str::<&str>(content) else {
                    return Decode;
                };
                if text.starts_with("<command-name>/compact</command-name>")
                    || text.starts_with("<local-command-stdout>Compacted")
                {
                    return Ignore;
                }
            }
            Activity
        }
        _ => Ignore,
    }
}

/// # Safety
/// The caller provides an immutable readable buffer for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_session_record_v1(data: *const u8, len: usize) -> u8 {
    if data.is_null() || len > isize::MAX as usize {
        return 0;
    }
    let raw = unsafe { std::slice::from_raw_parts(data, len) };
    std::panic::catch_unwind(|| classify(raw) as u8).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{Action::*, classify};
    #[test]
    fn activity_and_fallback() {
        assert_eq!(
            classify(br#"{"type":"assistant","isSidechain":true}"#),
            Ignore
        );
        assert_eq!(
            classify(br#"{"type":"attachment","attachment":{"type":"queued_command"}}"#),
            Activity
        );
        assert_eq!(
            classify(br#"{"type":"user","isCompactSummary":true,"message":{"content":"ok"}}"#),
            Summary
        );
        assert_eq!(
            classify(br#"{"type":"system","subtype":"compact_boundary"}"#),
            Decode
        );
        assert_eq!(classify(br#"{"type":"user","type":"assistant"}"#), Decode);
        assert_eq!(
            classify(br#"{"type":"user","message":{"content":[{}]}}"#),
            Activity
        );
        assert_eq!(classify(b"{"), Decode);
    }
}
