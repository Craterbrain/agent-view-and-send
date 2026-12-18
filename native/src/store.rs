//! Shared bits of AVS: the config, the three folders, the "what is on screen" state, safe file names, comments.
//!
//! Everything is plain files under the AVS folder (default ~/AVS), so the agent-side command needs no network:
//!   outbox/  files the agent sends to the person        (the person downloads them)
//!   inbox/   files the person sends to the agent        (the agent reads them)
//!   view/    pages the agent shows in the View tab
//!   state.json  what the View tab shows right now
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const BOXES: [&str; 2] = ["outbox", "inbox"];
const LOOPBACK: [&str; 2] = ["127.0.0.0/8", "::1/128"];

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

pub fn config_path() -> PathBuf {
    std::env::var_os("AVS_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config/avs/config.json"))
}

fn defaults() -> Map<String, Value> {
    let v = json!({
        "port": 8787,
        "root": home().join("AVS").to_string_lossy(),
        "lan_host": "",
        "relay": true,
        "ntfy": "https://ntfy.sh",
        "allow": ["127.0.0.0/8", "::1/128", "192.168.0.0/16", "10.0.0.0/8", "172.16.0.0/12", "fe80::/10", "fd00::/8"],
        "tunnel_only": false,
        "tls_port": 8788,
        "max_upload_mb": 2048,
        "outbox_keep_days": 0,
        "view_keep_hours": 2,
        "opencode_url": "",
        "opencode_directory": "",
        "codex": "codex",
        "codex_directory": "",
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

/// The merged config: the defaults, then the file. Unknown keys are kept.
#[derive(Clone, Debug)]
pub struct Config(pub Map<String, Value>);

impl Config {
    pub fn get(&self, k: &str) -> Option<&Value> {
        self.0.get(k).filter(|v| !v.is_null())
    }
    pub fn str(&self, k: &str) -> &str {
        self.get(k).and_then(Value::as_str).unwrap_or("")
    }
    pub fn f64(&self, k: &str, default: f64) -> f64 {
        self.get(k).and_then(Value::as_f64).unwrap_or(default)
    }
    pub fn u64(&self, k: &str, default: u64) -> u64 {
        self.get(k)
            .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.) as u64)))
            .unwrap_or(default)
    }
    /// Python truthiness for the flags the config holds.
    pub fn flag(&self, k: &str) -> bool {
        truthy(self.get(k))
    }
    pub fn token(&self) -> &str {
        self.str("token")
    }
    pub fn port(&self) -> u16 {
        self.u64("port", 8787) as u16
    }
    pub fn section(&self, k: &str) -> Map<String, Value> {
        self.get(k).and_then(Value::as_object).cloned().unwrap_or_default()
    }
}

pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let mut filled = 0;
    while filled < N {
        let n = unsafe { libc::getrandom(b[filled..].as_mut_ptr().cast(), N - filled, 0) };
        if n > 0 {
            filled += n as usize;
        } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            panic!("no system randomness");
        }
    }
    b
}

pub fn token_urlsafe<const N: usize>() -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<N>())
}

pub fn token_hex<const N: usize>() -> String {
    random_bytes::<N>().iter().map(|b| format!("{b:02x}")).collect()
}

/// json.dumps(x, indent=1)
pub fn pretty(v: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(v, &mut ser).expect("JSON values serialize");
    out
}

