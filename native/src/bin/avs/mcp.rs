//! Local MCP over newline-delimited JSON-RPC. Only the listed CLI operations are reachable.
use serde_json::{Value, json};
use std::process::{ExitCode, Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

fn tools() -> Value {
    let paths = json!({"type":"array","items":{"type":"string"},"minItems":1});
    let flag = json!({"type":"boolean","default":false});
    let text = json!({"type":"string"});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}});
    json!([
        tool(
            "send",
            "Send absolute file paths to the paired phone. Move only when requested.",
            json!({"paths":paths,"move":flag}),
            &["paths"]
        ),
        tool(
            "show",
            "Show absolute paths or HTTP(S) URLs. Markdown accumulates unless reset and updates live unless once. api_port exposes a local GET API.",
            json!({"targets":paths,"title":text,"reset":flag,"once":flag,"api_port":{"type":["integer","null"],"minimum":1,"maximum":65535}}),
            &["targets"]
        ),
        tool(
            "html",
            "Show HTML in the phone's View tab.",
            json!({"source":text,"title":text}),
            &["source"]
        ),
        tool(
            "inbox",
            "List and mark received files seen. Optionally copy to an absolute directory.",
            json!({"new_only":flag,"take":{"type":["string","null"]}}),
            &[]
        ),
        tool(
            "comments",
            "Read and mark page and checklist comments seen.",
            json!({"new_only":flag,"page":text}),
            &[]
        ),
        tool(
            "wait",
            "Wait for a file or comment.",
            json!({"timeout":{"type":"integer","minimum":1,"maximum":50,"default":30}}),
            &[]
        ),
        tool(
            "status",
            "Check AVS status, view and file counts.",
            json!({}),
            &[]
        ),
        tool(
            "clear",
            "Empty the View tab only when explicitly requested.",
            json!({}),
            &[]
        )
    ])
}

fn path(s: &str) -> Result<String, String> {
    let p = avs_chat::store::expand(s);
    if !p.is_absolute() {
        return Err("Use an absolute local path".into());
    }
    Ok(p.to_string_lossy().into_owned())
}

fn arguments(name: &str, a: &Value) -> Result<Vec<String>, String> {
    let schema = tools();
    let tool = schema
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .ok_or("Unknown tool")?;
    let spec = &tool["inputSchema"];
    for key in spec["required"].as_array().unwrap() {
        if a.get(key.as_str().unwrap()).is_none() {
            return Err(format!("Missing {key}"));
        }
    }
    for (key, v) in a.as_object().ok_or("Expected an argument object")? {
        let field = &spec["properties"][key];
        let valid = match field["type"].as_str() {
            Some("boolean") => v.is_boolean(),
            Some("string") => v.is_string(),
            Some("array") => v
                .as_array()
                .is_some_and(|xs| !xs.is_empty() && xs.iter().all(Value::is_string)),
            _ if key == "take" && !field.is_null() => v.is_null() || v.is_string(),
            _ if field.get("minimum").is_some() => {
                (key == "api_port" && v.is_null())
                    || v.as_u64()
                        .is_some_and(|n| (1..=field["maximum"].as_u64().unwrap()).contains(&n))
            }
            _ => false,
        };
        if !valid {
            return Err(format!("Invalid argument {key}"));
        }
    }
    let mut args = vec![name.to_owned()];
    for (key, opt) in [
        ("move", "--move"),
        ("once", "--once"),
        ("reset", "--reset"),
        ("new_only", "--new"),
    ] {
        if a[key] == true {
            args.push(opt.into())
        }
    }
    if let Some(t) = a["title"].as_str() {
        args.push(format!("--title={t}"))
    }
    if let Some(p) = a["api_port"].as_u64() {
        args.push(format!("--api={p}"))
    }
    if let Some(t) = a["take"].as_str() {
        args.push(format!("--take={}", path(t)?))
    }
    if name == "comments" {
        args.extend([
            "--json".into(),
            format!("--page={}", a["page"].as_str().unwrap_or("")),
        ])
    }
    if name == "wait" {
        args.push(format!("--timeout={}", a["timeout"].as_u64().unwrap_or(30)))
    }
    if let Some(xs) = a
        .get("paths")
        .or_else(|| a.get("targets"))
        .and_then(Value::as_array)
    {
        args.push("--".into());
        for x in xs {
            let s = x.as_str().unwrap();
            args.push(
                if name == "show" && (s.starts_with("https://") || s.starts_with("http://")) {
                    s.into()
                } else {
                    path(s)?
                },
            );
        }
    }
    Ok(args)
}

