//! `avs show` of Markdown: turn Markdown into a small, nice-looking site and show it in the View tab.
//!
//! The agent writes Markdown anyway, so this renders it with Hugo (one static-site binary, builds in a blink) instead of
//! hand-writing HTML pages. Pages accumulate: `avs show a.md` then `avs show b.md` leaves both up, behind a Contents
//! drawer; `avs show --reset` starts a fresh set.
//!
//! Nothing is copied or edited. Hugo mounts each Markdown file, and only the image files that page refers to, straight from
//! where they live (`files = [...]` in its config makes it see exactly those and nothing else in the folder); the title,
//! order and address of each page come from the site config, not from the file. A small watcher then rebuilds when a
//! source file changes, so the phone follows edits as they are made. It stops by itself as soon as something else is shown.
use crate::store::{self, obj};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const CONFIG: &str = include_str!("view/hugo.toml");
const BASEOF: &str = include_str!("view/baseof.html");
const SINGLE: &str = include_str!("view/single.html");
const INDEX: &str = include_str!("view/index.html");

pub const MARKER: &str = ".avs-view"; // inside a built page folder: `avs view` made it, so it may replace or prune it
const ASSET_EXT: [&str; 13] =
    [".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".avif", ".bmp", ".ico", ".js", ".mjs", ".css", ".json"];

type Page = Map<String, Value>;

#[derive(Debug, PartialEq)]
pub enum Kind {
    Url,
    Markdown,
    Path,
}

/// What `avs show` should do with one target: a web address, Markdown (a file, or a folder of them with no index.html of
/// its own: rendered here) or a path (any other file, or a folder with an index.html: shown as it is).
pub fn kind_of(target: &str) -> Kind {
    if target.starts_with("http://") || target.starts_with("https://") {
        return Kind::Url;
    }
    let p = store::expand(target);
    if is_markdown(&p) {
        return Kind::Markdown;
    }
    if p.is_dir() && !p.join("index.html").is_file() && !md_files(&p).is_empty() {
        return Kind::Markdown;
    }
    Kind::Path
}

fn is_markdown(p: &Path) -> bool {
    let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let (_, suf) = store::split_suffix(&name);
    suf == ".md" || suf == ".markdown"
}

fn md_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".md")))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// Markdown piped on stdin, or None. Never blocks: only reads when data is actually waiting on a real pipe.
fn piped_stdin() -> Option<String> {
    if unsafe { libc::isatty(0) } == 1 {
        return None;
    }
    let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    if unsafe { libc::poll(&mut fds, 1, 0) } != 1 || fds.revents & (libc::POLLIN | libc::POLLHUP) == 0 {
        return None;
    }
    let mut body = String::new();
    io::stdin().read_to_string(&mut body).ok()?;
    (!body.trim().is_empty()).then_some(body)
}

fn hugo() -> Result<PathBuf, String> {
    store::which("hugo").ok_or_else(|| "Hugo is not installed (sudo pacman -S hugo).".into())
}

pub fn site_dir(root: &Path) -> PathBuf {
    root.join("view-src")
}

pub fn ensure_scaffold(site: &Path) -> io::Result<()> {
    fs::create_dir_all(site.join("content"))?;
    let d = site.join("layouts/_default");
    fs::create_dir_all(&d)?;
    fs::write(d.join("baseof.html"), BASEOF)?; // rewritten each time so template tweaks always take effect
    fs::write(d.join("single.html"), SINGLE)?;
    fs::write(site.join("layouts/index.html"), INDEX)
}

