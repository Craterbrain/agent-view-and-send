//! The `avs` command, run as the agent runs it, against a scratch AVS folder.
use avs_chat::store;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new(extra: Value) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = json!({"root": dir.path().join("AVS"), "relay": false, "tls_port": 0});
        cfg.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        std::fs::write(dir.path().join("config.json"), cfg.to_string()).unwrap();
        Env { dir }
    }
    fn root(&self) -> PathBuf {
        self.dir.path().join("AVS")
    }
    fn avs(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_avs"))
            .args(args)
            .env("AVS_CONFIG", self.dir.path().join("config.json"))
            .env_remove("AVS_CLAUDE_SESSION_ID")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let o = self.avs(args);
        assert!(o.status.success(), "avs {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
    fn state(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.root().join("state.json")).unwrap()).unwrap()
    }
    fn file(&self, name: &str, data: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        p.to_string_lossy().into_owned()
    }
}

fn hugo() -> bool {
    store::which("hugo").is_some()
}

#[test]
fn send_never_overwrites() {
    let e = Env::new(json!({}));
    let f = e.file("a.txt", "hi");
    assert_eq!(e.ok(&["send", &f]), "sent: a.txt\n");
    assert_eq!(e.ok(&["send", &f]), "sent: a (2).txt\n");
    let out = e.ok(&["outbox"]);
    assert!(out.contains("a (2).txt  (2 bytes,") && out.contains("a.txt  (2 bytes,"), "{out}");
    assert_eq!(std::fs::read_to_string(e.root().join("outbox/a.txt")).unwrap(), "hi");
}

#[test]
fn show_works_out_what_it_was_given() {
    let e = Env::new(json!({}));
    let png = e.file("x.png", "png");
    let md = e.file("n.md", "# Note\n\nhi");
    e.file("site/index.html", "ok");
    e.file("site/readme.md", "# not rendered");
    e.file("docs/a.md", "# A");
    e.file("docs/b.md", "# B");
    let site = e.dir.path().join("site").to_string_lossy().into_owned();
    let docs = e.dir.path().join("docs").to_string_lossy().into_owned();
    e.ok(&["show", "http://localhost:7860/x?y=1"]);
    assert_eq!((e.state()["kind"].as_str(), e.state()["port"].as_u64(), e.state()["rest"].as_str()), (Some("proxy"), Some(7860), Some("x?y=1")));
    e.ok(&["show", "https://example.com", "--title", "E"]);
    assert_eq!((e.state()["kind"].as_str(), e.state()["title"].as_str()), (Some("url"), Some("E")));
    e.ok(&["show", &png]);
    assert!(e.state()["path"].as_str().unwrap().ends_with("x.png"));
    e.ok(&["show", &site]);
    assert!(e.state()["path"].as_str().unwrap().ends_with("/index.html"));
    assert_eq!(e.avs(&["show", &md, &png]).status.code(), Some(1)); // two kinds in one call is a mistake, not a guess
    assert_eq!(e.avs(&["show", &png, "--api", "8123"]).status.code(), Some(1)); // flags that only mean something for Markdown
    assert_eq!(e.avs(&["show", "javascript:alert(1)"]).status.code(), Some(1));
    assert_eq!(e.avs(&["bogus"]).status.code(), Some(2));
    if !hugo() {
        return;
    }
    e.ok(&["show", &md, "--once"]);
    let st = e.state();
    let path = st["path"].as_str().unwrap();
    assert!(path.ends_with("01-note.html"));
    assert!(e.root().join("view").join(path.split('/').next().unwrap()).join(".avs-view").exists());
    e.ok(&["view", &docs, "--once", "--title", "Docs"]); // a folder of .md adds its pages
    let pages: Vec<Value> = serde_json::from_slice(&std::fs::read(e.root().join("view-src/pages.json")).unwrap()).unwrap();
    assert_eq!(pages.len(), 3);
    assert_eq!(e.ok(&["show", "--reset", "--once"]), "cleared\n");
    assert_eq!(e.state()["kind"], "none");
}

