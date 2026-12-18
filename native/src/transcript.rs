//! Project large Claude records into phone items. Borrow embedded base64
//! strings. Use the full decoder for records that need more context.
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
    is_compact_summary: bool,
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
    if m.kind == "user" && m.is_compact_summary {
        // the summary a compaction writes: one collapsed item, not a message from the person
        let mut text = String::new();
        for b in blocks(content)? {
            if b.kind == "text" {
                text.push_str(b.text.as_deref().unwrap_or_default())
            }
        }
        if text.trim().is_empty() {
            return Some(vec![]);
        }
        return Some(vec![
            json!({"line":line,"kind":"summary","text":clip(text,20000),"ts":ts,"i":0}),
        ]);
    }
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

/// json.dumps(v, ensure_ascii=False): Python's ", " and ": " separators, keys in their original order.
pub fn py_dumps(v: &Value) -> String {
    struct Py;
    impl serde_json::ser::Formatter for Py {
        fn begin_array_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_key<W: ?Sized + std::io::Write>(&mut self, w: &mut W, first: bool) -> std::io::Result<()> {
            if first { Ok(()) } else { w.write_all(b", ") }
        }
        fn begin_object_value<W: ?Sized + std::io::Write>(&mut self, w: &mut W) -> std::io::Result<()> {
            w.write_all(b": ")
        }
    }
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, Py);
    serde::Serialize::serialize(v, &mut ser).expect("JSON values serialize");
    String::from_utf8(out).unwrap_or_default()
}

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => py_dumps(other),
    }
}

/// clip() for any JSON value: a string as it is, anything else as Python's json.dumps.
pub fn clip_value(v: &Value, limit: usize) -> String {
    clip(text_of(v), limit)
}