pub fn load(site: &Path) -> Vec<Page> {
    fs::read(site.join("pages.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
        .map(|v| v.into_iter().map(obj).collect())
        .unwrap_or_default()
}

fn save(site: &Path, pages: &[Page]) -> io::Result<()> {
    let v = Value::Array(pages.iter().cloned().map(Value::Object).collect());
    fs::write(site.join("pages.json"), store::pretty(&v))
}

fn settings(site: &Path) -> Map<String, Value> {
    fs::read(site.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(obj)
        .unwrap_or_default()
}

fn api_ports(site: &Path) -> Vec<i64> {
    settings(site).get("api").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default()
}

fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in title.to_lowercase().chars() {
        if c.is_alphanumeric() || c == '_' {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let s: String = out.trim_matches('-').chars().take(40).collect();
    if s.is_empty() { "page".into() } else { s }
}

fn title_of(body: &str, fallback: &str) -> String {
    for line in body.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix('#')
            && rest.starts_with(char::is_whitespace)
            && !rest.trim_start().is_empty()
        {
            return rest.trim().to_string();
        }
        if !l.is_empty() {
            break;
        }
    }
    fallback.to_string()
}

fn s<'a>(pg: &'a Page, k: &str) -> &'a str {
    pg.get(k).and_then(Value::as_str).unwrap_or("")
}

fn source(site: &Path, pg: &Page) -> PathBuf {
    if !s(pg, "src").is_empty() { PathBuf::from(s(pg, "src")) } else { site.join("content").join(s(pg, "name")).join("page.md") }
}

fn read(p: &Path) -> String {
    fs::read(p).ok().and_then(|b| String::from_utf8(b).ok()).unwrap_or_default()
}

fn page_title(site: &Path, pg: &Page) -> String {
    let t = s(pg, "title");
    if !t.is_empty() {
        return t.to_string();
    }
    let stem = if s(pg, "stem").is_empty() { "Page" } else { s(pg, "stem") };
    title_of(&read(&source(site, pg)), stem)
}

fn word(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_alphanumeric() || c == '_')
}

/// `!\[[^\]]*\]\((<[^>]+>|[^)\s]+)(?:\s+"[^"]*")?\)` at the start of t.
fn md_image(t: &str) -> Option<(usize, &str)> {
    let rest = t.strip_prefix("![")?;
    let close = rest.find(']')?;
    let after = rest[close + 1..].strip_prefix('(')?;
    let base = t.len() - after.len();
    let (cap, mut i) = if after.starts_with('<') {
        let end = after.find('>')?;
        if end < 2 {
            return None;
        }
        (&after[..=end], end + 1)
    } else {
        let end = after.find(|c: char| c == ')' || c.is_whitespace()).unwrap_or(after.len());
        if end == 0 {
            return None;
        }
        (&after[..end], end)
    };
    // optional title: whitespace, then "..."
    let ws = after[i..].len() - after[i..].trim_start().len();
    if ws > 0 && after[i + ws..].starts_with('"') {
        if let Some(q) = after[i + ws + 1..].find('"') {
            let j = i + ws + 1 + q + 1;
            if after[j..].starts_with(')') {
                return Some((base + j + 1, cap));
            }
        }
    }
    if after[i..].starts_with(')') {
        i += 1;
        return Some((base + i, cap));
    }
    None
}

/// `<tag\b[^>]*?\battr="([^"]+)"` (case-insensitive) at the start of t.
fn tag_attr<'a>(t: &'a str, tag: &str, attr: &str) -> Option<(usize, &'a str)> {
    let open = format!("<{tag}");
    if t.len() < open.len() || !t.is_char_boundary(open.len()) || !t[..open.len()].eq_ignore_ascii_case(&open) {
        return None;
    }
    if word(t[open.len()..].chars().next()) {
        return None;
    }
    let pat = format!("{attr}=\"");
    let mut j = open.len();
    loop {
        let rest = &t[j..];
        let c = rest.chars().next()?;
        if rest.len() >= pat.len()
            && rest.is_char_boundary(pat.len())
            && rest[..pat.len()].eq_ignore_ascii_case(&pat)
            && !word(t[..j].chars().next_back())
        {
            let val = &rest[pat.len()..];
            if let Some(q) = val.find('"')
                && q > 0
            {
                return Some((j + pat.len() + q + 1, &val[..q]));
            }
        }
        if c == '>' {
            return None;
        }
        j += c.len_utf8();
    }
}

/// Every match of one pattern, scanning left to right without overlaps (re.findall).
fn find_all<'a>(text: &'a str, m: impl Fn(&'a str) -> Option<(usize, &'a str)>) -> Vec<&'a str> {
    let mut out = vec![];
    let mut i = 0;
    while i < text.len() {
        if let Some((n, cap)) = m(&text[i..]) {
            out.push(cap);
            i += n.max(1);
        } else {
            i += text[i..].chars().next().map_or(1, char::len_utf8);
        }
        while !text.is_char_boundary(i) {
            i += 1;
        }
    }
    out
}