async fn call(params: &Value) -> Result<String, String> {
    let name = params["name"].as_str().ok_or("Missing tool name")?;
    let empty = json!({});
    let a = params.get("arguments").unwrap_or(&empty);
    let args = arguments(name, a)?;
    let mut child = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let Some(source) = a["source"].as_str() {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .trim()
    .to_owned();
    if out.status.success() {
        Ok(text)
    } else if name == "wait" && out.status.code() == Some(1) && text.is_empty() {
        Ok("No new files or comments before the timeout.".into())
    } else {
        Err(format!("AVS {}. {text}", out.status))
    }
}

async fn respond(r: Value) -> Value {
    let id = &r["id"];
    let p = &r["params"];
    let result = match r["method"].as_str() {
        Some("initialize") => {
            let version = match p["protocolVersion"].as_str() {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => v,
                _ => "2025-11-25",
            };
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"avs","version":env!("CARGO_PKG_VERSION")}})
        }
        Some("ping") => json!({}),
        Some("tools/list") => json!({"tools":tools()}),
        Some("tools/call") => {
            let (error, text) = match call(p).await {
                Ok(s) => (false, s),
                Err(e) => (true, e),
            };
            json!({"content":[{"type":"text","text":text}],"isError":error})
        }
        _ => {
            return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}});
        }
    };
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub async fn run() -> ExitCode {
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut jobs = tokio::task::JoinSet::new();
    let mut eof = false;
    while !eof || !jobs.is_empty() {
        tokio::select! {
            line=lines.next_line(), if !eof && jobs.len()<16=>{
                match line{
                    Ok(Some(s))=>match serde_json::from_str::<Value>(&s){
                        Ok(r) if r.get("id").is_some() && r["jsonrpc"]=="2.0" && r["method"].is_string()=>{jobs.spawn(respond(r));},
                        Ok(r) if r["method"].is_string() && r.get("id").is_none()=>continue,
                        other=>{
                            let (code,msg)=if other.is_err(){(-32700,"Parse error")}else{(-32600,"Invalid request")};
                            jobs.spawn(async move {json!({"jsonrpc":"2.0","id":null,"error":{"code":code,"message":msg}})});
                        }
                    },
                    Ok(None)=>eof=true,
                    Err(_)=>return ExitCode::FAILURE,
                }
            }
            result=jobs.join_next(), if !jobs.is_empty()=>{
                let Some(Ok(reply))=result else{return ExitCode::FAILURE};
                let mut out=tokio::io::stdout();
                if out.write_all(format!("{reply}\n").as_bytes()).await.is_err() || out.flush().await.is_err(){return ExitCode::FAILURE}
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_tools_and_options() {
        assert_eq!(
            arguments("send", &json!({"paths":["/tmp/a b"],"move":true})).unwrap(),
            ["send", "--move", "--", "/tmp/a b"]
        );
        assert_eq!(
            arguments(
                "show",
                &json!({"targets":["https://example.org"],"api_port":80})
            )
            .unwrap(),
            ["show", "--api=80", "--", "https://example.org"]
        );
        assert_eq!(
            arguments("wait", &json!({})).unwrap(),
            ["wait", "--timeout=30"]
        );
        for (name, a) in [
            ("restart", json!({})),
            ("send", json!({"paths":[]})),
            ("show", json!({"targets":["relative"]})),
            ("clear", json!({"move":true})),
            ("wait", json!({"timeout":51})),
            ("inbox", json!({"take":"relative"})),
        ] {
            assert!(arguments(name, &a).is_err());
        }
    }
}