#[test]
fn markdown_pages_add_up_and_carry_comment_boxes() {
    if !hugo() {
        return;
    }
    let e = Env::new(json!({}));
    let a = e.file("a.md", "# Alpha\n\nbody **a**\n\n- [ ] **Do the thing.** Detail.\n");
    let b = e.file("b.md", "# Beta\n\n| x | y |\n|---|---|\n| 1 | 2 |");
    e.ok(&["show", &a, &b, "--once"]);
    let st = e.state();
    let built = e.root().join("view").join(st["path"].as_str().unwrap());
    let page = std::fs::read_to_string(&built).unwrap();
    assert!(st["path"].as_str().unwrap().ends_with("01-alpha.html"));
    assert!(page.contains("class=\"drawer\"") && page.contains("class=\"bar-pos\">1 / 2"));
    assert!(page.contains("class=\"next\" href=\"./02-beta.html\""));
    assert!(page.contains(&format!("data-page=\"{a}\"")) && page.contains("avs:'comments?'"));
    assert!(std::fs::read_to_string(built.parent().unwrap().join("02-beta.html")).unwrap().contains("<table>"));
    let api = e.ok(&["show", &a, "--once", "--api", "8123"]);
    assert_eq!(api, "shown\n");
    assert_eq!(e.state()["api"], json!([8123]));
}

#[test]
fn markdown_reads_originals_in_place() {
    if !hugo() {
        return;
    }
    let e = Env::new(json!({}));
    let png = "\u{89}PNG fake";
    e.file("docs/shots/a b.png", png);
    e.file("docs/shots/other.png", "not referenced");
    e.file("secret.txt", "nope");
    let text = "# Pics\n\n![one](docs/shots/a%20b.png)\n\n<img src=\"docs/shots/a b.png\" width=50>\n\n![web](https://example.com/x.png)\n\n![txt](secret.txt)\n";
    let real = e.file("README.md", text);
    let link = e.dir.path().join("link.md");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    e.ok(&["show", link.to_str().unwrap(), "--once"]);
    let st = e.state();
    let out = e.root().join("view").join(st["path"].as_str().unwrap()).parent().unwrap().to_path_buf();
    assert_eq!(std::fs::read_to_string(out.join("docs/shots/a b.png")).unwrap(), png);
    assert!(!out.join("docs/shots/other.png").exists() && !out.join("secret.txt").exists());
    assert_eq!(std::fs::read_to_string(&real).unwrap(), text);
}

#[test]
fn wait_and_comments() {
    let e = Env::new(json!({}));
    assert_eq!(e.avs(&["wait", "--timeout", "0.2"]).status.code(), Some(1)); // nothing yet
    let root = e.root();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        store::comment_set(&root, "/p/a.md", "Step.", "please fix", "Plan", "/p/a.md").unwrap();
    });
    let out = e.ok(&["wait", "--timeout", "5"]);
    writer.join().unwrap();
    assert!(out.contains("comment on Plan, item \"Step.\"") && out.contains("please fix") && out.contains("/p/a.md"), "{out}");
    assert_eq!(e.ok(&["comments", "--new"]), "(no new comments)\n"); // wait already reported it
    assert!(e.ok(&["comments"]).contains("please fix"));
    assert_eq!(e.ok(&["comments", "--page", "elsewhere"]), "(no comments)\n");
    let rows: Vec<Value> = serde_json::from_str(&e.ok(&["comments", "--json"])).unwrap();
    assert_eq!(rows[0]["item"], "Step.");
    store::comment_set(&e.root(), "/p/a.md", "Step.", "  ", "", "").unwrap(); // empty removes it
    assert_eq!(e.ok(&["comments"]), "(no comments)\n");
}

#[test]
fn inbox_reports_each_file_once_and_takes_copies() {
    let e = Env::new(json!({}));
    std::fs::create_dir_all(e.root().join("inbox")).unwrap();
    std::fs::write(e.root().join("inbox/new.txt"), "x").unwrap();
    assert!(e.ok(&["inbox", "--new"]).contains("new.txt  (1 bytes,"));
    assert_eq!(e.ok(&["inbox", "--new"]), "(nothing from the phone)\n");
    let dest = e.dir.path().join("took");
    let out = e.ok(&["inbox", "--take", dest.to_str().unwrap()]);
    assert_eq!(out.trim(), dest.join("new.txt").to_str().unwrap());
}