fn refs(text: &str) -> Vec<&str> {
    let mut v = find_all(text, md_image);
    v.extend(find_all(text, |t| tag_attr(t, "img", "src")));
    v.extend(find_all(text, |t| tag_attr(t, "script", "src")));
    v.extend(find_all(text, |t| tag_attr(t, "link", "href")));
    v
}

/// os.path.normpath for the paths here.
fn normpath(p: &Path) -> PathBuf {
    let mut out: Vec<Component> = vec![];
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.last() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {}
                _ => out.push(c),
            },
            _ => out.push(c),
        }
    }
    let p: PathBuf = out.iter().collect();
    if p.as_os_str().is_empty() { ".".into() } else { p }
}

fn has_scheme(raw: &str) -> bool {
    let mut it = raw.char_indices();
    match it.next() {
        Some((_, c)) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    for (_, c) in it {
        if c == ':' {
            return true;
        }
        if !(c.is_ascii_alphanumeric() || "+.-".contains(c)) {
            return false;
        }
    }
    false
}

/// (folder, where it goes under static/, file name) for each local image, script or stylesheet file the page refers to.
/// A page's address is its site root, so a file lands at the same relative path the page already uses. Web addresses,
/// data: images, absolute paths and anything that is not one of those file types are left out.
fn asset_mounts(pg: &Page, text: &str) -> Vec<(String, String, String)> {
    let base = if !s(pg, "src").is_empty() {
        Path::new(s(pg, "src")).parent().map(Path::to_path_buf).unwrap_or_default()
    } else if !s(pg, "cwd").is_empty() {
        PathBuf::from(s(pg, "cwd"))
    } else {
        PathBuf::from(".")
    };
    let mut out = vec![];
    for r in refs(text) {
        let stripped = r.trim_matches(|c| c == '<' || c == '>');
        let decoded = percent_decode_str(stripped).decode_utf8_lossy();
        let raw = decoded.split('#').next().unwrap_or("").split('?').next().unwrap_or("");
        let name = raw.rsplit('/').next().unwrap_or("").to_lowercase();
        let (_, suf) = store::split_suffix(&name);
        if raw.is_empty() || raw.starts_with('/') || has_scheme(raw) || !ASSET_EXT.contains(&suf) {
            continue;
        }
        let path = normpath(&base.join(raw));
        let Ok(real) = path.canonicalize() else { continue };
        if real.file_name() != path.file_name() || !real.is_file() {
            continue; // Hugo does not follow a link to a file
        }
        let dir = Path::new(raw).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let target = normpath(&Path::new("/").join(dir)).to_string_lossy().trim_start_matches('/').to_string();
        out.push((
            real.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            target,
            real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        ));
    }
    out
}

fn glob_escape(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if "*?[]{}\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn q(x: &str) -> String {
    serde_json::to_string(x).expect("strings serialize") // a JSON string is a valid TOML string
}

/// hugo.toml: each page's title, order and address, plus the mounts that let Hugo read the originals in place.
pub fn write_config(site: &Path, pages: &[Page]) -> io::Result<()> {
    let mut cascade = vec![];
    let mut mounts = vec![format!(
        "[[module.mounts]]\n  source = {}\n  target = \"content\"\n",
        q(&site.join("content").to_string_lossy())
    )];
    let mut seen: std::collections::HashMap<(String, String), String> = Default::default();
    for (i, pg) in pages.iter().enumerate() {
        let src = source(site, pg);
        if !src.is_file() {
            continue; // gone for the moment (an editor saving), or deleted: leave it out of this build
        }
        let name = s(pg, "name");
        cascade.push(format!(
            "[[cascade]]\n  title = {}\n  weight = {}\n  url = {}\n  [cascade.params]\n    src = {}\n  [cascade.target]\n    path = {}\n",
            q(&page_title(site, pg)),
            i + 1,
            q(&format!("/{name}.html")),
            q(s(pg, "src")),
            q(&format!("/{name}/**"))
        ));
        if !s(pg, "src").is_empty() {
            let real = src.canonicalize().unwrap_or(src.clone());
            mounts.push(format!(
                "[[module.mounts]]\n  source = {}\n  target = {}\n  files = [{}]\n",
                q(&real.parent().unwrap_or(Path::new("/")).to_string_lossy()),
                q(&format!("content/{name}")),
                q(&glob_escape(&real.file_name().unwrap_or_default().to_string_lossy()))
            ));
        }
        for (folder, target, file) in asset_mounts(pg, &read(&src)) {
            if *seen.entry((target.clone(), file.clone())).or_insert_with(|| folder.clone()) == folder {
                let t = format!("static/{target}");
                mounts.push(format!(
                    "[[module.mounts]]\n  source = {}\n  target = {}\n  files = [{}]\n",
                    q(&folder),
                    q(t.trim_end_matches('/')),
                    q(&glob_escape(&file))
                ));
            }
        }
    }
    let mut unique = vec![];
    for m in mounts {
        if !unique.contains(&m) {
            unique.push(m);
        }
    }
    fs::write(site.join("hugo.toml"), format!("{CONFIG}\n{}\n{}", cascade.join("\n"), unique.join("\n")))
}

/// Remove the earlier pages `avs view` built (only those it marked), so one set never piles up copies.
pub fn prune(root: &Path, keep: &str) {
    if let Ok(rd) = fs::read_dir(root.join("view")) {
        for d in rd.flatten() {
            let p = d.path();
            if d.file_name() != keep && p.is_dir() && p.join(MARKER).exists() {
                let _ = fs::remove_dir_all(&p);
            }
        }
    }
}

/// Note that a built page was just used (opened on the phone): its marker's modification time is the last use.
pub fn touch(root: &Path, slot: &str) {
    if slot.is_empty() || slot.contains('/') || slot == ".." {
        return;
    }
    if let Ok(f) = fs::File::options().write(true).open(root.join("view").join(slot).join(MARKER)) {
        let now = std::time::SystemTime::now();
        let _ = f.set_times(fs::FileTimes::new().set_modified(now).set_accessed(now));
    }
}

/// Remove the pages `avs view` built (only those it marked) that have not been used for `hours`, and return their names.
/// If the one on screen goes, the View tab is emptied. The Markdown sources are untouched; `avs show` builds them again.
pub fn scrap_idle(root: &Path, hours: f64) -> Vec<String> {
    let view = root.join("view");
    if hours <= 0. || !view.is_dir() {
        return vec![];
    }
    let cutoff = store::now() - hours * 3600.;
    let state = store::get_state(root);
    let showing = state.get("path").and_then(Value::as_str).unwrap_or("").split('/').next().unwrap_or("").to_string();
    let mut gone = vec![];
    if let Ok(rd) = fs::read_dir(&view) {
        for d in rd.flatten() {
            let p = d.path();
            let idle = p.is_dir() && fs::metadata(p.join(MARKER)).is_ok_and(|m| m.modified().map(store::secs).unwrap_or(0.) < cutoff);
            if idle {
                let _ = fs::remove_dir_all(&p);
                gone.push(d.file_name().to_string_lossy().into_owned());
            }
        }
    }
    if gone.contains(&showing) {
        let _ = store::clear(root);
    }
    gone
}

pub fn build(root: &Path, site: &Path, entry: &str, title: &str, live: bool) -> Result<Map<String, Value>, String> {
    let slot = store::slot_name();
    let dest = root.join("view").join(&slot);
    let out = std::process::Command::new(hugo()?)
        .args(["--quiet", "-s"])
        .arg(site)
        .arg("-d")
        .arg(&dest)
        .output()
        .map_err(|e| format!("Hugo could not build the page:\n{e}"))?;
    if !out.status.success() {
        let _ = fs::remove_dir_all(&dest);
        let err = if out.stderr.is_empty() { out.stdout } else { out.stderr };
        return Err(format!("Hugo could not build the page:\n{}", String::from_utf8_lossy(&err).trim()));
    }
    fs::write(dest.join(MARKER), "").map_err(|e| e.to_string())?;
    let entry = if dest.join(entry).is_file() { entry } else { "index.html" };
    let mut st = obj(json!({"kind": "file", "path": format!("{slot}/{entry}"), "title": title}));
    if live {
        st.insert("live".into(), json!(true));
    }
    let api = api_ports(site);
    if !api.is_empty() {
        st.insert("api".into(), json!(api));
    }
    let st = store::set_state(root, st).map_err(|e| e.to_string())?;
    prune(root, &slot);
    Ok(st)
}

/// Add the given Markdown (files, a folder of .md, or stdin) to the View set and show it. No input just rebuilds.
pub fn run(root: &Path, files: &[String], title: &str, reset: bool, watch: bool, api: &[i64]) -> Result<Map<String, Value>, String> {
    hugo()?;
    let site = site_dir(root);
    let e = |e: io::Error| e.to_string();
    if reset {
        let _ = fs::remove_dir_all(site.join("content"));
        let _ = fs::remove_file(site.join("pages.json"));
        let _ = fs::remove_file(site.join("settings.json"));
    }
    let _ = fs::remove_dir_all(site.join("static")); // an earlier version kept copies here; Hugo reads the originals now
    ensure_scaffold(&site).map_err(e)?;
    if !api.is_empty() {
        if !api.iter().all(|n| (1..=65535).contains(n)) {
            return Err("--api takes a port number (1-65535).".into());
        }
        let mut ports = api_ports(&site);
        ports.extend_from_slice(api);
        ports.sort();
        ports.dedup();
        fs::write(site.join("settings.json"), serde_json::to_vec(&json!({"api": ports})).unwrap_or_default()).map_err(e)?;
    }
    let mut pages = load(&site);
    let mut paths = vec![];
    for f in files {
        let p = store::expand(f);
        if p.is_dir() { paths.extend(md_files(&p)) } else { paths.push(p) }
    }
    let mut touched: Vec<usize> = vec![];
    for p in &paths {
        if !p.is_file() {
            return Err(format!("{} does not exist.", p.display()));
        }
        let real = store::absolute(p).to_string_lossy().into_owned();
        let idx = match pages.iter().position(|x| s(x, "src") == real) {
            Some(i) => i, // the same file again updates its page rather than adding another
            None => {
                let stem = p.file_name().map(|n| store::split_suffix(&n.to_string_lossy()).0.replace('_', " ")).unwrap_or_default();
                let name = format!("{:02}-{}", pages.len() + 1, slug(&title_of(&read(p), &stem)));
                pages.push(obj(json!({"src": real, "stem": stem, "name": name})));
                pages.len() - 1
            }
        };
        if !title.is_empty() && paths.len() == 1 {
            pages[idx].insert("title".into(), json!(title));
        }
        touched.push(idx);
    }
    if paths.is_empty()
        && let Some(body) = piped_stdin()
    {
        // read piped Markdown, but only if some is actually waiting (never block)
        let label = if title.is_empty() { title_of(&body, "Page") } else { title.to_string() };
        let name = format!("{:02}-{}", pages.len() + 1, slug(&label));
        let cwd = std::env::current_dir().unwrap_or_default().to_string_lossy().into_owned();
        let t = if title.is_empty() { Value::Null } else { json!(title) };
        let dir = site.join("content").join(&name);
        fs::create_dir_all(&dir).map_err(e)?;
        fs::write(dir.join("page.md"), format!("{}\n", body.trim())).map_err(e)?;
        pages.push(obj(json!({"stem": "Page", "cwd": cwd, "title": t, "name": name})));
        touched.push(pages.len() - 1);
    }
    save(&site, &pages).map_err(e)?;
    if pages.is_empty() {
        return store::clear(root).map_err(e); // nothing to show (e.g. --reset on its own)
    }
    write_config(&site, &pages).map_err(e)?;
    let st = match touched.first() {
        Some(&i) => build(root, &site, &format!("{}.html", s(&pages[i], "name")), &page_title(&site, &pages[i]), false)?,
        None => build(root, &site, "index.html", "AVS", false)?, // no new input: rebuild and reopen the home list
    };
    if watch {
        start_watcher(root);
    }
    Ok(st)
}

// ---- live updates ------------------------------------------------------------------------------------------------------

fn stat(p: &Path) -> Option<(i64, i64, u64)> {
    fs::metadata(p).ok().map(|m| (m.mtime(), m.mtime_nsec(), m.size()))
}

/// What the current page set depends on: each source file and each image it uses, by modification time and size.
pub fn signature(site: &Path, pages: &[Page]) -> Vec<Option<(i64, i64, u64)>> {
    let mut sig = vec![stat(&site.join("pages.json"))];
    for pg in pages {
        let src = source(site, pg);
        sig.push(stat(&src));
        for (folder, _, name) in asset_mounts(pg, &read(&src)) {
            sig.push(stat(&Path::new(&folder).join(name)));
        }
    }
    sig
}

/// Rebuild what is showing from the current sources, staying on the same page and marking it live so the phone keeps its place.
pub fn refresh(root: &Path) -> Result<Map<String, Value>, String> {
    let site = site_dir(root);
    let st = store::get_state(root);
    let path = st.get("path").and_then(Value::as_str).unwrap_or("");
    let entry = path.rsplit('/').next().filter(|e| !e.is_empty()).unwrap_or("index.html").to_string();
    ensure_scaffold(&site).map_err(|e| e.to_string())?; // a newer avs may have a newer page template
    write_config(&site, &load(&site)).map_err(|e| e.to_string())?;
    let title = st.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or("AVS");
    build(root, &site, &entry, title, true)
}

pub fn watch(root: &Path, poll: Duration, mut rebuild: bool) {
    use std::os::fd::AsRawFd;
    let site = site_dir(root);
    let Ok(lock) = fs::File::create(site.join("watch.lock")) else { return };
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return; // one watcher is enough
    }
    let exe = std::env::current_exe().ok();
    let loaded = exe.as_deref().and_then(stat);
    let mut last = None;
    loop {
        if let Some(exe) = &exe
            && stat(exe) != loaded
            && stat(exe).is_some()
        {
            // avs itself was changed: start again so the new code is what keeps the page fresh
            use std::os::unix::process::CommandExt;
            drop(lock);
            let _ = std::process::Command::new(exe).args(["__watch"]).arg(root).arg("rebuild").exec();
            return;
        }
        let st = store::get_state(root);
        let slot = st.get("path").and_then(Value::as_str).unwrap_or("").split('/').next().unwrap_or("").to_string();
        if st.get("kind").and_then(Value::as_str) != Some("file") || slot.is_empty() || !root.join("view").join(&slot).join(MARKER).exists() {
            return; // something else is on screen now: this page is no longer ours to keep fresh
        }
        let sig = signature(&site, &load(&site));
        if rebuild || last.as_ref().is_some_and(|l| *l != sig) {
            rebuild = false;
            let _ = refresh(root); // a half-saved file or a Hugo hiccup: keep the last good build, try again on the next change
        }
        last = Some(sig);
        std::thread::sleep(poll);
    }
}