fn read_object(p: &Path) -> Map<String, Value> {
    fs::read(p)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn write_private(p: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    fs::write(p, data)?;
    fs::set_permissions(p, fs::Permissions::from_mode(0o600))
}

/// Read one complete snapshot. Live reconfiguration must fail closed on invalid JSON.
pub fn checked_config() -> io::Result<Config> {
    let file: Map<String, Value> = serde_json::from_slice(&fs::read(config_path())?)?;
    let mut full = defaults();
    full.extend(file);
    Ok(Config(full))
}

pub fn load_config(create: bool) -> Config {
    let path = config_path();
    let file = read_object(&path);
    let mut full = defaults();
    full.extend(file.clone());
    let has = |k: &str| full.get(k).is_some_and(|v| truthy(Some(v)));
    let new_install = !has("token");
    if !(has("token") && has("topic")) {
        let token = if has("token") { full["token"].clone() } else { json!(token_urlsafe::<24>()) };
        let topic = if has("topic") { full["topic"].clone() } else { json!(format!("avs-{}", token_urlsafe::<18>())) };
        full.insert("token".into(), token.clone());
        full.insert("topic".into(), topic.clone());
        if create {
            let mut cur = file;
            if new_install {
                cur.insert("device_only".into(), json!(true));
                full.insert("device_only".into(), json!(true));
            }
            cur.insert("token".into(), token);
            cur.insert("topic".into(), topic);
            let _ = write_private(&path, &pretty(&Value::Object(cur)));
        }
    }
    Config(full)
}

pub fn expand(p: &str) -> PathBuf {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

pub fn root_of(cfg: &Config) -> PathBuf {
    let r = expand(cfg.str("root"));
    for d in ["outbox", "inbox", "view"] {
        let _ = fs::create_dir_all(r.join(d));
    }
    r
}

/// The advisory lock `avs restart` holds exclusively while it hands the service over. Work submissions take it shared.
pub struct RestartLock(Option<fs::File>);
impl RestartLock {
    pub fn acquired(&self) -> bool {
        self.0.is_some()
    }
}
pub fn restart_lock(exclusive: bool) -> RestartLock {
    use std::os::fd::AsRawFd;
    let path = config_path().parent().map(|d| d.join("restart.lock")).unwrap_or_else(|| "restart.lock".into());
    let Ok(f) = fs::OpenOptions::new().append(true).create(true).open(&path) else {
        return RestartLock(None);
    };
    let op = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH };
    if unsafe { libc::flock(f.as_raw_fd(), op | libc::LOCK_NB) } == 0 { RestartLock(Some(f)) } else { RestartLock(None) }
}

fn in_network(a: IpAddr, net: &str) -> bool {
    let (base, bits) = match net.split_once('/') {
        Some((b, n)) => (b, n.parse::<u32>().ok()),
        None => (net, None),
    };
    let Ok(base) = base.parse::<IpAddr>() else { return false };
    match (a, base) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let n = bits.unwrap_or(32).min(32);
            let mask = if n == 0 { 0 } else { u32::MAX << (32 - n) };
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let n = bits.unwrap_or(128).min(128);
            let mask = if n == 0 { 0 } else { u128::MAX << (128 - n) };
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

/// Who may connect directly: this machine and the networks in "allow" (only this machine when tunnel_only).
pub fn allowed(ip: &str, cfg: &Config) -> bool {
    let Ok(mut a) = ip.split('%').next().unwrap_or("").parse::<IpAddr>() else { return false };
    if let IpAddr::V6(v6) = a
        && let Some(v4) = v6.to_ipv4_mapped()
    {
        a = IpAddr::V4(v4);
    }
    if cfg.flag("tunnel_only") {
        return LOOPBACK.iter().any(|n| in_network(a, n));
    }
    cfg.get("allow")
        .and_then(Value::as_array)
        .is_some_and(|nets| nets.iter().filter_map(Value::as_str).any(|n| in_network(a, n)))
}

/// A plain file name: no folders, no leading dot, no odd characters.
pub fn safe_name(name: &str) -> String {
    let n = name.replace('\\', "/");
    let base = n.rsplit('/').next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .map(|c| if c.is_alphanumeric() || "_.- ()[]+,&'’".contains(c) { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').trim();
    let cut: String = cleaned.chars().take(180).collect();
    if cut.is_empty() { "file".into() } else { cut }
}

/// (stem, suffix) the way Python's PurePath splits a file name.
pub fn split_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// folder/name, or folder/name (2).ext if that exists. Nothing is ever overwritten.
pub fn unique(folder: &Path, name: &str) -> PathBuf {
    let name = safe_name(name);
    let mut p = folder.join(&name);
    let (stem, suf) = split_suffix(&name);
    let mut i = 2;
    while p.symlink_metadata().is_ok() {
        p = folder.join(format!("{stem} ({i}){suf}"));
        i += 1;
    }
    p
}

pub fn secs(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.)
}

pub fn now() -> f64 {
    secs(SystemTime::now())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub size: u64,
    pub time: f64,
    pub created: f64,
}

impl Row {
    pub fn json(&self) -> Value {
        json!({"name": self.name, "size": self.size, "time": self.time, "created": self.created})
    }
}

pub fn listing(root: &Path, boxname: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Ok(rd) = fs::read_dir(root.join(boxname)) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(md) = fs::metadata(e.path()) else { continue };
            if !md.is_file() || name.starts_with('.') {
                continue;
            }
            let time = md.modified().map(secs).unwrap_or(0.);
            let created = md
                .created()
                .map(secs)
                .unwrap_or_else(|_| md.ctime() as f64 + md.ctime_nsec() as f64 / 1e9);
            rows.push(Row { name, size: md.len(), time, created });
        }
    }
    rows.sort_by(|a, b| b.time.total_cmp(&a.time));
    rows
}

pub fn listing_json(root: &Path, boxname: &str) -> Value {
    Value::Array(listing(root, boxname).iter().map(Row::json).collect())
}

/// base/rel if it stays under base and exists, else None (blocks ../ tricks and symlinks that leave base).
pub fn inside(base: &Path, rel: &str) -> Option<PathBuf> {
    let p = base.join(rel.trim_start_matches('/')).canonicalize().ok()?;
    let b = base.canonicalize().ok()?;
    p.starts_with(&b).then_some(p)
}

// ---- local time --------------------------------------------------------------------------------------------------------

pub fn strftime(fmt: &str, t: f64) -> String {
    let tt = t as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&tt, &mut tm) };
    let Ok(f) = std::ffi::CString::new(fmt) else { return String::new() };
    let mut buf = [0u8; 128];
    let n = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), f.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

