//! Claude Code's transcripts on this PC (~/.claude/projects/*/<session>.jsonl): finding one, and whether a chat changed
//! since its last compaction.
use crate::session::{Action, classify};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

pub fn projects() -> PathBuf {
    crate::store::home().join(".claude/projects")
}

/// A Claude session id: 8-4-4-4-12 lowercase hexadecimal.
pub fn is_sid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, n)| p.len() == n && p.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
}

pub fn transcript(sid: &str) -> Option<PathBuf> {
    if !is_sid(sid) {
        return None;
    }
    let name = format!("{sid}.jsonl");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(projects()).ok()?.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.into_iter().map(|d| d.join(&name)).find(|p| p.is_file())
}

#[derive(Debug, PartialEq)]
pub enum Session {
    Ignore,
    Activity,
    Summary,
    Boundary(Option<String>),
}

/// The full decoding for records the borrowed check leaves open.
fn decoded(raw: &[u8]) -> Session {
    let Ok(Value::Object(r)) = serde_json::from_slice::<Value>(raw) else { return Session::Ignore };
    let s = |k: &str| r.get(k).and_then(Value::as_str);
    let yes = |k: &str| crate::store::truthy(r.get(k));
    if yes("isSidechain") {
        return Session::Ignore;
    }
    match s("type") {
        Some("system") if s("subtype") == Some("compact_boundary") => Session::Boundary(s("uuid").map(str::to_string)),
        Some("attachment") if r.get("attachment").and_then(|a| a.get("type")).and_then(Value::as_str) == Some("queued_command") => {
            Session::Activity
        }
        Some("assistant") => Session::Activity,
        Some("user") => {
            let content = r.get("message").and_then(|m| m.get("content"));
            if yes("isCompactSummary") && crate::store::truthy(content) {
                return Session::Summary;
            }
            let text = content.and_then(Value::as_str).unwrap_or("");
            if yes("isMeta")
                || text.starts_with("<command-name>/compact</command-name>")
                || text.starts_with("<local-command-stdout>Compacted")
            {
                return Session::Ignore;
            }
            Session::Activity
        }
        _ => Session::Ignore,
    }
}

pub fn session_record(raw: &[u8]) -> Session {
    match classify(raw) {
        Action::Ignore => Session::Ignore,
        Action::Activity => Session::Activity,
        Action::Summary => Session::Summary,
        Action::Decode => decoded(raw),
    }
}

/// Records newest first. A transcript can be hundreds of MB, including large single lines.
pub fn recent_records(path: &PathBuf, mut each: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
    let mut f = File::open(path)?;
    let mut pos = f.seek(SeekFrom::End(0))?;
    let mut end = pos;
    let changed = || io::Error::other("Transcript changed during compaction check");
    let read_at = |f: &mut File, at: u64, len: u64| -> io::Result<Vec<u8>> {
        f.seek(SeekFrom::Start(at))?;
        let mut buf = vec![0; len as usize];
        f.read_exact(&mut buf).map_err(|_| changed())?;
        Ok(buf)
    };
    while pos > 0 {
        let size = pos.min(65536);
        pos -= size;
        let block = read_at(&mut f, pos, size)?;
        let mut stop = block.len();
        while let Some(offset) = block[..stop].iter().rposition(|&b| b == b'\n') {
            let start = pos + offset as u64 + 1;
            let raw = if end <= pos + size {
                block[offset + 1..(end - pos) as usize].to_vec()
            } else {
                read_at(&mut f, start, end - start)? // a large record, read once at its final size
            };
            if !raw.trim_ascii().is_empty() && !each(&raw) {
                return Ok(());
            }
            end = start - 1;
            stop = offset;
        }
    }
    if end > 0 {
        let raw = read_at(&mut f, 0, end)?;
        if !raw.trim_ascii().is_empty() {
            each(&raw);
        }
    }
    Ok(())
}

/// Latest completed summary's boundary id, only while no later conversation activity is present.
pub fn compacted_boundary(sid: &str) -> Option<String> {
    let path = transcript(sid)?;
    let mut summary = false;
    let mut found = None;
    recent_records(&path, |raw| match session_record(raw) {
        Session::Boundary(id) => {
            found = if summary { id } else { None };
            false
        }
        Session::Activity => false,
        Session::Summary => {
            summary = true;
            true
        }
        Session::Ignore => true,
    })
    .ok()?;
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn newest_first_and_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        let big = "x".repeat(200_000);
        std::fs::write(
            &p,
            format!(
                "{{\"type\":\"user\",\"message\":{{\"content\":\"hi\"}}}}\n{{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"u1\"}}\n\
                 {{\"type\":\"user\",\"isCompactSummary\":true,\"message\":{{\"content\":\"{big}\"}}}}\n\
                 {{\"type\":\"user\",\"isMeta\":true,\"message\":{{\"content\":\"m\"}}}}\n\n"
            ),
        )
        .unwrap();
        let mut seen = vec![];
        recent_records(&p, |r| {
            seen.push(session_record(r));
            true
        })
        .unwrap();
        assert_eq!(seen, vec![Session::Ignore, Session::Summary, Session::Boundary(Some("u1".into())), Session::Activity]);
        assert!(is_sid("0a1b2c3d-0000-4000-8000-00000000abcd") && !is_sid("../x"));
    }
}