pub fn start_watcher(root: &Path) {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let Ok(exe) = std::env::current_exe() else { return };
    let _ = std::process::Command::new(exe)
        .arg("__watch")
        .arg(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn titles_and_slugs() {
        assert_eq!(title_of("\n# Alpha beta\n", "x"), "Alpha beta");
        assert_eq!(title_of("text\n# Alpha", "x"), "x");
        assert_eq!(title_of("## Sub", "x"), "x");
        assert_eq!(slug("Hello, World! (2)"), "hello-world-2");
        assert_eq!(slug("!!!"), "page");
    }
    #[test]
    fn references() {
        let t = "![one](docs/a%20b.png) <img width=5 src=\"x.png\"> ![t](<y z.png> \"T\") <IMG SRC=\"u.gif\"> \
                 <script src=\"s.js\"></script><link rel=\"stylesheet\" href=\"l.css\"> <imgx src=\"no.png\"> ![bad]()";
        assert_eq!(refs(t), vec!["docs/a%20b.png", "<y z.png>", "x.png", "u.gif", "s.js", "l.css"]);
        assert!(has_scheme("data:x") && has_scheme("https://e") && !has_scheme("a/b:c") && !has_scheme("1x:"));
        assert_eq!(normpath(Path::new("/a/../../b/./c")), PathBuf::from("/b/c"));
        assert_eq!(glob_escape("a[1]*.png"), "a\\[1\\]\\*.png");
    }
}