// ---- what the View tab shows -------------------------------------------------------------------------------------------

pub fn get_state(root: &Path) -> Map<String, Value> {
    match fs::read(root.join("state.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        Some(Value::Object(m)) => m,
        _ => match json!({"kind": "none", "rev": 0}) {
            Value::Object(m) => m,
            _ => unreachable!(),
        },
    }
}

pub fn set_state(root: &Path, view: Map<String, Value>) -> io::Result<Map<String, Value>> {
    let mut st = view;
    let rev = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    st.insert("rev".into(), json!(rev));
    st.insert("at".into(), json!(strftime("%H:%M:%S", now())));
    let tmp = root.join("state.json.tmp");
    fs::write(&tmp, serde_json::to_vec(&st)?)?;
    fs::rename(&tmp, root.join("state.json"))?;
    Ok(st)
}

pub fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub fn clear(root: &Path) -> io::Result<Map<String, Value>> {
    set_state(root, obj(json!({"kind": "none"})))
}

pub struct Url<'a> {
    pub scheme: &'a str,
    pub host: String,
    pub port: Option<u16>,
    pub path: &'a str,
    pub query: &'a str,
    pub userinfo: &'a str,
    pub authority: &'a str,
}

/// The parts of an absolute http(s) address, like urllib.parse.urlsplit.
pub fn split_url(url: &str) -> Option<Url<'_>> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let tail = &rest[end..];
    let tail = tail.split('#').next().unwrap_or("");
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let (userinfo, hostport) = authority.rsplit_once('@').unwrap_or(("", authority));
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        (h.to_string(), after.strip_prefix(':'))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (hostport.to_string(), None),
        }
    };
    let port = match port {
        Some("") | None => None,
        Some(p) => Some(p.parse::<u16>().ok()?),
    };
    Some(Url { scheme, host: host.to_ascii_lowercase(), port, path, query, userinfo, authority })
}

pub fn show_url(root: &Path, url: &str, title: &str) -> Result<Map<String, Value>, String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("A web address must start with http:// or https://".into());
    }
    let title = if title.is_empty() { url } else { title };
    let u = split_url(url).ok_or("That web address could not be read.")?;
    let st = if ["localhost", "127.0.0.1", "::1"].contains(&u.host.as_str()) {
        let port = u.port.unwrap_or(if u.scheme == "https" { 443 } else { 80 });
        let rest = u.path.trim_start_matches('/').to_string() + &if u.query.is_empty() { String::new() } else { format!("?{}", u.query) };
        json!({"kind": "proxy", "port": port, "rest": rest, "title": title})
    } else {
        json!({"kind": "url", "url": url, "title": title})
    };
    set_state(root, obj(st)).map_err(|e| e.to_string())
}

