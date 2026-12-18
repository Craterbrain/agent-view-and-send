//! Pages served on this PC, passed through to the phone (/p/), and the OpenCode web UI behind AVS's pairing (/oc/).
use super::http::{self, Req, Resp, error};
use super::{Shared, files};
use avs_chat::{net, store};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::time::Duration;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, protocol::CloseFrame};

const OC: &str = "/oc";

fn word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// `(\b(?:src|href|action|poster)=["'])/(?!/)` -> the same with `prefix` in front of the path.
pub fn rewrite_links(text: &str, prefix: &str) -> String {
    let b = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        let mut hit = None;
        for attr in ["src=", "href=", "action=", "poster="] {
            if b[i..].starts_with(attr.as_bytes()) && (i == 0 || !word(b[i - 1])) {
                let q = i + attr.len();
                if q + 1 < b.len() && (b[q] == b'"' || b[q] == b'\'') && b[q + 1] == b'/' && b.get(q + 2) != Some(&b'/') {
                    hit = Some(q + 1);
                }
                break;
            }
        }
        if let Some(slash) = hit {
            out.push_str(&text[last..slash]);
            out.push_str(prefix);
            last = slash + 1;
            i = slash + 1;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

pub fn opencode_html(text: &str) -> String {
    let text = rewrite_links(text, &format!("{OC}/"));
    let shim = "<script src=\"/static/oc-stream.js\"></script>";
    if text.contains(shim) {
        return text;
    }
    let b = text.as_bytes();
    let mut i = 0;
    while let Some(at) = text[i..].find("<head").map(|p| p + i) {
        let after = at + 5;
        if b.get(after).is_some_and(|c| *c == b'>' || !word(*c))
            && let Some(close) = text[after..].find('>')
        {
            let end = after + close + 1;
            return format!("{}{shim}{}", &text[..end], &text[end..]);
        }
        i = after;
    }
    text
}

pub fn opencode_css(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("url(") {
        let mut j = at + 4;
        let rb = rest.as_bytes();
        if rb.get(j).is_some_and(|c| *c == b'"' || *c == b'\'') {
            j += 1;
        }
        if rb.get(j) == Some(&b'/') && rb.get(j + 1) != Some(&b'/') {
            out.push_str(&rest[..j]);
            out.push_str(&format!("{OC}/"));
            rest = &rest[j + 1..];
        } else {
            out.push_str(&rest[..at + 4]);
            rest = &rest[at + 4..];
        }
    }
    out.push_str(rest);
    out
}

fn word_before(s: &str, at: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = at;
    while i > 0 && word(b[i - 1]) {
        i -= 1;
    }
    (i < at).then_some(i)
}

fn word_after(s: &str, at: usize) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = at;
    while i < b.len() && word(b[i]) {
        i += 1;
    }
    (i > at).then_some(i)
}

/// OpenCode's production bundle assumes an origin root; adapt its server, router and Vite preload base.
pub fn opencode_javascript(text: &str) -> String {
    let mut s = text.to_string();
    // the server address: append the proxy prefix to location.origin
    let server = "=()=>location.hostname.includes(\"opencode.ai\")?\"http://localhost:4096\":location.origin";
    let mut i = 0;
    while let Some(at) = s[i..].find(server).map(|p| p + i) {
        let end = at + server.len();
        if word_before(&s, at).is_some() {
            s.insert_str(end, &format!("+\"{OC}\""));
        }
        i = end;
    }
    // the router: f(X,{get component(){return Y.router??Z} gets a base
    let router = ",{get component(){return ";
    let mut i = 0;
    while let Some(at) = s[i..].find(router).map(|p| p + i) {
        let ok = word_before(&s, at).is_some_and(|w| w >= 2 && &s[w - 2..w] == "f(") && {
            let y = at + router.len();
            word_after(&s, y).is_some_and(|ye| {
                s[ye..].starts_with(".router??") && word_after(&s, ye + 9).is_some_and(|ze| s[ze..].starts_with('}'))
            })
        };
        if ok {
            s.insert_str(at + 2, &format!("base:\"{OC}\","));
        }
        i = at + router.len();
    }
    // the Vite preload base: X=function(Y){return"/"+Y}
    let mut i = 0;
    while let Some(at) = s[i..].find("=function(").map(|p| p + i) {
        let y = at + "=function(".len();
        let mut done = false;
        if word_before(&s, at).is_some()
            && let Some(ye) = word_after(&s, y)
        {
            let name = s[y..ye].to_string();
            let tail = format!("){{return\"/\"+{name}}}");
            if s[ye..].starts_with(&tail) {
                // "/"+Y -> "/oc/"+Y: after the slash that follows `return"`
                s.insert_str(ye + "){return\"/".len(), &format!("{}/", &OC[1..]));
                done = true;
            }
        }
        i = if done { y + 1 } else { y };
    }
    // asset paths written as literals (web workers, the icon sprite) do not go through the patched base above
    for q in ['"', '\'', '`'] {
        s = s.replace(&format!("{q}/assets/"), &format!("{q}{OC}/assets/"));
    }
    s
}

async fn send(method: &str, url: &str, headers: Vec<(String, String)>, body: http::Body) -> std::io::Result<hyper::Response<hyper::body::Incoming>> {
    let (stream, host, target) = net::connect(url).await?;
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(std::io::Error::other)?;
    tokio::task::spawn_local(conn);
    let mut req = hyper::Request::builder().method(method).uri(target).header("host", host);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let req = req.body(body).map_err(std::io::Error::other)?;
    tx.send_request(req).await.map_err(std::io::Error::other)
}

fn passthrough_body(resp: hyper::Response<hyper::body::Incoming>) -> http::Body {
    resp.into_body().map_err(std::io::Error::other).boxed_unsync()
}

fn query_without_t(req: &Req) -> String {
    let pairs: Vec<(&str, String)> = req.query.iter().filter(|(k, _)| k != "t").map(|(k, v)| (k.as_str(), v.clone())).collect();
    store::urlencode(&pairs)
}

/// A page or dashboard running on this PC (e.g. http://localhost:8090), fetched here and handed on.
pub async fn passthrough(app: &Shared, req: &Req, tok: &str, port: &str, path: &str) -> Resp {
    let Ok(port) = port.parse::<i64>() else { return error(422, "The port must be a number") };
    if port == app.cfg.borrow().port() as i64 || !(1..=65535).contains(&port) {
        return error(400, "That port cannot be shown.");
    }
    let mut fwd = vec![];
    for k in ["range", "if-range", "accept", "accept-language"] {
        if let Some(v) = req.headers.get(k).and_then(|v| v.to_str().ok()) {
            fwd.push((k.to_string(), v.to_string()));
        }
    }
    let q = if req.raw_query.is_empty() { String::new() } else { format!("?{}", req.raw_query) };
    let url = format!("http://127.0.0.1:{port}/{path}{q}");
    let Ok(Ok(up)) = tokio::time::timeout(Duration::from_secs(30), send("GET", &url, fwd, http::full(Bytes::new()))).await else {
        return error(502, &format!("Nothing is answering on port {port} of the PC."));
    };
    // a page may read (GET) only the port it was given with `avs view --api`, or its own server
    let st = store::get_state(&app.root);
    let api = st.get("api").and_then(Value::as_array).is_some_and(|a| a.iter().any(|p| p.as_i64() == Some(port)));
    let own = st.get("kind").and_then(Value::as_str) == Some("proxy") && st.get("port").and_then(Value::as_i64) == Some(port);
    let cors = api || own;
    let status = up.status().as_u16();
    let ctype = up.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if ctype.starts_with("text/html") && status == 200 {
        // make "/a/x" links point back through here
        let Ok(body) = up.into_body().collect().await else { return error(502, "The page stopped sending.") };
        let text = String::from_utf8_lossy(&body.to_bytes()).into_owned();
        let mut r = http::respond(200, Some("text/html; charset=utf-8"), rewrite_links(&text, &format!("/p/{tok}/{port}/")));
        if cors {
            http::header(&mut r, "access-control-allow-origin", "*");
        }
        return r;
    }
    let keep: Vec<(String, String)> = ["content-type", "content-length", "content-range", "accept-ranges", "last-modified"]
        .iter()
        .filter_map(|k| up.headers().get(*k).and_then(|v| v.to_str().ok()).map(|v| (k.to_string(), v.to_string())))
        .collect();
    let mut r = hyper::Response::new(passthrough_body(up));
    *r.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::BAD_GATEWAY);
    for (k, v) in keep {
        if let (Ok(k), Ok(v)) = (hyper::header::HeaderName::from_bytes(k.as_bytes()), hyper::header::HeaderValue::from_str(&v)) {
            r.headers_mut().insert(k, v);
        }
    }
    if cors {
        http::header(&mut r, "access-control-allow-origin", "*");
    }
    r
}

