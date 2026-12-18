//! `avs`: what the agent runs. It works on the AVS folder directly, so it needs no network and no server round trip.
mod hooks;
mod mcp;
mod restart;
mod serve;

use avs_chat::store::{self, Comment, Config};
use avs_chat::view::{self, Kind};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const HELP: &str = "\
usage: avs COMMAND ...

`avs`: what the agent runs. It works on the AVS folder directly, so it needs no network and no server round trip.

  avs send FILE...          (notifies the phone) put files where the person can download them (--move to move instead of copy)
  avs outbox                list files in the outbox
  avs show TARGET...        show something in the View tab; it works out what it was given:
                              a web address, or a localhost one (passed through; use relative links)
                              Markdown files, or a folder of them: rendered with Hugo into an e-reader (Contents drawer); pages add up,
                                --reset starts over, --once stops it following edits live, --api PORT lets the page's own
                                <script src> call the live server on that PC port: AVS.get(PORT, \"path\"); no target reads Markdown from stdin
                              any other file (.html .png .pdf .txt ...) or a folder with index.html: shown as it is
                            (--title T names it; `avs view` is the same command)
  avs html [--title T]      show HTML read from standard input
  avs inbox [--new] [--take DIR]   list what the person sent (--new: only files not reported before); --take copies into DIR
  avs wait [--timeout S]    wait until the person sends a file or writes a comment, print it, exit (run it in the background to be told)
  avs comments [--new] [--page TEXT] [--json]   the comments the person wrote on pages (one box per Markdown page, one per checklist item); --new: only those not reported before
  avs clean [--days N] [--dry-run]   delete outbox files older than N days (default: outbox_keep_days from the config; nothing if 0)
  avs clear                 empty the View tab
  avs pair [NAME]           create a private device QR and link
  avs devices               list credentials without their secrets
  avs revoke NAME           disable a device and disconnect its sessions
  avs restart tunnel|network|codex|claude   restart only that component
  avs reload config         apply live settings and report pending changes
  avs restart [--check | --no-compact | --force]   guard other work and compact this Codex or Claude chat if needed
  avs tunnel-check          authenticate the latest published tunnel address
  avs mcp                   expose AVS tools over MCP stdio
  avs status | serve
";

/// Options of one subcommand: (name, takes a value).
struct Args {
    values: HashMap<&'static str, Vec<String>>,
    pos: Vec<String>,
}

impl Args {
    fn parse(argv: &[String], spec: &[(&'static str, bool)]) -> Result<Args, String> {
        let mut a = Args { values: HashMap::new(), pos: vec![] };
        let mut it = argv.iter();
        let mut rest = false;
        while let Some(arg) = it.next() {
            if rest || !arg.starts_with("--") || arg == "--" {
                if arg == "--" && !rest {
                    rest = true;
                } else {
                    a.pos.push(arg.clone());
                }
                continue;
            }
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (arg.as_str(), None),
            };
            let Some(&(key, takes)) = spec.iter().find(|(k, _)| *k == &name[2..]) else {
                return Err(format!("unrecognized arguments: {arg}"));
            };
            let v = if takes {
                match inline.or_else(|| it.next().cloned()) {
                    Some(v) => v,
                    None => return Err(format!("argument --{key}: expected one argument")),
                }
            } else if inline.is_some() {
                return Err(format!("argument --{key}: ignored explicit argument"));
            } else {
                String::new()
            };
            a.values.entry(key).or_default().push(v);
        }
        Ok(a)
    }
    fn has(&self, k: &str) -> bool {
        self.values.contains_key(k)
    }
    fn get(&self, k: &str) -> Option<&str> {
        self.values.get(k).and_then(|v| v.last()).map(String::as_str)
    }
    fn number(&self, k: &str) -> Result<Option<f64>, String> {
        self.get(k).map(|v| v.parse::<f64>().map_err(|_| format!("argument --{k}: invalid float value: '{v}'"))).transpose()
    }
}

fn usage_error(msg: &str) -> ExitCode {
    eprintln!("usage: avs COMMAND ...\navs: error: {msg}");
    ExitCode::from(2)
}

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("avs: {msg}");
    ExitCode::from(1)
}

/// One comment as the agent reads it: where it was written, what it is on, and the text.
fn fmt_comment(r: &Comment) -> String {
    let when = store::strftime("%Y-%m-%d %H:%M", r.time);
    let title = if r.title.is_empty() { &r.page } else { &r.title };
    let what = if r.item.is_empty() { " (the page)".to_string() } else { format!(", item \"{}\"", r.item) };
    let src = if r.src.is_empty() { &r.page } else { &r.src };
    format!("comment on {title}{what}  ({src}, {when})\n    {}", r.text.replace('\n', "\n    "))
}

fn row_line(root: &Path, boxname: &str, r: &store::Row) -> String {
    let t = store::strftime("%Y-%m-%d %H:%M", r.created);
    format!("{}  ({} bytes, {t})", root.join(boxname).join(&r.name).display(), r.size)
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let prog = argv.first().map(|a| Path::new(a).file_name().unwrap_or_default().to_string_lossy().into_owned()).unwrap_or_default();
    if prog == "avs-askpass" {
        return ExitCode::from(hooks::askpass(argv.get(1).cloned()) as u8);
    }
    let Some(cmd) = argv.get(1).cloned() else {
        return usage_error("the following arguments are required: cmd");
    };
    let rest = &argv[2..];
    if rest.iter().any(|a| a == "-h" || a == "--help") || cmd == "-h" || cmd == "--help" {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    // The internal entry points other programs run.
    match cmd.as_str() {
        "__watch" if !rest.is_empty() => {
            view::watch(Path::new(&rest[0]), std::time::Duration::from_secs(1), rest.get(1).is_some_and(|a| a == "rebuild"));
            return ExitCode::SUCCESS;
        }
        "__restart" if rest.len() == 3 => {
            return match avs_chat::net::block_on(restart::worker(&rest[0], &rest[1], &rest[2])) {
                Ok(()) => ExitCode::SUCCESS,
                Err(restart::Blocked(e)) => {
                    eprintln!("AVS restart failed: {e}");
                    ExitCode::from(1)
                }
            };
        }
        "mcp" => return avs_chat::net::block_on(mcp::run()),
        "tunnel-check" => {
            let cfg = store::load_config(false);
            return if avs_chat::net::block_on(serve::relay::probe(&cfg)) { ExitCode::SUCCESS } else { ExitCode::FAILURE };
        }
        "__health" => {
            return match avs_chat::net::block_on(restart::health(&store::load_config(false))) {
                Ok(()) => ExitCode::SUCCESS,
                Err(restart::Blocked(e)) => {
                    eprintln!("avs: not healthy: {e}");
                    ExitCode::from(1)
                }
            };
        }
        "hook" => {
            match rest.first().map(String::as_str) {
                Some("claude") => avs_chat::net::block_on(hooks::claude()),
                Some("term") => avs_chat::net::block_on(hooks::term()),
                _ => None,
            };
            return ExitCode::SUCCESS; // never fail the tool that ran the hook
        }
        "askpass" => return ExitCode::from(hooks::askpass(rest.first().cloned()) as u8),
        "__items" if rest.len() == 1 => {
            // every line's phone items, one JSON array per line (for comparing renderers)
            use std::io::{BufRead, Write};
            let Ok(f) = std::fs::File::open(&rest[0]) else { return ExitCode::from(1) };
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            for (n, line) in std::io::BufReader::new(f).split(b'\n').enumerate() {
                let Ok(line) = line else { break };
                let _ = writeln!(out, "{}", serde_json::Value::Array(avs_chat::transcript::items(&line, n as u64)));
            }
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let spec: &[(&str, bool)] = match cmd.as_str() {
        "send" => &[("move", false)],
        "show" | "view" => &[("title", true), ("reset", false), ("once", false), ("api", true)],
        "html" => &[("title", true)],
        "inbox" => &[("take", true), ("new", false)],
        "wait" => &[("timeout", true)],
        "comments" => &[("new", false), ("page", true), ("json", false)],
        "clean" => &[("days", true), ("dry-run", false)],
        "restart" => &[("check", false), ("no-compact", false), ("force", false)],
        "outbox" | "clear" | "pair" | "devices" | "reload" | "revoke" | "status" | "serve" => &[],
        _ => return usage_error(&format!("argument cmd: invalid choice: '{cmd}'")),
    };
    let a = match Args::parse(rest, spec) {
        Ok(a) => a,
        Err(e) => return usage_error(&e),
    };
    let takes_positionals = matches!(cmd.as_str(), "send" | "show" | "view" | "pair" | "revoke" | "reload" | "restart");
    if !takes_positionals && !a.pos.is_empty() {
        return usage_error(&format!("unrecognized arguments: {}", a.pos.join(" ")));
    }
    // A reload must never rewrite a malformed or partially edited config with defaults.
    let live = cmd == "reload" || (cmd == "restart" && !a.pos.is_empty());
    let cfg = store::load_config(!live);
    let root = if live { PathBuf::new() } else { store::root_of(&cfg) };
    match run(&cmd, &a, &cfg, &root) {
        Ok(code) => code,
        Err(e) => fail(e),
    }
}

fn run(cmd: &str, a: &Args, cfg: &Config, root: &Path) -> Result<ExitCode, String> {
    match cmd {
        "send" => {
            if a.pos.is_empty() {
                return Ok(usage_error("the following arguments are required: files"));
            }
            for f in &a.pos {
                let dest = store::send_file(root, Path::new(f), a.has("move"))?;
                let name = dest.file_name().unwrap_or_default().to_string_lossy().into_owned();
                println!("sent: {name}");
                store::notify_blocking(cfg, "File from your agent", &name);
            }
        }
        "show" | "view" => {
            let kinds: Vec<Kind> = a.pos.iter().map(|t| view::kind_of(t)).collect();
            let all_md = kinds.iter().all(|k| *k == Kind::Markdown);
            if a.pos.len() > 1 && !all_md {
                return Err("Give one thing to show (a web address, a file or a folder), or several Markdown files.".into());
            }
            let title = a.get("title").unwrap_or("");
            let st = if all_md {
                let mut api = vec![];
                for p in a.values.get("api").into_iter().flatten() {
                    api.push(p.parse::<i64>().map_err(|_| format!("argument --api: invalid int value: '{p}'"))?);
                }
                view::run(root, &a.pos, title, a.has("reset"), !a.has("once"), &api)?
            } else if a.has("reset") || a.has("api") || a.has("once") {
                return Err("--reset, --once and --api only apply to Markdown.".into());
            } else if kinds[0] == Kind::Url {
                store::show_url(root, &a.pos[0], title)?
            } else {
                store::show_path(root, &PathBuf::from(&a.pos[0]), title)?
            };
            if st.get("kind").and_then(|k| k.as_str()) == Some("none") {
                println!("cleared");
            } else {
                println!("shown");
                let t = st.get("title").and_then(|t| t.as_str()).filter(|t| !t.is_empty()).map(str::to_string);
                let t = t.unwrap_or_else(|| a.pos.first().cloned().unwrap_or_else(|| "Page from the agent".into()));
                store::notify_blocking(cfg, "New page to look at", &t);
            }
        }
        "html" => {
            let mut html = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut html).map_err(|e| e.to_string())?;
            let st = store::show_html(root, &html, a.get("title").unwrap_or("")).map_err(|e| e.to_string())?;
            println!("shown");
            let t = st.get("title").and_then(|t| t.as_str()).unwrap_or("Page from the agent").to_string();
            store::notify_blocking(cfg, "New page to look at", &t);
        }
        "outbox" => {
            let rows = store::listing(root, "outbox");
            for r in &rows {
                println!("{}", row_line(root, "outbox", r));
            }
            if rows.is_empty() {
                println!("(nothing in outbox)");
            }
        }
        "inbox" => {
            let rows = if a.has("new") { store::unseen(root) } else { store::listing(root, "inbox") };
            store::mark_seen(root, &rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>());
            let dest = a.get("take").map(store::expand);
            if let Some(d) = &dest {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            for r in &rows {
                if let Some(d) = &dest {
                    let to = store::unique(d, &r.name);
                    store::copy2(&root.join("inbox").join(&r.name), &to).map_err(|e| e.to_string())?;
                    println!("{}", to.display());
                } else {
                    println!("{}", row_line(root, "inbox", r));
                }
            }
            if rows.is_empty() {
                println!("(nothing from the phone)");
            }
        }
        "wait" => {
            let timeout = a.number("timeout")?.unwrap_or(0.);
            let (got, notes) = store::wait_for_event(root, timeout, 1.0);
            for r in &got {
                println!("{}  ({} bytes)", root.join("inbox").join(&r.name).display(), r.size);
            }
            for r in &notes {
                println!("{}", fmt_comment(r));
            }
            if got.is_empty() && notes.is_empty() {
                return Ok(ExitCode::from(1));
            }
        }
        "comments" => {
            let rows = if a.has("new") { store::comments_unseen(root) } else { store::comment_rows(root) };
            let page = a.get("page").unwrap_or("").to_lowercase();
            let rows: Vec<Comment> =
                rows.into_iter().filter(|r| format!("{} {} {}", r.title, r.src, r.page).to_lowercase().contains(&page)).collect();
            store::comments_mark_seen(root, &rows);
            if a.has("json") {
                let v = serde_json::Value::Array(rows.iter().map(Comment::json).collect());
                println!("{}", String::from_utf8_lossy(&store::pretty(&v)));
            } else {
                for r in &rows {
                    println!("{}", fmt_comment(r));
                }
                if rows.is_empty() {
                    println!("{}", if a.has("new") { "(no new comments)" } else { "(no comments)" });
                }
            }
        }
        "clean" => {
            let days = a.number("days")?.unwrap_or_else(|| cfg.f64("outbox_keep_days", 0.));
            if days <= 0. {
                return Err("give --days N, or set outbox_keep_days in the config (0 keeps everything).".into());
            }
            let dry = a.has("dry-run");
            let gone = store::clean_outbox(root, days, dry);
            for n in &gone {
                println!("{} {n}", if dry { "would remove:" } else { "removed:" });
            }
            println!("{} file(s) older than {} days{}", gone.len(), fmt_g(days), if dry { " (dry run, nothing deleted)" } else { "" });
        }
        "clear" => {
            store::clear(root).map_err(|e| e.to_string())?;
            println!("cleared");
        }
        "pair" => {
            if a.pos.len() > 1 { return Err("Usage: avs pair [NAME]".into()); }
            let name = a.pos.first().cloned().unwrap_or_else(|| format!("device-{}", store::token_urlsafe::<6>()));
            let link = serve::control::request(&format!("pair {name}"))?;
            println!("Device: {name}");
            if store::which("qrencode").is_some() {
                use std::io::Write;
                if let Ok(mut child) = std::process::Command::new("qrencode").args(["-t", "ansiutf8"]).stdin(std::process::Stdio::piped()).spawn() {
                    if let Some(mut input) = child.stdin.take() { let _ = input.write_all(link.as_bytes()); }
                    let _ = child.wait();
                }
            }
            println!("\nScan this in the AVS app. Link: {link} \nKeep it private: it is the key to your files.");
        }
        "status" => {
            let st = store::get_state(root);
            let showing = st.get("title").and_then(|t| t.as_str()).filter(|t| !t.is_empty()).unwrap_or("nothing");
            println!(
                "folder {}\nshowing {showing}\noutbox {} files, inbox {} files",
                root.display(),
                store::listing(root, "outbox").len(),
                store::listing(root, "inbox").len()
            );
            println!(
                "phone connects: {}",
                match (!cfg.flag("tunnel_only") && !cfg.flag("loopback_only") && cfg.flag("tls_port"), cfg.flag("relay")) {
                    (true, true) => "LAN TLS for AVS Code or the HTTPS tunnel (HTTP is local only)",
                    (true, false) => "LAN TLS for AVS Code only",
                    (false, true) => "through the HTTPS tunnel only",
                    (false, false) => "no remote listener",
                }
            );
            println!(
                "alerts: {}",
                if cfg.flag("push_endpoint") { "through UnifiedPush (the ntfy app on the phone)" } else { "through the ntfy topic (the app's own listener)" }
            );
        }
        "devices" => println!("{}", serve::control::request("devices")?),
        "revoke" if a.pos.len() == 1 => println!("{}", serve::control::request(&format!("revoke {}", a.pos[0]))?),
        "reload" if a.pos == ["config"] => println!("{}", serve::control::request("config")?),
        "revoke" | "reload" => return Err("Use avs revoke NAME or avs reload config".into()),
        "restart" if !a.pos.is_empty() => {
            if a.pos.len() != 1 || !a.values.is_empty() || !matches!(a.pos[0].as_str(), "network" | "tunnel" | "codex" | "claude") {
                return Err("Usage: avs restart network|tunnel|codex|claude".into())
            }
            println!("{}", serve::control::request(&a.pos[0])?);
        }
        "restart" => {
            let n = ["check", "no-compact", "force"].iter().filter(|k| a.has(k)).count();
            if n > 1 {
                return Ok(usage_error("argument --check/--no-compact/--force: not allowed with each other"));
            }
            avs_chat::net::block_on(restart::request(cfg, a.has("check"), a.has("no-compact"), a.has("force")))
                .map_err(|restart::Blocked(e)| e)?;
        }
        "serve" => {
            serve::main().map_err(|e| e.to_string())?;
        }
        _ => unreachable!(),
    }
    Ok(ExitCode::SUCCESS)
}

/// Python's {:g}.
fn fmt_g(x: f64) -> String {
    if x.fract() == 0. && x.abs() < 1e16 { format!("{}", x as i64) } else { format!("{x}") }
}
