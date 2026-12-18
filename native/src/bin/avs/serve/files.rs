//! AVS's own app: the page, its static files, what the View tab shows, the outbox and inbox, uploads, page comments.
use super::http::{self, Req, Resp, error, json, ok};
use super::{App, Shared};
use avs_chat::store;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub fn static_dir() -> PathBuf {
    store::repo_dir().join("web")
}

pub fn index() -> Resp {
    match std::fs::read(static_dir().join("index.html")) {
        Ok(b) => http::respond(200, Some("text/html; charset=utf-8"), b),
        Err(_) => error(404, "Not Found"),
    }
}

pub fn manifest() -> Resp {
    let v = json!({"name": "Agent View and Send", "short_name": "AVS", "start_url": "/", "display": "standalone",
                   "background_color": "#15171a", "theme_color": "#15171a",
                   "icons": [{"src": "/static/icon.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any"}]});
    http::respond(200, Some("application/manifest+json"), serde_json::to_vec(&v).unwrap_or_default())
}

pub async fn static_file(name: &str, req: &Req) -> Resp {
    match store::inside(&static_dir(), name) {
        Some(p) if p.is_file() => http::file(&p, req.header("range"), None, None).await,
        _ => error(404, "Not Found"),
    }
}

/// The OpenCode web UI to proxy: (base address, basic auth, path), when one is configured.
pub fn opencode_target(app: &App) -> Option<(String, Option<(String, String)>, String)> {
    let cfg = app.cfg.borrow();
    let raw = cfg.str("opencode_url");
    let u = store::split_url(raw)?;
    if !(u.scheme == "http" || u.scheme == "https") || u.host.is_empty() {
        return None;
    }
    let hostport = u.authority.rsplit('@').next().unwrap_or("");
    let base = format!("{}://{hostport}", u.scheme);
    let dec = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned();
    let auth = match u.userinfo.split_once(':') {
        Some((user, pw)) => Some((if user.is_empty() { "opencode".into() } else { dec(user) }, dec(pw))),
        None => None,
    };
    Some((base, auth, u.path.to_string()))
}

pub async fn state(app: &Shared, credential: &str) -> Resp {
    let root = app.root.clone();
    let lists = tokio::task::spawn_blocking(move || (store::get_state(&root), store::listing_json(&root, "outbox"), store::listing_json(&root, "inbox")))
        .await;
    let Ok((st, outbox, inbox)) = lists else { return error(500, "") };
    let mut view = st.clone();
    let s = |k: &str| st.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    match s("kind").as_str() {
        "file" => {
            view.insert("src".into(), json!(format!("/v/{}/{}", credential, s("path"))));
        }
        "proxy" => {
            let port = st.get("port").cloned().unwrap_or(Value::Null);
            let port = port.as_u64().map(|p| p.to_string()).unwrap_or_else(|| port.to_string());
            view.insert("src".into(), json!(format!("/p/{}/{port}/{}", credential, s("rest"))));
        }
        _ => {}
    }
    let target = opencode_target(app);
    json(json!({
        "view": view, "outbox": outbox, "inbox": inbox,
        "opencode_url": target.as_ref().map(|t| format!("/oc{}", t.2)).unwrap_or_default(),
        "opencode_directory": if target.is_some() { app.cfg.borrow().str("opencode_directory").to_owned() } else { String::new() },
        "codex": app.codex.binary().is_some(), "codex_directory": app.codex.directory(),
        "claude": app.prompts.pending(),
    }))
}

fn in_box(app: &App, b: &str, name: &str) -> Option<PathBuf> {
    if !store::BOXES.contains(&b) {
        return None;
    }
    store::inside(&app.root.join(b), &store::safe_name(name)).filter(|p| p.is_file())
}

pub async fn box_file(app: &Shared, req: &mut Req, b: &str, name: &str) -> Resp {
    if !store::BOXES.contains(&b) {
        return error(404, "Not Found");
    }
    let Some(p) = in_box(app, b, name) else { return error(404, "No such file") };
    if req.method == hyper::Method::DELETE {
        return match std::fs::remove_file(&p) {
            Ok(()) => ok(),
            Err(e) => error(500, &e.to_string()),
        };
    }
    let fname = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    http::file(&p, req.header("range"), Some(http::mime(&fname)), Some(&fname)).await
}

