//! Offline host for the native chat library. Inherited streams only. The
//! protocol has no command execution, filesystem paths or network listeners.
use avs_chat::{Source, cutoff, events::Events, keep, transcript};
use serde::Deserialize;
use serde_json::{json, value::RawValue};
use std::io::{self, BufRead, Read, Write};

const MAX_LINE: u64 = 64 << 20;

#[derive(Deserialize)]
struct Request<'a> {
    op: &'a str,
    #[serde(borrow)]
    record: Option<&'a RawValue>,
    line: Option<u64>,
    now: Option<f64>,
    newest: Option<f64>,
    days: Option<f64>,
    hours: Option<f64>,
}

fn queue() -> Events {
    Events::new(1024, 4 << 20)
}

fn serve(input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut input = input;
    let mut line = Vec::new();
    let mut events = queue();
    loop {
        line.clear();
        if (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.len() as u64 > MAX_LINE || line.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized or truncated request",
            ));
        }
        let response = match serde_json::from_slice::<Request>(&line) {
            Ok(Request {
                op: "project",
                line: Some(line),
                record: Some(record),
                ..
            }) => match transcript::project(record.get().as_bytes(), line) {
                Some(items) => serde_json::Value::Array(items),
                None => json!({"fallback":true}),
            },
            Ok(Request {
                op: "codex",
                record: Some(record),
                ..
            }) => json!(keep(Source::Codex, record.get().as_bytes())),
            Ok(Request {
                op: "claude",
                record: Some(record),
                ..
            }) => json!(keep(Source::Claude, record.get().as_bytes())),
            Ok(Request {
                op: "cutoff",
                now: Some(now),
                newest: Some(newest),
                days: Some(days),
                hours: Some(hours),
                ..
            }) => json!(cutoff(now, newest, days, hours)),
            Ok(Request {
                op: "push",
                record: Some(record),
                ..
            }) => json!(events.push(record.get().as_bytes())),
            Ok(Request { op: "pop", .. }) => {
                if let Some(frame) = events.pop() {
                    output.write_all(&frame)?;
                    output.write_all(b"\n")?;
                    output.flush()?;
                    continue;
                }
                json!(null)
            }
            Ok(Request {
                op: "reconnect", ..
            }) => {
                events = queue();
                json!(true)
            }
            _ => json!({"error":"invalid request"}),
        };
        serde_json::to_writer(&mut output, &response)?;
        output.write_all(b"\n")?;
        output.flush()?;
        if line.capacity() > 1 << 20 {
            line = Vec::new()
        }
    }
}

fn main() -> io::Result<()> {
    serve(io::stdin().lock(), io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn record_is_borrowed_without_reencoding() {
        let mut out = Vec::new();
        serve(
            b"{\"op\":\"claude\",\"record\":{\"type\":\"assistant\"}}\n".as_slice(),
            &mut out,
        )
        .unwrap();
        assert_eq!(out, b"false\n");
    }
    #[test]
    fn rejects_unknown_commands_and_keeps_serving() {
        let mut out = Vec::new();
        serve(b"{\"op\":\"run\"}\n{\"op\":\"pop\"}\n".as_slice(), &mut out).unwrap();
        assert_eq!(out, b"{\"error\":\"invalid request\"}\nnull\n");
    }
}