fn basic(auth: &(String, String)) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", auth.0, auth.1)))
}

/// The whole OpenCode app, not just its session API, travels through AVS's pairing cookie and tunnel.
pub async fn opencode(app: &Shared, req: &mut Req, path: &str) -> Resp {
    let Some((base, auth, _)) = files::opencode_target(app) else { return error(503, "OpenCode is not configured") };
    const HOP: [&str; 13] = ["host", "connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer",
        "transfer-encoding", "upgrade", "cookie", "authorization", "origin", "referer"];
    let mut headers: Vec<(String, String)> = req
        .headers
        .iter()
        .filter(|(k, _)| !HOP.contains(&k.as_str()))
        .filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string())))
        .collect();
    headers.push(("origin".into(), base.clone()));
    if let Some(a) = &auth {
        headers.push(("authorization".into(), basic(a)));
    }
    let q = query_without_t(req);
    let url = format!("{base}/{path}{}", if q.is_empty() { String::new() } else { format!("?{q}") });
    let method = req.method.to_string();
    let body = req.take().into_body().map_err(std::io::Error::other).boxed_unsync();
    let up = match tokio::time::timeout(Duration::from_secs(30), send(&method, &url, headers, body)).await {
        Ok(Ok(up)) => up,
        Ok(Err(e)) => return error(502, &format!("Could not reach OpenCode: {e}")),
        Err(_) => return error(502, "Could not reach OpenCode: timed out"),
    };
    let ctype = up.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let ends = |e: &str| path.ends_with(e);
    let rewrite = ctype.contains("html") || ctype.contains("javascript") || ctype.contains("css") || ends(".html") || ends(".js") || ends(".css");
    let mut drop = vec!["connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"];
    if rewrite {
        drop.extend(["content-length", "content-encoding", "etag", "content-md5"]);
    }
    let status = up.status();
    let mut out_headers = hyper::HeaderMap::new();
    for (k, v) in up.headers() {
        if !drop.contains(&k.as_str()) {
            out_headers.append(k.clone(), v.clone());
        }
    }
    if let Some(loc) = up.headers().get("location").and_then(|v| v.to_str().ok())
        && loc.starts_with('/')
        && !loc.starts_with("//")
        && let Ok(v) = hyper::header::HeaderValue::from_str(&format!("{OC}{loc}"))
    {
        out_headers.insert("location", v);
    }
    let mut r = if rewrite {
        let Ok(body) = up.into_body().collect().await else { return error(502, "Could not reach OpenCode") };
        let text = String::from_utf8_lossy(&body.to_bytes()).into_owned();
        let text = if ctype.contains("html") || ends(".html") {
            opencode_html(&text)
        } else if ctype.contains("css") || ends(".css") {
            opencode_css(&text)
        } else {
            opencode_javascript(&text)
        };
        hyper::Response::new(http::full(text))
    } else {
        hyper::Response::new(passthrough_body(up))
    };
    *r.status_mut() = status;
    *r.headers_mut() = out_headers;
    r
}