#[test]
fn clean_only_removes_old_outbox_files_and_is_off_by_default() {
    let e = Env::new(json!({}));
    assert_eq!(e.avs(&["clean"]).status.code(), Some(1)); // off means off
    let old = e.file("old.apk", "o");
    let new = e.file("new.apk", "n");
    e.ok(&["send", &old]);
    e.ok(&["send", &new]);
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 86400);
    let f = std::fs::File::options().write(true).open(e.root().join("outbox/old.apk")).unwrap();
    f.set_modified(past).unwrap();
    assert!(e.ok(&["clean", "--days", "7", "--dry-run"]).contains("would remove: old.apk"));
    assert!(e.root().join("outbox/old.apk").exists());
    assert!(e.ok(&["clean", "--days", "7"]).contains("removed: old.apk"));
    assert!(!e.root().join("outbox/old.apk").exists() && e.root().join("outbox/new.apk").exists());
}

#[test]
fn pairing_link_and_tunnel_only() {
    let e = Env::new(json!({"relay": true, "tls_port": 8788, "token": "tok", "topic": "avs-t"}));
    let out = e.ok(&["pair"]);
    let link = out.lines().find(|l| l.contains("avs://pair?")).unwrap();
    assert!(link.contains("seed=") && !link.contains("token=") && !link.contains("lan=http") && link.contains("lans=https") && link.contains("fp=") && link.contains("topic=avs-t"));
    let closed = Env::new(json!({"relay": true, "tunnel_only": true, "token": "tok", "topic": "avs-t"}));
    let out = closed.ok(&["pair"]);
    assert!(!out.contains("lan=") && out.contains("topic=avs-t"));
    let nowhere = Env::new(json!({"relay": false, "tunnel_only": true}));
    assert_eq!(nowhere.avs(&["pair"]).status.code(), Some(1)); // no tunnel and no home network: nothing to pair with
    assert!(e.ok(&["status"]).contains("LAN TLS"));
    assert!(closed.ok(&["status"]).contains("through the HTTPS tunnel only"));
}

#[test]
fn creates_a_private_config_with_a_token() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("sub/config.json");
    let o = Command::new(env!("CARGO_BIN_EXE_avs"))
        .args(["clear"])
        .env("AVS_CONFIG", &cfg)
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&std::fs::read(&cfg).unwrap()).unwrap();
    assert_eq!(v["token"].as_str().unwrap().len(), 32);
    assert!(v["topic"].as_str().unwrap().starts_with("avs-"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(Path::new(&dir.path().join("AVS/state.json")).exists());
}

#[test]
fn mcp_stdio_serves_tools_and_rejects_unlisted_commands() {
    use std::io::Write;
    use std::process::Stdio;
    let e = Env::new(json!({}));
    let mut child = Command::new(env!("CARGO_BIN_EXE_avs"))
        .arg("mcp").env("AVS_CONFIG", e.dir.path().join("config.json"))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    for request in [
        json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
        json!({"method":"notifications/initialized"}),
        json!({"id":2,"method":"tools/list"}),
        json!({"id":3,"method":"tools/call","params":{"name":"html","arguments":{"source":"<p>example</p>","title":"Sample"}}}),
        json!({"id":4,"method":"tools/call","params":{"name":"serve"}}),
    ] {
        let mut r = request;
        r["jsonrpc"] = json!("2.0");
        writeln!(input, "{r}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let mut replies: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|s|serde_json::from_str(s).unwrap()).collect();
    replies.sort_by_key(|r|r["id"].as_u64());
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 8);
    assert_eq!(replies[2]["result"]["isError"], false);
    assert_eq!(replies[3]["result"]["isError"], true);
    assert!(e.state().to_string().contains("Sample"));
}