fn dims(b: &Value) -> Option<(u32, u32)> {
    let src = b.get("source")?;
    if src.get("type")?.as_str()? != "base64" {
        return None;
    }
    dimensions(src.get("data")?.as_str()?).filter(|(w, h)| *w > 0 && *h > 0)
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn yes(v: &Value, k: &str) -> bool {
    match v.get(k) {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64() != Some(0.),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)?;
    Some(&text[start..start + end])
}

/// The displayable parts of transcript line n, from the decoded record (every record shape).
pub fn items_of(n: u64, m: &Value) -> Vec<Value> {
    let t = str_of(m, "type");
    if t == "system" && str_of(m, "subtype") == "compact_boundary" {
        return vec![json!({"line": n, "kind": "note", "text": "Conversation compacted"})];
    }
    if t == "attachment" && !yes(m, "isSidechain") {
        // a message the person sent while Claude was working: Claude Code queues it and records it as an attachment
        let a = m.get("attachment").cloned().unwrap_or(Value::Null);
        if str_of(&a, "type") != "queued_command" || str_of(&a, "commandMode") != "prompt" {
            return vec![];
        }
        let blocks = match a.get("prompt") {
            Some(Value::String(p)) => vec![json!({"type": "text", "text": p})],
            Some(Value::Array(p)) => p.clone(),
            _ => vec![],
        };
        let ts = if str_of(&a, "timestamp").is_empty() { str_of(m, "timestamp") } else { str_of(&a, "timestamp") };
        let mut out = vec![];
        for (bi, b) in blocks.iter().enumerate() {
            if !b.is_object() {
                continue;
            }
            let text = str_of(b, "text");
            if str_of(b, "type") == "text" && !text.trim().is_empty() && !text.trim_start().starts_with('<') {
                out.push(json!({"line": n, "kind": "user", "text": clip(text.to_string(), 20000), "ts": ts, "queued": true}));
            } else if str_of(b, "type") == "image" {
                let mut it = json!({"line": n, "kind": "image", "b": bi, "queued": true, "text": "[image]"});
                if let Some((w, h)) = dims(b) {
                    it["w"] = json!(w);
                    it["h"] = json!(h);
                }
                out.push(it);
            }
        }
        for (i, it) in out.iter_mut().enumerate() {
            it["i"] = json!(i);
        }
        return out;
    }
    if !(t == "user" || t == "assistant") || yes(m, "isSidechain") || yes(m, "isMeta") {
        return vec![];
    }
    let ts = str_of(m, "timestamp");
    let content = match m.get("message").and_then(|x| x.get("content")) {
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    if t == "user" && yes(m, "isCompactSummary") {
        // the summary a compaction writes: one collapsed item, not a message from the person
        let text: String = content.iter().filter(|b| str_of(b, "type") == "text").map(|b| str_of(b, "text")).collect();
        return if text.trim().is_empty() { vec![] } else { vec![json!({"line": n, "kind": "summary", "text": clip(text, 20000), "ts": ts, "i": 0})] };
    }
    let mut out = vec![];
    for (bi, b) in content.iter().enumerate() {
        let k = str_of(b, "type");
        if t == "user" && k == "text" {
            let mut text = str_of(b, "text").to_string();
            if text.starts_with("<local-command-caveat>") || text.starts_with("<system-reminder>") {
                continue;
            }
            if text.starts_with("<command-name>") {
                let name = between(&text, "<command-name>", "</command-name>").unwrap_or("").to_string();
                let args = between(&text, "<command-args>", "</command-args>").map(str::trim).unwrap_or("").to_string();
                text = if args.is_empty() { name } else { format!("{name} {args}") };
            } else if text.starts_with("<local-command-stdout>") {
                let note = text.replace("<local-command-stdout>", "").replace("</local-command-stdout>", "");
                out.push(json!({"line": n, "kind": "note", "text": clip(note.trim().to_string(), 2000)}));
                continue;
            }
            out.push(json!({"line": n, "kind": "user", "text": clip(text, 20000), "ts": ts}));
        } else if t == "user" && k == "image" {
            let mut it = json!({"line": n, "kind": "image", "b": bi, "text": "[image]", "ts": ts});
            if let Some((w, h)) = dims(b) {
                it["w"] = json!(w);
                it["h"] = json!(h);
            }
            out.push(it);
        } else if t == "user" && k == "tool_result" {
            let mut images = vec![];
            let text = match b.get("content") {
                Some(Value::Array(parts)) => {
                    for (si, x) in parts.iter().enumerate() {
                        if str_of(x, "type") == "image" {
                            let (w, h) = dims(x).unwrap_or((0, 0));
                            images.push(json!([bi, si, w, h]));
                        }
                    }
                    parts
                        .iter()
                        .map(|x| match x.get("text") {
                            Some(v) => text_of(v),
                            None if str_of(x, "type") == "image" => "[image]".into(),
                            None => String::new(),
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
                Some(v) if yes(b, "content") => text_of(v),
                _ => String::new(),
            };
            let mut r = json!({"line": n, "kind": "result", "id": b.get("tool_use_id").cloned().unwrap_or(Value::Null),
                               "text": clip(text, 4000), "error": yes(b, "is_error")});
            if !images.is_empty() {
                r["images"] = Value::Array(images);
            }
            out.push(r);
        } else if t == "assistant" && k == "text" && !str_of(b, "text").trim().is_empty() {
            out.push(json!({"line": n, "kind": "text", "text": clip(str_of(b, "text").to_string(), 20000), "ts": ts}));
        } else if t == "assistant" && k == "thinking" && !str_of(b, "thinking").trim().is_empty() {
            out.push(json!({"line": n, "kind": "thinking", "text": clip(str_of(b, "thinking").to_string(), 20000)}));
        } else if t == "assistant" && k == "tool_use" {
            let input = b.get("input").filter(|_| yes(b, "input")).cloned().unwrap_or_else(|| json!({}));
            out.push(json!({"line": n, "kind": "tool", "id": b.get("id").cloned().unwrap_or(Value::Null),
                            "name": str_of(b, "name"), "input": clip_value(&input, 3000)}));
        }
    }
    for (i, it) in out.iter_mut().enumerate() {
        it["i"] = json!(i);
    }
    out
}

/// Phone items for one transcript line: the borrowed projection for large records, the full decoding otherwise.
pub fn items(raw: &[u8], line: u64) -> Vec<Value> {
    if raw.len() >= 4096 {
        if let Some(items) = project(raw, line) {
            return items;
        }
        if !crate::keep(crate::Source::Transcript, raw) {
            return vec![];
        }
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(v @ Value::Object(_)) => items_of(line, &v),
        _ => vec![],
    }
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