type Upstream = tokio_tungstenite::WebSocketStream<Box<dyn net::Io>>;

async fn ws_connect(url: &str, origin: &str, auth: &Option<(String, String)>) -> std::io::Result<Upstream> {
    let http_url = url.replacen("ws://", "http://", 1).replacen("wss://", "https://", 1);
    let (stream, _, _) = net::connect(&http_url).await?;
    let mut req = url.into_client_request().map_err(std::io::Error::other)?;
    req.headers_mut().insert("origin", origin.parse().map_err(std::io::Error::other)?);
    if let Some(a) = auth {
        req.headers_mut().insert("authorization", basic(a).parse().map_err(std::io::Error::other)?);
    }
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default().max_message_size(None).max_frame_size(None);
    let (ws, _) = tokio_tungstenite::client_async_with_config(req, stream, Some(config)).await.map_err(std::io::Error::other)?;
    Ok(ws)
}

async fn close(ws: &mut http::Ws, code: u16, reason: &str) {
    let frame = CloseFrame { code: code.into(), reason: reason.to_string().into() };
    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(Some(frame))).await;
}

/// OpenCode's own WebSockets, through the same AVS cookie and peer check as everything else.
pub fn opencode_socket(app: &Shared, req: &mut Req, path: &str) -> Resp {
    let target = files::opencode_target(app);
    let q = query_without_t(req);
    let path = path.to_string();
    http::upgrade(req, move |mut ws| async move {
        let Some((base, auth, _)) = target else {
            close(&mut ws, 4503, "").await;
            return;
        };
        let scheme = if base.starts_with("https:") { "wss:" } else { "ws:" };
        let url = format!("{scheme}{}/{path}{}", base.split_once(':').map(|x| x.1).unwrap_or(""), if q.is_empty() { String::new() } else { format!("?{q}") });
        let Ok(up) = ws_connect(&url, &base, &auth).await else {
            close(&mut ws, 1011, "").await;
            return;
        };
        let (mut up_tx, mut up_rx) = up.split();
        let (mut tx, mut rx) = ws.split();
        let down = async {
            while let Some(Ok(m)) = up_rx.next().await {
                if matches!(m, Message::Text(_) | Message::Binary(_)) && tx.send(m).await.is_err() {
                    break;
                }
            }
        };
        let upward = async {
            while let Some(Ok(m)) = rx.next().await {
                match m {
                    Message::Close(_) => break,
                    Message::Text(_) | Message::Binary(_) => {
                        if up_tx.send(m).await.is_err() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        };
        tokio::select! { _ = down => {}, _ = upward => {} }
        let _ = up_tx.close().await;
        if let Ok(mut ws) = tx.reunite(rx) {
            let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
        }
    })
}

/// One of OpenCode's event streams (/event, /global/event, ...) carried over a WebSocket. Cloudflare's quick tunnel holds
/// a streamed HTTP response back until tens of KB have built up; WebSocket frames pass through at once. Each message is
/// a piece of the upstream text/event-stream, unchanged.
pub fn opencode_stream(app: &Shared, req: &mut Req, path: &str) -> Resp {
    let target = files::opencode_target(app);
    let q = query_without_t(req);
    let directory = req.q("directory").map(str::to_string).unwrap_or_else(|| app.cfg.borrow().str("opencode_directory").to_string());
    let path = path.to_string();
    http::upgrade(req, move |mut ws| async move {
        let Some((base, auth, _)) = target.filter(|_| path.ends_with("event")) else {
            close(&mut ws, 4404, "").await; // event streams only; everything else uses the HTTP proxy
            return;
        };
        let mut headers = vec![("accept".to_string(), "text/event-stream".to_string()), ("accept-encoding".into(), "identity".into())];
        if !directory.is_empty() {
            headers.push(("x-opencode-directory".into(), directory));
        }
        if let Some(a) = &auth {
            headers.push(("authorization".into(), basic(a)));
        }
        let url = format!("{base}/{path}{}", if q.is_empty() { String::new() } else { format!("?{q}") });
        let up = match tokio::time::timeout(Duration::from_secs(30), send("GET", &url, headers, http::full(Bytes::new()))).await {
            Ok(Ok(up)) => up,
            _ => {
                close(&mut ws, 1011, "Could not reach OpenCode").await;
                return;
            }
        };
        if up.status() != 200 {
            close(&mut ws, 4502, &format!("OpenCode answered {}", up.status().as_u16())).await;
            return;
        }
        let mut body = up.into_body();
        let (mut tx, mut rx) = ws.split();
        let pump = async {
            let mut pending = Vec::new();
            while let Some(Ok(frame)) = body.frame().await {
                let Ok(data) = frame.into_data() else { continue };
                pending.extend_from_slice(&data);
                // send whole UTF-8 characters only
                let cut = match std::str::from_utf8(&pending) {
                    Ok(_) => pending.len(),
                    Err(e) => e.valid_up_to(),
                };
                if cut == 0 {
                    continue;
                }
                let text = String::from_utf8_lossy(&pending[..cut]).into_owned();
                pending.drain(..cut);
                if tx.send(Message::text(text)).await.is_err() {
                    break;
                }
            }
        };
        let watch = async { while let Some(Ok(m)) = rx.next().await { if matches!(m, Message::Close(_)) { break; } } };
        tokio::select! { _ = pump => {}, _ = watch => {} }
        if let Ok(mut ws) = tx.reunite(rx) {
            let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn links_and_bundles() {
        assert_eq!(rewrite_links(r#"<audio src="/a/x.wav"></audio><a href="//o/y">z</a><img src="rel.png"><x data-src="/q">"#, "/p/T/9/"),
                   r#"<audio src="/p/T/9/a/x.wav"></audio><a href="//o/y">z</a><img src="rel.png"><x data-src="/p/T/9/q">"#);
        assert_eq!(opencode_html("<html><head lang=x><script src='/a.js'>"), "<html><head lang=x><script src=\"/static/oc-stream.js\"></script><script src='/oc/a.js'>");
        assert_eq!(opencode_css("a{b:url(/x.png)} c{d:url('/y')} e{f:url(//z)}"), "a{b:url(/oc/x.png)} c{d:url('/oc/y')} e{f:url(//z)}");
        let js = r#"Xe=()=>location.hostname.includes("opencode.ai")?"http://localhost:4096":location.origin;f(Ab,{get component(){return cd.router??ef}});Gh=function(ij){return"/"+ij};x="/assets/w.js""#;
        assert_eq!(opencode_javascript(js),
                   r#"Xe=()=>location.hostname.includes("opencode.ai")?"http://localhost:4096":location.origin+"/oc";f(Ab,{base:"/oc",get component(){return cd.router??ef}});Gh=function(ij){return"/oc/"+ij};x="/oc/assets/w.js""#);
    }
}