pub fn slot_name() -> String {
    format!("{}-{}", strftime("%Y%m%d-%H%M%S", now()), token_hex::<2>())
}

fn copy_times(src: &fs::Metadata, dest: &Path) {
    if let (Ok(m), Ok(f)) = (src.modified(), fs::File::options().write(true).open(dest)) {
        let _ = f.set_times(fs::FileTimes::new().set_modified(m).set_accessed(src.accessed().unwrap_or(m)));
    }
}

/// shutil.copy2: contents, permission bits and times.
pub fn copy2(src: &Path, dest: &Path) -> io::Result<()> {
    fs::copy(src, dest)?;
    copy_times(&fs::metadata(src)?, dest);
    Ok(())
}

/// shutil.copytree (symlinks followed).
pub fn copy_tree(src: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let to = dest.join(e.file_name());
        if fs::metadata(e.path())?.is_dir() {
            copy_tree(&e.path(), &to)?;
        } else {
            copy2(&e.path(), &to)?;
        }
    }
    Ok(())
}

pub fn absolute(p: &Path) -> PathBuf {
    let p = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    p.canonicalize().unwrap_or(p)
}

/// Copy a page (an .html file, an image, a PDF, text, or a folder with index.html) into view/ and show it.
pub fn show_path(root: &Path, src: &Path, title: &str) -> Result<Map<String, Value>, String> {
    let src = absolute(&expand(&src.to_string_lossy()));
    let Ok(md) = fs::metadata(&src) else { return Err(format!("{} does not exist.", src.display())) };
    let slot = slot_name();
    let dest = root.join("view").join(&slot);
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let entry = if md.is_dir() {
        if !src.join("index.html").is_file() {
            return Err("A folder needs an index.html in it.".into());
        }
        copy_tree(&src, &dest).map_err(|e| e.to_string())?;
        "index.html".to_string()
    } else {
        fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
        let entry = safe_name(&name);
        copy2(&src, &dest.join(&entry)).map_err(|e| e.to_string())?;
        entry
    };
    let title = if title.is_empty() { name } else { title.to_string() };
    set_state(root, obj(json!({"kind": "file", "path": format!("{slot}/{entry}"), "title": title}))).map_err(|e| e.to_string())
}

pub fn show_html(root: &Path, html: &str, title: &str) -> io::Result<Map<String, Value>> {
    let slot = slot_name();
    let d = root.join("view").join(&slot);
    fs::create_dir_all(&d)?;
    fs::write(d.join("index.html"), html)?;
    let title = if title.is_empty() { "Page from the agent" } else { title };
    set_state(root, obj(json!({"kind": "file", "path": format!("{slot}/index.html"), "title": title})))
}

pub fn send_file(root: &Path, src: &Path, mv: bool) -> Result<PathBuf, String> {
    let src = absolute(&expand(&src.to_string_lossy()));
    if !src.is_file() {
        return Err(format!("{} is not a file (zip a folder first).", src.display()));
    }
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let dest = unique(&root.join("outbox"), &name);
    let r = if mv {
        fs::rename(&src, &dest).or_else(|_| copy2(&src, &dest).and_then(|_| fs::remove_file(&src)))
    } else {
        copy2(&src, &dest)
    };
    r.map_err(|e| e.to_string())?;
    Ok(dest)
}

/// Removes outbox files last changed more than `days` days ago and returns their names. days <= 0 removes nothing.
pub fn clean_outbox(root: &Path, days: f64, dry_run: bool) -> Vec<String> {
    if days <= 0. {
        return vec![];
    }
    let cutoff = now() - days * 86400.;
    let mut gone = vec![];
    for r in listing(root, "outbox") {
        if r.time < cutoff {
            if !dry_run {
                let _ = fs::remove_file(root.join("outbox").join(&r.name));
            }
            gone.push(r.name);
        }
    }
    gone
}

// ---- pairing -----------------------------------------------------------------------------------------------------------

/// This machine's address on the home network (the one the default route uses).
pub fn lan_address() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("192.0.2.1:9")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".into())
}

