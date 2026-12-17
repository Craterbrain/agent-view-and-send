//! Project large Claude records into phone items. Borrow embedded base64
//! strings. Decline the whole record when Python-specific formatting is needed.
use crate::image::dimensions;
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Record<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    subtype: &'a str,
    is_sidechain: bool,
    is_meta: bool,
    timestamp: &'a str,
    #[serde(borrow)]
    message: Option<Body<'a>>,
    #[serde(borrow)]
    attachment: Option<Body<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Body<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    command_mode: &'a str,
    timestamp: &'a str,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    prompt: Option<&'a RawValue>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    text: Option<String>,
    thinking: String,
    tool_use_id: Option<&'a str>,
    is_error: bool,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    #[serde(borrow)]
    source: Option<Image<'a>>,
}

#[derive(Deserialize)]
struct Image<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    data: Option<&'a str>,
}

impl Block<'_> {
    fn size(&self) -> Option<(u32, u32)> {
        match &self.source {
            Some(src) if src.kind == "base64" => dimensions(src.data?),
            _ => Some((0, 0)),
        }
    }
}

fn clip(mut text: String, limit: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(limit) {
        let extra = text[end..].chars().count();
        text.truncate(end);
        text.push_str(&format!("\n… ({extra} more characters)"));
    }
    text
}

fn blocks(raw: &RawValue) -> Option<Vec<Block<'_>>> {
    if raw.get().starts_with('"') {
        Some(vec![Block {
            kind: "text",
            text: Some(serde_json::from_str(raw.get()).ok()?),
            ..Default::default()
        }])
    } else {
        serde_json::from_str(raw.get()).ok()
    }
}

fn result(b: &Block, bi: usize) -> Option<Value> {
    let mut images = Vec::new();
    let mut text = String::new();
    if let Some(raw) = b.content {
        for (si, sub) in blocks(raw)?.into_iter().enumerate() {
            if si > 0 {
                text.push('\n')
            }
            let image = sub.kind == "image";
            if image {
                let (w, h) = sub.size()?;
                let (w, h) = if w == 0 || h == 0 { (0, 0) } else { (w, h) };
                images.push([bi, si, w as usize, h as usize]);
            }
            let part = sub.text.unwrap_or_else(|| {
                if image {
                    "[image]".to_owned()
                } else {
                    String::new()
                }
            });
            if si == 0 {
                text = part;
            } else {
                text.push_str(&part);
            }
        }
    }
    let mut item =
        json!({"kind":"result","id":b.tool_use_id,"text":clip(text,4000),"error":b.is_error});
    if !images.is_empty() {
        item["images"] = json!(images)
    }
    Some(item)
}

pub fn project(raw: &[u8], line: u64) -> Option<Vec<Value>> {
    let m: Record = serde_json::from_slice(raw).ok()?;
    if m.kind == "system" && m.subtype == "compact_boundary" {
        return Some(vec![
            json!({"line":line,"kind":"note","text":"Conversation compacted"}),
        ]);
    }
    let queued = m.kind == "attachment";
    let mut ts = m.timestamp;
    if m.is_sidechain || (!queued && m.is_meta) {
        return Some(vec![]);
    }
    let content = match m.kind {
        "attachment" => {
            let a = m.attachment?;
            if a.kind != "queued_command" || a.command_mode != "prompt" {
                return Some(vec![]);
            }
            if !a.timestamp.is_empty() {
                ts = a.timestamp
            }
            a.prompt?
        }
        "user" | "assistant" => m.message?.content?,
        _ => return Some(vec![]),
    };
    let mut out = Vec::new();
    for (bi, b) in blocks(content)?.into_iter().enumerate() {
        let mut item = match (m.kind, b.kind) {
            ("user" | "attachment", "text") => {
                let text = b.text.unwrap_or_default();
                if queued && (text.trim().is_empty() || text.trim_start().starts_with('<')) {
                    continue;
                }
                if !queued && text.starts_with('<') {
                    return None;
                }
                json!({"kind":"user","text":clip(text,20000),"ts":ts})
            }
            ("user" | "attachment", "image") => {
                let (w, h) = b.size()?;
                let mut v = json!({"kind":"image","b":bi,"text":"[image]"});
                if !queued {
                    v["ts"] = json!(ts)
                }
                if w > 0 && h > 0 {
                    v["w"] = json!(w);
                    v["h"] = json!(h)
                }
                v
            }
            ("user", "tool_result") => result(&b, bi)?,
            ("assistant", "text") => {
                let text = b.text.unwrap_or_default();
                if text.trim().is_empty() {
                    continue;
                }
                json!({"kind":"text","text":clip(text,20000),"ts":ts})
            }
            ("assistant", "thinking") => {
                if b.thinking.trim().is_empty() {
                    continue;
                }
                json!({"kind":"thinking","text":clip(b.thinking,20000)})
            }
            ("assistant", "tool_use") => return None,
            _ => continue,
        };
        if queued {
            item["queued"] = json!(true)
        }
        item["line"] = json!(line);
        item["i"] = json!(out.len());
        out.push(item);
    }
    Some(out)
}

/// # Safety
/// Caller supplies a readable input and separate writable output buffer
/// valid for this call. Zero means retry the complete line in Python.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn avs_project_v1(
    data: *const u8,
    len: usize,
    line: u64,
    out: *mut u8,
    cap: usize,
) -> usize {
    if data.is_null() || out.is_null() || len.max(cap) > isize::MAX as usize {
        return 0;
    }
    let raw = unsafe { std::slice::from_raw_parts(data, len) };
    let buf = unsafe { std::slice::from_raw_parts_mut(out, cap) };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(items) = project(raw, line) else {
            return 0;
        };
        let mut writer = std::io::Cursor::new(buf);
        if serde_json::to_writer(&mut writer, &items).is_err() {
            return 0;
        }
        writer.position() as usize
    }))
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_index_after_hidden_block() {
        let raw = br#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":" "},{"type":"text","text":"ok"}]}}"#;
        let items = project(raw, 42).unwrap();
        assert_eq!(
            items,
            vec![json!({"kind":"text","text":"ok","line":42,"i":0,"ts":""})]
        );
    }

    #[test]
    fn fallback_is_atomic() {
        let raw = br#"{"type":"assistant","message":{"content":[{"type":"text","text":"shown"},{"type":"tool_use","input":{}}]}}"#;
        assert!(project(raw, 0).is_none());
        assert!(project(&raw[..raw.len() - 1], 0).is_none());
    }

    #[test]
    fn scalar_clipping() {
        assert_eq!(clip("☀𝄞🧵".to_owned(), 2), "☀𝄞\n… (1 more characters)");
    }
}