/// Multipart files into `dest` (each under a free name; nothing is ever overwritten). Over the limit: 413, and the
/// partly written file is removed.
pub async fn receive(req: &mut Req, dest: &Path, limit_mb: u64) -> Result<Vec<PathBuf>, Resp> {
    use futures_util::TryStreamExt;
    use tokio::io::AsyncWriteExt;
    let ctype = req.header("content-type").to_string();
    let Ok(boundary) = multer::parse_boundary(&ctype) else { return Err(error(422, "Expected a multipart form")) };
    let body = http_body_util::BodyStream::new(req.take().into_body())
        .try_filter_map(|f| async move { Ok(f.into_data().ok()) })
        .map_err(std::io::Error::other);
    let mut form = multer::Multipart::new(body, boundary);
    let limit = limit_mb.saturating_mul(1 << 20);
    let mut saved: Vec<PathBuf> = vec![];
    let fail = |saved: &[PathBuf], r: Resp| {
        let _ = saved;
        Err(r)
    };
    loop {
        let field = match form.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(_) => return fail(&saved, error(400, "That upload could not be read")),
        };
        if field.name() != Some("files") {
            continue;
        }
        let filename = field.file_name().unwrap_or("").to_string();
        let to = store::unique(dest, if filename.is_empty() { "file" } else { &filename });
        let Ok(mut out) = tokio::fs::File::create(&to).await else { return fail(&saved, error(500, "Could not save the file")) };
        let mut size = 0u64;
        let mut field = field;
        loop {
            match field.chunk().await {
                Ok(Some(chunk)) => {
                    size += chunk.len() as u64;
                    if size > limit {
                        drop(out);
                        let _ = std::fs::remove_file(&to);
                        return fail(&saved, error(413, &format!("{filename} is over the {limit_mb} MB limit")));
                    }
                    if out.write_all(&chunk).await.is_err() {
                        let _ = std::fs::remove_file(&to);
                        return fail(&saved, error(500, "Could not save the file"));
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    drop(out);
                    let _ = std::fs::remove_file(&to);
                    return fail(&saved, error(400, "That upload could not be read"));
                }
            }
        }
        let _ = out.flush().await;
        saved.push(to);
    }
    if saved.is_empty() {
        return Err(error(422, "No files"));
    }
    Ok(saved)
}

fn names(paths: &[PathBuf]) -> Vec<String> {
    paths.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect()
}

pub fn desktop_note(title: &str, text: &str) {
    if store::which("notify-send").is_some() {
        let _ = std::process::Command::new("notify-send")
            .args(["-a", "AVS", title, text])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

pub async fn upload(app: &Shared, req: &mut Req, code: bool) -> Resp {
    let dest = if code {
        let d = app.root.join("code-inbox");
        let _ = std::fs::create_dir_all(&d);
        d
    } else {
        app.root.join("inbox")
    };
    let limit = app.cfg.borrow().u64("max_upload_mb", 2048);
    let paths = match receive(req, &dest, limit).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let saved = names(&paths);
    if !code {
        desktop_note("File from your phone", &saved.join(", ")); // a desktop note on the PC too
    }
    let paths: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    json(json!({"saved": saved, "paths": paths}))
}

/// The phone says where its push distributor wants alerts ("" = back to the ntfy topic).
pub async fn push(req: &mut Req) -> Resp {
    let Ok(b) = req.bytes(1 << 16).await else { return error(400, "Expected JSON") };
    let Ok(v) = serde_json::from_slice::<Value>(&b) else { return error(400, "Expected JSON") };
    let url = match v.get("endpoint") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    };
    let web = (url.starts_with("http://") || url.starts_with("https://"))
        && url.split_once("://").is_some_and(|(_, rest)| !rest.is_empty())
        && !url.chars().any(char::is_whitespace);
    if !url.is_empty() && (!web || url.chars().count() > 1000) {
        return error(400, "Not a web address");
    }
    match store::set_push_endpoint(&url) {
        Ok(()) => ok(),
        Err(e) => error(500, &e.to_string()),
    }
}

pub fn comments_get(app: &Shared, req: &Req) -> Resp {
    json(store::comments_for(&app.root, req.q("page").unwrap_or("")))
}

pub async fn comments_put(app: &Shared, req: &mut Req) -> Resp {
    let bad = || error(400, "A comment needs a page and text.");
    let Ok(b) = req.bytes(1 << 20).await else { return bad() };
    let Ok(Value::Object(b)) = serde_json::from_slice::<Value>(&b) else { return bad() };
    let Some(page) = b.get("page") else { return bad() };
    let item = b.get("item").cloned().unwrap_or(json!(""));
    let text = b.get("text").cloned().unwrap_or(json!(""));
    let (Some(page), Some(item), Some(text)) = (page.as_str(), item.as_str(), text.as_str()) else {
        return error(400, "That comment is too long or malformed.");
    };
    let n = |s: &str| s.chars().count();
    if n(page) == 0 || n(page) > 1000 || n(item) > 400 || n(text) > 20000 {
        return error(400, "That comment is too long or malformed.");
    }
    let s = |k: &str, max: usize| {
        let v = match b.get(k) {
            None => String::new(),
            Some(Value::String(s)) => s.clone(),
            Some(o) => o.to_string(),
        };
        store::chars(&v, max)
    };
    let (title, src) = (s("title", 300), s("src", 1000));
    if let Err(e) = store::comment_set(&app.root, page, item, text, &title, &src) {
        return error(500, &e.to_string());
    }
    if !text.trim().is_empty() {
        let label = if title.is_empty() { page } else { &title };
        desktop_note("Comment from your phone", &format!("{label}: {}", store::chars(text, 120)));
    }
    ok()
}

pub async fn view_file(app: &Shared, req: &Req, rel: &str) -> Resp {
    let Some(p) = store::inside(&app.root.join("view"), rel).filter(|p| p.is_file()) else { return error(404, "Not Found") };
    if p.extension().is_some_and(|e| e == "html") {
        // opening a page counts as using it, so a Markdown build stays while it is read
        avs_chat::view::touch(&app.root, rel.split('/').next().unwrap_or(""));
    }
    let mut r = http::file(&p, req.header("range"), None, None).await;
    // a framed page has no origin of its own: its module scripts and fetches need this
    http::header(&mut r, "access-control-allow-origin", "*");
    r
}