pub fn tls_dir() -> PathBuf {
    config_path().parent().map(|d| d.join("tls")).unwrap_or_else(|| "tls".into())
}

/// This PC's own TLS certificate and key for the home network (made once, self-signed, ten years). The phone does
/// not trust it by any authority: the pairing link carries its key's fingerprint, and the phone accepts that key only.
pub fn tls_files() -> io::Result<(PathBuf, PathBuf)> {
    let d = tls_dir();
    let (cert, key) = (d.join("cert.pem"), d.join("key.pem"));
    if !(cert.exists() && key.exists()) {
        fs::create_dir_all(&d)?;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700))?;
        let out = std::process::Command::new("openssl")
            .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-keyout"])
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .args(["-days", "3650", "-subj", "/CN=AVS"])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(String::from_utf8_lossy(&out.stderr).into_owned()));
        }
        fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    }
    Ok((cert, key))
}

/// SHA-256 of the certificate's public key (SPKI, DER), base64url without padding: what the phone pins.
pub fn tls_fingerprint() -> io::Result<String> {
    use base64::Engine;
    use sha2::Digest;
    let (cert, _) = tls_files()?;
    let der = rustls_pemfile::certs(&mut io::BufReader::new(fs::File::open(cert)?))
        .next()
        .ok_or(io::ErrorKind::InvalidData)??;
    let spki = crate::der::spki(&der).ok_or(io::ErrorKind::InvalidData)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sha2::Sha256::digest(spki)))
}

pub fn urlencode(pairs: &[(&str, String)]) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

/// What the QR code holds. The Android app reads it once and keeps it.
pub fn pairing_link(cfg: &Config, seed: &str) -> Result<String, String> {
    if cfg.flag("tunnel_only") && !cfg.flag("relay") {
        return Err("\"tunnel_only\" needs \"relay\": true, or the phone has no way to reach the PC.".into());
    }
    let mut q: Vec<(&str, String)> = vec![("seed", seed.to_string())];
    let host = || if cfg.str("lan_host").is_empty() { lan_address() } else { cfg.str("lan_host").to_string() };
    if !cfg.flag("tunnel_only") && !cfg.flag("loopback_only") && cfg.flag("tls_port") {
        q.push(("lans", format!("https://{}:{}", host(), cfg.u64("tls_port", 0))));
    } else if !cfg.flag("relay") {
        return Err("Phone pairing requires LAN TLS or the HTTPS tunnel.".into());
    }
    if cfg.flag("tls_port") || cfg.flag("relay") {
        q.push(("fp", tls_fingerprint().map_err(|e| format!("Could not read the TLS key: {e}"))?));
    }
    if cfg.flag("relay") {
        q.push(("topic", cfg.str("topic").to_string()));
        q.push(("ntfy", cfg.str("ntfy").to_string()));
    }
    Ok(format!("avs://pair?{}", urlencode(&q)))
}

/// Remember where the phone's UnifiedPush distributor wants alerts sent; "" forgets it (alerts go back to the ntfy topic).
pub fn set_push_endpoint(url: &str) -> io::Result<()> {
    let path = config_path();
    let mut cur = read_object(&path);
    if url.is_empty() {
        cur.remove("push_endpoint");
    } else {
        cur.insert("push_endpoint".into(), json!(url));
    }
    write_private(&path, &pretty(&Value::Object(cur)))
}

pub fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Tell the phone something happened. Through UnifiedPush when the phone gave its push address, else as a message on the
/// secret ntfy topic the app listens to. Never fails: a missing network only means no notification.
pub async fn notify(cfg: &Config, title: &str, text: &str) -> bool {
    let endpoint = cfg.str("push_endpoint");
    if !endpoint.is_empty() {
        let body = serde_json::to_vec(&json!({"title": chars(title, 80), "text": chars(text, 300)})).unwrap_or_default();
        let headers = [("Content-Type", "application/json"), ("User-Agent", "avs")];
        return crate::net::fetch("POST", endpoint, &headers, body, Duration::from_secs(6))
            .await
            .is_ok_and(|r| (200..300).contains(&r.status));
    }
    if !cfg.flag("relay") {
        return false;
    }
    publish(cfg.str("ntfy"), cfg.str("topic"), &chars(text, 300), &chars(title, 80), "avs-event", 6).await
}

pub fn notify_blocking(cfg: &Config, title: &str, text: &str) -> bool {
    crate::net::block_on(notify(cfg, title, text))
}

pub async fn publish(ntfy: &str, topic: &str, text: &str, title: &str, tags: &str, timeout: u64) -> bool {
    let url = format!("{}/{}", ntfy.trim_end_matches('/'), topic);
    let headers = [("Title", title), ("Cache", "yes"), ("Tags", tags)];
    crate::net::fetch("POST", &url, &headers, text.as_bytes().to_vec(), Duration::from_secs(timeout))
        .await
        .is_ok_and(|r| r.status < 400)
}

// ---- noticing uploads --------------------------------------------------------------------------------------------------

fn seen(root: &Path) -> HashSet<String> {
    fs::read(root.join(".seen.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<String>>(&b).ok())
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// Inbox files the agent has not been told about yet (oldest first).
pub fn unseen(root: &Path) -> Vec<Row> {
    let s = seen(root);
    let mut rows: Vec<Row> = listing(root, "inbox").into_iter().filter(|r| !s.contains(&r.name)).collect();
    rows.sort_by(|a, b| a.time.total_cmp(&b.time));
    rows
}

pub fn mark_seen(root: &Path, names: &[String]) {
    let mut s: Vec<String> = seen(root).into_iter().chain(names.iter().cloned()).collect::<HashSet<_>>().into_iter().collect();
    s.sort();
    let _ = fs::write(root.join(".seen.json"), serde_json::to_vec(&s).unwrap_or_default());
}

// ---- comments the person writes on pages -------------------------------------------------------------------------------
// comments.json: {page: {"title": ..., "src": the Markdown file it came from, "items": {item: {"text": ..., "time": ...}}}}.
// An item is "" for the comment on the whole page, or the name of a checklist item. Saving an empty text removes it.

static COMMENT_LOCK: Mutex<()> = Mutex::new(());

pub fn comments_load(root: &Path) -> Map<String, Value> {
    read_object(&root.join("comments.json"))
}

pub fn comment_set(root: &Path, page: &str, item: &str, text: &str, title: &str, src: &str) -> io::Result<()> {
    let _g = COMMENT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = comments_load(root);
    let pg = data
        .entry(page.to_string())
        .or_insert_with(|| json!({"title": title, "src": src, "items": {}}));
    if !pg.is_object() {
        *pg = json!({"title": title, "src": src, "items": {}});
    }
    let pg = pg.as_object_mut().expect("object");
    if !title.is_empty() {
        pg.insert("title".into(), json!(title));
    } else if !pg.contains_key("title") {
        pg.insert("title".into(), json!(""));
    }
    if !src.is_empty() {
        pg.insert("src".into(), json!(src));
    } else if !pg.contains_key("src") {
        pg.insert("src".into(), json!(""));
    }
    let items = pg.entry("items").or_insert_with(|| json!({}));
    if !items.is_object() {
        *items = json!({});
    }
    let items = items.as_object_mut().expect("object");
    if text.trim().is_empty() {
        items.remove(item);
    } else {
        items.insert(item.to_string(), json!({"text": text, "time": now()}));
    }
    if items.is_empty() {
        data.remove(page);
    }
    let tmp = root.join("comments.json.tmp");
    fs::write(&tmp, pretty(&Value::Object(data)))?;
    fs::rename(&tmp, root.join("comments.json"))
}

pub fn comments_for(root: &Path, page: &str) -> Value {
    comments_load(root)
        .get(page)
        .and_then(|p| p.get("items"))
        .cloned()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

#[derive(Clone, Debug)]
pub struct Comment {
    pub page: String,
    pub title: String,
    pub src: String,
    pub item: String,
    pub text: String,
    pub time: f64,
}

impl Comment {
    pub fn json(&self) -> Value {
        json!({"page": self.page, "title": self.title, "src": self.src, "item": self.item, "text": self.text, "time": self.time})
    }
    fn key(&self) -> String {
        format!("{}\x1f{}", self.page, self.item)
    }
}

/// Every comment as a flat row, oldest first.
pub fn comment_rows(root: &Path) -> Vec<Comment> {
    let mut rows = vec![];
    for (page, pg) in comments_load(root) {
        let s = |k: &str| pg.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        if let Some(items) = pg.get("items").and_then(Value::as_object) {
            for (item, v) in items {
                rows.push(Comment {
                    page: page.clone(),
                    title: s("title"),
                    src: s("src"),
                    item: item.clone(),
                    text: v.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                    time: v.get("time").and_then(Value::as_f64).unwrap_or(0.),
                });
            }
        }
    }
    rows.sort_by(|a, b| a.time.total_cmp(&b.time));
    rows
}

fn seen_comments(root: &Path) -> BTreeMap<String, Value> {
    fs::read(root.join(".seen-comments.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Comments written or changed since the agent last looked.
pub fn comments_unseen(root: &Path) -> Vec<Comment> {
    let seen = seen_comments(root);
    comment_rows(root)
        .into_iter()
        .filter(|r| seen.get(&r.key()).and_then(Value::as_f64) != Some(r.time))
        .collect()
}

pub fn comments_mark_seen(root: &Path, rows: &[Comment]) {
    let mut seen = seen_comments(root);
    for r in rows {
        seen.insert(r.key(), json!(r.time));
    }
    let _ = fs::write(root.join(".seen-comments.json"), serde_json::to_vec(&seen).unwrap_or_default());
}

/// Block until the person sends a file or writes a comment (or the timeout passes; 0 = wait forever).
/// Returns (new files, new comments), both marked seen.
pub fn wait_for_event(root: &Path, timeout: f64, poll: f64) -> (Vec<Row>, Vec<Comment>) {
    let end = (timeout > 0.).then(|| now() + timeout);
    loop {
        if unseen(root).iter().any(|r| !r.name.ends_with(".part")) || !comments_unseen(root).is_empty() {
            std::thread::sleep(Duration::from_millis(500)); // let a file that was still being written finish
            let files = unseen(root);
            let notes = comments_unseen(root);
            mark_seen(root, &files.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
            comments_mark_seen(root, &notes);
            return (files, notes);
        }
        if end.is_some_and(|e| now() > e) {
            return (vec![], vec![]);
        }
        std::thread::sleep(Duration::from_secs_f64(poll));
    }
}

/// The executable on PATH, like shutil.which.
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let ok = |p: &Path| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') {
        let p = PathBuf::from(name);
        return ok(&p).then_some(p);
    }
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| ok(p)))
        .unwrap_or(None)
}

/// Where this checkout lives (native/target/<profile>/avs is three folders below it).
pub fn repo_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("AVS_REPO") {
        return d.into();
    }
    let exe = std::env::current_exe().and_then(|p| p.canonicalize()).unwrap_or_default();
    exe.ancestors()
        .find(|d| d.join("native/Cargo.toml").is_file())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home().join("Documents/agent-view-send"))
}

pub fn write_all(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = fs::File::create(path)?;
    f.write_all(data)
}

pub type Counts = HashMap<String, usize>;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names() {
        assert_eq!(safe_name("../../evil.txt"), "evil.txt");
        assert_eq!(safe_name("..\\a b?.txt"), "a b_.txt");
        assert_eq!(safe_name("..."), "file");
        assert_eq!(split_suffix("a.tar.gz"), ("a.tar", ".gz"));
        assert_eq!(split_suffix(".x"), (".x", ""));
    }
    #[test]
    fn networks() {
        let cfg = Config(defaults());
        assert!(allowed("192.168.1.20", &cfg) && allowed("::ffff:127.0.0.1", &cfg) && allowed("fe80::1%eth0", &cfg));
        assert!(!allowed("8.8.8.8", &cfg) && !allowed("nope", &cfg));
        let mut closed = cfg.clone();
        closed.0.insert("tunnel_only".into(), json!(true));
        assert!(allowed("::1", &closed) && allowed("127.0.0.1", &closed) && !allowed("10.0.0.5", &closed));
    }
    #[test]
    fn urls() {
        let u = split_url("http://user:pw@[::1]:8090/x/y?a=1#f").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path, u.query, u.userinfo), ("::1", Some(8090), "/x/y", "a=1", "user:pw"));
        let u = split_url("https://Example.com").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path), ("example.com", None, ""));
    }
}
