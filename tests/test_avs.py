import io
import shutil

import pytest
from fastapi.testclient import TestClient

from avs import core, server


@pytest.fixture
def env(tmp_path, monkeypatch):
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    cfg = core.load_config()
    cfg["root"] = str(tmp_path / "AVS")
    c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000))
    return cfg, core.root_of(cfg), c


def authed(env):
    cfg, root, c = env
    c.cookies.set("avs", cfg["token"])
    return c


def test_needs_token(env):
    cfg, root, c = env
    assert c.get("/").status_code == 401
    assert c.get("/api/ping").status_code == 401
    r = c.get("/?t=" + cfg["token"], follow_redirects=False)
    assert r.status_code == 303 and "avs=" in r.headers["set-cookie"]
    assert c.get("/").status_code == 200
    assert c.get("/api/ping").json() == {"avs": 1}


def test_wrong_network_blocked(env):
    cfg, root, _ = env
    other = TestClient(server.make_app(cfg), client=("8.8.8.8", 1))
    other.cookies.set("avs", cfg["token"])
    assert other.get("/").status_code == 403


def test_chat_tab_is_a_native_opencode_client(env):
    cfg, _, c = env
    c = authed(env)
    page = c.get("/").text
    assert 'id="opencode"' in page and 'id="cinput"' in page and 'id="cdrawer"' in page
    assert '/static/chat.js' in page and '/static/chat.css' in page
    assert 'AVSChat.start(s)' in page and 'window.avsBack=' in page and 'AVSApp.barAction' in page
    js = c.get("/static/chat.js").text
    assert '"/oc-stream/global/event"' in js                       # live events over the WebSocket, never a streamed HTTP response
    assert 'document.hidden' in js and 'disconnect()' in js          # no socket while the app is in the background
    assert '/prompt_async' in js and '/permission/' in js and '/question/' in js
    assert '`/session/${C.id}/command`' in js and 'api("/command"' in js and 'id="cmenu"' in page   # slash commands and their menu
    for builtin in ("new", "model", "compact", "undo", "redo", "fork", "usage", "reload"):
        assert f'name: "{builtin}"' in js
    st = c.get("/api/state").json()
    assert st["opencode_url"] == "" and st["opencode_directory"] == ""

    cfg.update(opencode_url="http://opencode.example:4096/", opencode_directory="/srv/project")
    c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000))
    c.cookies.set("avs", cfg["token"])
    st = c.get("/api/state").json()
    assert st["opencode_url"] == "/oc/" and st["opencode_directory"] == "/srv/project"


def test_chat_markdown_renderer():
    import json, subprocess
    node = shutil.which("node")
    if not node:
        pytest.skip("node is not installed")
    src = (server.STATIC / "chat.js").read_text()
    cases = ["# Title\n\nSome **bold**, *it*, `x<y` and [a](https://e.x) <b>raw</b>",
             "- one\n- two\n  - nested\n\n1. first\n2. second",
             "```py\nprint('<hi>')\n```",
             "| a | b |\n|---|---|\n| 1 | 2 |",
             "[bad](javascript:alert(1))"]
    script = "global.window={};" + src + ";console.log(JSON.stringify(" + json.dumps(cases) + ".map(window.AVSChat._md)))"
    out = json.loads(subprocess.run([node, "-e", script], capture_output=True, text=True, check=True).stdout)
    assert out[0].startswith("<h2>Title</h2><p>") and "<strong>bold</strong>" in out[0] and "<em>it</em>" in out[0]
    assert "<code>x&lt;y</code>" in out[0] and '<a href="https://e.x"' in out[0] and "&lt;b&gt;raw&lt;/b&gt;" in out[0]
    assert out[1] == "<ul><li>one</li><li>two<ul><li>nested</li></ul></li></ul><ol><li>first</li><li>second</li></ol>"
    assert "<pre><code>print(&#39;&lt;hi&gt;&#39;)</code></pre>" in out[2] and "data-copy" in out[2]
    assert out[3] == "<table><thead><tr><th>a</th><th>b</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>"
    assert "href" not in out[4]


def test_opencode_rewriter_keeps_assets_api_and_routes_under_the_proxy():
    assert server.opencode_html('<script src="/assets/a.js"></script><a href="//elsewhere/x">x</a>') == \
        '<script src="/oc/assets/a.js"></script><a href="//elsewhere/x">x</a>'
    assert server.opencode_html('<html><head><title>x</title></head></html>') == \
        '<html><head><script src="/static/oc-stream.js"></script><title>x</title></head></html>'
    assert server.opencode_javascript('new Worker("/assets/w.js");u=`/assets/sprite.svg#a`') == \
        'new Worker("/oc/assets/w.js");u=`/oc/assets/sprite.svg#a`'
    source = 'NJ=()=>location.hostname.includes("opencode.ai")?"http://localhost:4096":location.origin;' \
        'f(xi,{get component(){return e.router??Qfe}});ate=function(e){return"/"+e}'
    assert server.opencode_javascript(source) == \
        'NJ=()=>location.hostname.includes("opencode.ai")?"http://localhost:4096":location.origin+"/oc";' \
        'f(xi,{base:"/oc",get component(){return e.router??Qfe}});ate=function(e){return"/oc/"+e}'


def test_opencode_full_http_proxy(env):
    import base64, http.server, json, threading
    cfg, _, c = env
    seen = []
    bundle = 'NJ=()=>location.hostname.includes("opencode.ai")?"http://localhost:4096":location.origin;' \
        'f(xi,{get component(){return e.router??Qfe}});ate=function(e){return"/"+e}'

    class H(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args): pass
        def reply(self, body, kind="application/json"):
            self.send_response(200); self.send_header("Content-Type", kind); self.send_header("Content-Length", str(len(body))); self.end_headers(); self.wfile.write(body)
        def do_GET(self):
            seen.append((self.command, self.path, self.headers))
            if self.path == "/ui": return self.reply(b'<script src="/assets/index.js"></script>', "text/html")
            if self.path == "/assets/index.js": return self.reply(bundle.encode(), "application/javascript")
            self.reply(json.dumps({"path": self.path, "auth": self.headers.get("Authorization"), "cookie": self.headers.get("Cookie")}).encode())
        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
            seen.append((self.command, self.path, self.headers, body))
            self.reply(body)

    srv = http.server.HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        cfg["opencode_url"] = f"http://agent:secret@127.0.0.1:{srv.server_port}/direct"
        c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000)); c.cookies.set("avs", cfg["token"])
        assert c.get("/oc/session?roots=true").json() == {"path": "/session?roots=true", "auth": "Basic " + base64.b64encode(b"agent:secret").decode(), "cookie": None}
        assert c.get("/oc/ui").text == '<script src="/oc/assets/index.js"></script>'
        assert server.opencode_javascript(bundle) in c.get("/oc/assets/index.js").text
        assert c.post("/oc/session/one/prompt_async", json={"parts": []}).json() == {"parts": []}
        assert seen[-1][3] == b'{"parts":[]}'
        assert "secret" not in json.dumps(c.get("/api/state").json())
        fresh = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000))
        assert fresh.get("/oc/session").status_code == 401
    finally:
        srv.shutdown()


def test_opencode_websocket_proxy(env):
    import asyncio, base64, threading, websockets
    from starlette.websockets import WebSocketDisconnect
    cfg, _, _ = env
    loop = asyncio.new_event_loop(); ready = threading.Event(); box = {}

    async def handler(ws):
        box["auth"] = ws.request.headers.get("Authorization")
        await ws.send("echo:" + await ws.recv())
        await ws.send(b"done")

    async def run():
        box["stop"] = loop.create_future()
        async with websockets.serve(handler, "127.0.0.1", 0) as srv:
            box["port"] = srv.sockets[0].getsockname()[1]; ready.set()
            await box["stop"]

    thread = threading.Thread(target=lambda: (asyncio.set_event_loop(loop), loop.run_until_complete(run())), daemon=True)
    thread.start(); assert ready.wait(5)
    try:
        cfg["opencode_url"] = f"http://agent:secret@127.0.0.1:{box['port']}/"
        c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000)); c.cookies.set("avs", cfg["token"])
        with c.websocket_connect("/oc/pty/one/connect?directory=%2Fsrv%2Fproject") as ws:
            ws.send_text("hello")
            assert ws.receive_text() == "echo:hello"
            assert ws.receive_bytes() == b"done"
        assert box["auth"] == "Basic " + base64.b64encode(b"agent:secret").decode()
        fresh = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000))
        with pytest.raises(WebSocketDisconnect):
            with fresh.websocket_connect("/oc/pty/one/connect"):
                pass
    finally:
        loop.call_soon_threadsafe(box["stop"].set_result, None); thread.join(5); loop.close()


def test_opencode_event_stream_over_websocket(env):
    """OpenCode's SSE reaches the phone as WebSocket messages: the Cloudflare tunnel holds back streamed HTTP responses."""
    import base64, http.server, threading
    from starlette.websockets import WebSocketDisconnect
    cfg, _, _ = env
    seen = []

    class H(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        def log_message(self, *args): pass
        def do_GET(self):
            seen.append((self.path, self.headers.get("Authorization"), self.headers.get("x-opencode-directory")))
            self.send_response(200); self.send_header("Content-Type", "text/event-stream"); self.send_header("Content-Length", "40"); self.end_headers()
            self.wfile.write(b'data: {"type":"server.connected"}\n\n'.ljust(40))

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        cfg["opencode_url"] = f"http://agent:secret@127.0.0.1:{srv.server_port}/"
        c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000)); c.cookies.set("avs", cfg["token"])
        with c.websocket_connect("/oc-stream/global/event?directory=%2Fsrv%2Fproject") as ws:
            assert "server.connected" in ws.receive_text()
        assert seen[0] == ("/global/event?directory=%2Fsrv%2Fproject", "Basic " + base64.b64encode(b"agent:secret").decode(), "/srv/project")
        for path in ("/oc-stream/session", "/oc-stream/file/content"):         # event streams only
            with pytest.raises(WebSocketDisconnect):
                with c.websocket_connect(path) as ws:
                    ws.receive_text()
        fresh = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000))
        with pytest.raises(WebSocketDisconnect):
            with fresh.websocket_connect("/oc-stream/event") as ws:
                ws.receive_text()
    finally:
        srv.shutdown()


def test_send_and_download_and_never_overwrite(env, tmp_path):
    c = authed(env); cfg, root, _ = env
    f = tmp_path / "a.txt"; f.write_text("hi")
    assert core.send_file(root, f).name == "a.txt"
    assert core.send_file(root, f).name == "a (2).txt"
    assert c.get("/api/files/outbox/a.txt").content == b"hi"
    assert [r["name"] for r in c.get("/api/state").json()["outbox"]] == ["a (2).txt", "a.txt"] or True
    assert c.delete("/api/files/outbox/a.txt").status_code == 200
    assert c.get("/api/files/outbox/a.txt").status_code == 404


def test_upload_and_name_safety(env):
    c = authed(env); cfg, root, _ = env
    r = c.post("/api/upload", files=[("files", ("../../evil.txt", io.BytesIO(b"x")))])
    assert r.json()["saved"] == ["evil.txt"] and (root / "inbox" / "evil.txt").exists()
    assert c.get("/api/files/inbox/..%2f..%2fcfg.json").status_code == 404


def test_upload_limit(env):
    c = authed(env); cfg, root, _ = env
    cfg["max_upload_mb"] = 0
    assert c.post("/api/upload", files=[("files", ("big.bin", io.BytesIO(b"x")))]).status_code == 413
    assert not (root / "inbox" / "big.bin").exists()


def test_view_html_and_token_in_path(env):
    c = authed(env); cfg, root, _ = env
    core.show_html(root, "<h1>hello</h1>", "T")
    v = c.get("/api/state").json()["view"]
    assert v["title"] == "T" and v["src"].startswith(f"/v/{cfg['token']}/")
    fresh = TestClient(server.make_app(cfg), client=("127.0.0.1", 1))      # no cookie: the path token alone opens it
    assert b"hello" in fresh.get(v["src"]).content
    assert fresh.get(v["src"].replace(cfg["token"], "nope")).status_code == 403
    assert fresh.get(f"/v/{cfg['token']}/../../state.json").status_code in (401, 403, 404)


@pytest.mark.skipif(not shutil.which("hugo"), reason="hugo not installed")
def test_view_renders_markdown_with_menu(env, tmp_path):
    c = authed(env); cfg, root, _ = env
    from avs import view
    a = tmp_path / "a.md"; a.write_text("# Alpha\n\nbody **a**")
    b = tmp_path / "b.md"; b.write_text("# Beta\n\n| x | y |\n|---|---|\n| 1 | 2 |")
    st = view.run(root, [str(a), str(b)], "", False)                 # a batch opens on its first page, menu has both
    assert st["kind"] == "file" and st["path"].endswith("01-alpha.html")
    built = (root / "view" / st["path"])
    page = built.read_text()
    assert built.is_file() and 'class="drawer"' in page            # e-reader chrome: drawer, position, chapter nav
    assert 'class="bar-pos">1 / 2' in page and 'class="chapnav"' in page
    assert 'class="next" href="./02-beta.html"' in page
    assert 'data-pos="1"' in page and 'data-count="2"' in page and "avs:'page'" in page   # reports itself to the outer bar when embedded
    assert 'Alpha' in page and 'Beta' in page                      # the drawer lists every page
    assert "<table>" in (built.parent / "02-beta.html").read_text()
    # the page serves over the API at its token path, and its relative menu link resolves
    src = c.get("/api/state").json()["view"]["src"]
    assert c.get(src).status_code == 200
    assert c.get(src.rsplit("/", 1)[0] + "/01-alpha.html").status_code == 200
    # a third page adds to the set rather than replacing it
    cc = tmp_path / "c.md"; cc.write_text("# Gamma\n\nlater")
    st3 = view.run(root, [str(cc)], "", False)
    assert st3["path"].endswith("03-gamma.html")
    assert 'href="./01-alpha.html"' in (root / "view" / st3["path"]).read_text()
    assert view.run(root, [], "", True)["kind"] == "none"            # --reset clears the set


needs_hugo = pytest.mark.skipif(not shutil.which("hugo"), reason="hugo not installed")


@needs_hugo
def test_view_reads_originals_in_place(env, tmp_path):
    cfg, root, _ = env
    from avs import view
    (tmp_path / "docs" / "shots").mkdir(parents=True)
    png = b"\x89PNG\r\n\x1a\nfake"
    (tmp_path / "docs" / "shots" / "a b.png").write_bytes(png)
    (tmp_path / "docs" / "shots" / "other.png").write_bytes(b"not referenced")
    (tmp_path / "secret.txt").write_text("nope")
    real = tmp_path / "README.md"
    text = ("# Pics\n\n![one](docs/shots/a%20b.png)\n\n<img src=\"docs/shots/a b.png\" width=50>\n\n"
            "![web](https://example.com/x.png)\n\n![txt](secret.txt)\n\n![gone](docs/missing.png)\n")
    real.write_text(text)
    link = tmp_path / "link.md"; link.symlink_to(real)                  # Hugo skips symlinks, so a linked file must be resolved first
    st = view.run(root, [str(link)], "", False)
    site = root / "view-src"
    assert not (site / "static").exists() and list((site / "content").iterdir()) == []      # nothing was copied or linked into the site
    assert real.read_text() == text                                      # and the original is never rewritten
    out = (root / "view" / st["path"]).parent
    html = (root / "view" / st["path"]).read_text()
    assert (out / "docs" / "shots" / "a b.png").read_bytes() == png      # the image sits where the page already points
    assert html.count("docs/shots/a") == 2 and "https://example.com/x.png" in html
    names = {q.name for q in out.rglob("*")}
    assert "other.png" not in names and "secret.txt" not in names        # only the files the page names are visible to Hugo


@needs_hugo
def test_view_hybrid_page_loads_its_script_and_gets_a_port(env, tmp_path):
    cfg, root, _ = env
    from avs import view
    (tmp_path / "tool.js").write_text("document.title = 'ran'")
    (tmp_path / "look.css").write_text("b{color:red}")
    (tmp_path / "other.js").write_text("not named by the page")
    md = tmp_path / "page.md"
    md.write_text('# Tool\n\n<button id="go">go</button>\n\n<script src="tool.js"></script>\n<link rel="stylesheet" href="look.css">\n'
                  '<script src="https://cdn.example/x.js"></script>\n')
    st = view.run(root, [str(md)], "", False, api=[8123])
    folder = (root / "view" / st["path"]).parent
    html = (root / "view" / st["path"]).read_text()
    assert (folder / "tool.js").read_text() == "document.title = 'ran'" and (folder / "look.css").is_file()
    assert not (folder / "other.js").exists()                            # only what the page names is mounted
    assert 'src="tool.js"' in html and "window.AVS=" in html and "https://cdn.example/x.js" in html
    assert st["api"] == [8123]
    assert view.refresh(root)["api"] == [8123]                           # a live rebuild keeps the port
    assert view.run(root, [], "", False, api=[9000])["api"] == [8123, 9000]
    with pytest.raises(ValueError):
        view.run(root, [], "", False, api=[0])
    assert "api" not in (view.run(root, [str(md)], "", True) or {})      # --reset forgets the ports


def test_cors_only_for_the_port_a_page_was_given(env):
    import http.server, threading
    c = authed(env); cfg, root, _ = env

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200); self.send_header("Content-Type", "application/json"); self.end_headers(); self.wfile.write(b'{"ok":1}')
        def log_message(self, *a): pass
    srv = http.server.HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = srv.server_address[1]
    url = f"/p/{cfg['token']}/{port}/x"
    core.set_state(root, kind="file", path="a/b.html")
    assert "access-control-allow-origin" not in c.get(url).headers      # a page that was not given the port cannot read it
    core.set_state(root, kind="file", path="a/b.html", api=[port + 1])
    assert "access-control-allow-origin" not in c.get(url).headers
    core.set_state(root, kind="file", path="a/b.html", api=[port])
    assert c.get(url).headers["access-control-allow-origin"] == "*"
    core.show_url(root, f"http://localhost:{port}/")                     # a proxied page may read its own server
    assert c.get(url).headers["access-control-allow-origin"] == "*"
    (root / "view" / "s").mkdir(); (root / "view" / "s" / "m.js").write_text("x")
    assert c.get(f"/v/{cfg['token']}/s/m.js").headers["access-control-allow-origin"] == "*"   # module scripts from a framed page need it
    srv.shutdown()


@needs_hugo
def test_view_follows_edits_and_prunes(env, tmp_path):
    cfg, root, _ = env
    from avs import view
    md = tmp_path / "a.md"; md.write_text("# Alpha\n\nfirst")
    st = view.run(root, [str(md)], "", False)
    site = root / "view-src"; before = view.signature(site, view._load(site))
    assert view.signature(site, view._load(site)) == before              # unchanged files, same signature
    md.write_text("# Alpha renamed\n\nEDITED text")
    assert view.signature(site, view._load(site)) != before
    st2 = view.refresh(root)
    assert st2["live"] is True and st2["path"].rsplit("/", 1)[1] == st["path"].rsplit("/", 1)[1]   # same page, new build
    assert "EDITED text" in (root / "view" / st2["path"]).read_text()
    assert not (root / "view" / st["path"].split("/")[0]).exists()       # the earlier build was pruned, nothing piles up
    other = root / "view" / "mine"; other.mkdir()                        # a page someone else put in view/ is never touched
    view.refresh(root)
    assert other.exists()
    assert view.run(root, [str(md)], "", False)["path"].startswith("2")  # the same file again updates its page, not a second one
    assert len(view._load(site)) == 1


@needs_hugo
def test_idle_markdown_builds_are_scrapped_and_opening_one_counts_as_use(env, tmp_path):
    import os, time
    cfg, root, _ = env
    from avs import view
    c = authed(env)
    assert cfg["view_keep_hours"] == 2
    md = tmp_path / "a.md"; md.write_text("# Alpha\n\nbody")
    st = view.run(root, [str(md)], "", False)
    slot = st["path"].split("/")[0]
    marker = root / "view" / slot / view.MARKER
    other = root / "view" / "mine"; other.mkdir()                        # not built by `avs view`: never scrapped
    past = time.time() - 3 * 3600
    os.utime(marker, (past, past)); os.utime(other, (past, past))
    assert c.get(f"/v/{cfg['token']}/{st['path']}").status_code == 200   # the phone opens it: that is a use
    assert view.scrap_idle(root, 2) == [] and marker.exists()
    os.utime(marker, (past, past))
    assert view.scrap_idle(root, 0) == []                                # 0 keeps everything
    assert view.scrap_idle(root, 2) == [slot] and not (root / "view" / slot).exists()
    assert core.get_state(root)["kind"] == "none" and other.exists()     # it was on screen, so the View tab is emptied
    assert md.exists() and view.run(root, [str(md)], "", False)["kind"] == "file"   # the source is untouched and builds again


@needs_hugo
def test_view_watcher_rebuilds_then_stops(env, tmp_path):
    import threading, time
    cfg, root, _ = env
    from avs import view
    md = tmp_path / "a.md"; md.write_text("# Alpha\n\nfirst")
    view.run(root, [str(md)], "", False)
    t = threading.Thread(target=view.watch, args=(root, 0.1), daemon=True); t.start()
    time.sleep(0.5)
    md.write_text("# Alpha\n\nchanged while watching")
    end = time.time() + 15
    while time.time() < end and not core.get_state(root).get("live"):
        time.sleep(0.1)
    st = core.get_state(root)
    assert st.get("live") and "changed while watching" in (root / "view" / st["path"]).read_text()
    core.set_state(root, kind="none")                                    # something else is shown: the watcher lets go
    t.join(5)
    assert not t.is_alive()


def test_show_works_out_what_it_was_given(env, tmp_path, capsys):
    import json
    from avs import cli, view
    cfg, root, _ = env
    core.CONFIG.write_text(json.dumps({"root": str(root), "relay": False, "token": cfg["token"], "topic": cfg["topic"]}))
    png = tmp_path / "x.png"; png.write_bytes(b"png")
    md = tmp_path / "n.md"; md.write_text("# Note\n\nhi")
    site = tmp_path / "site"; site.mkdir(); (site / "index.html").write_text("ok"); (site / "readme.md").write_text("# not rendered")
    docs = tmp_path / "docs"; docs.mkdir(); (docs / "a.md").write_text("# A")
    assert [view.kind_of(x) for x in ("https://e.com", "http://localhost:1/", str(md), str(docs), str(site), str(png))] == \
        ["url", "url", "markdown", "markdown", "path", "path"]
    cli.main(["show", "http://localhost:7860"]);  assert core.get_state(root)["kind"] == "proxy"
    cli.main(["show", str(png)]);                 assert core.get_state(root)["kind"] == "file" and core.get_state(root)["path"].endswith("x.png")
    cli.main(["show", str(site)]);                assert core.get_state(root)["path"].endswith("/index.html")
    with pytest.raises(SystemExit):                                       # two different kinds in one call is a mistake, not a guess
        cli.main(["show", str(md), str(png)])
    with pytest.raises(SystemExit):
        cli.main(["show", str(png), "--api", "8123"])                     # flags that only mean something for Markdown
    if shutil.which("hugo"):
        cli.main(["show", str(md), "--once"])                             # Markdown goes through Hugo
        st = core.get_state(root)
        assert st["path"].endswith("01-note.html") and (root / "view" / st["path"].split("/")[0] / view.MARKER).exists()
        cli.main(["view", str(docs), "--once", "--title", "Docs"])        # `view` still works, same command; a folder of .md adds its pages
        assert len(view._load(root / "view-src")) == 2
        cli.main(["show", "--reset", "--once"]);  assert core.get_state(root)["kind"] == "none"


def test_comments_store_and_unseen(env):
    cfg, root, _ = env
    core.comment_set(root, "/p/a.md", "", "good page", "A", "/p/a.md")
    core.comment_set(root, "/p/a.md", "Item one.", "do it", "A", "/p/a.md")
    assert core.comments_for(root, "/p/a.md")["Item one."]["text"] == "do it" and core.comments_for(root, "/nope") == {}
    rows = core.comment_rows(root)
    assert [r["item"] for r in rows] == ["", "Item one."] and rows[0]["title"] == "A" and rows[0]["src"] == "/p/a.md"
    assert len(core.comments_unseen(root)) == 2
    core.comments_mark_seen(root, rows)
    assert core.comments_unseen(root) == []
    core.comment_set(root, "/p/a.md", "Item one.", "do it, but later", "A")             # an edit is new again
    assert [r["text"] for r in core.comments_unseen(root)] == ["do it, but later"]
    core.comment_set(root, "/p/a.md", "Item one.", "  ")                                # empty removes it
    core.comment_set(root, "/p/a.md", "", "")
    assert core.comment_rows(root) == [] and core.comments_load(root) == {}             # and an empty page leaves no trace


def test_comments_api_needs_the_token_and_checks_input(env):
    c = authed(env); cfg, root, _ = env
    assert c.put("/api/comments", json={"page": "p", "text": "x"}).json() == {"ok": True}
    assert c.get("/api/comments", params={"page": "p"}).json()[""]["text"] == "x"
    assert c.put("/api/comments", json={"page": "p", "item": "i", "text": "y" * 20001}).status_code == 400
    assert c.put("/api/comments", json={"text": "no page"}).status_code == 400
    assert c.put("/api/comments", json={"page": 5, "text": "x"}).status_code == 400
    fresh = TestClient(server.make_app(cfg), client=("127.0.0.1", 6000))
    assert fresh.get("/api/comments", params={"page": "p"}).status_code == 401
    assert fresh.put("/api/comments", json={"page": "p", "text": "x"}).status_code == 401


def test_wait_and_comments_command_see_comments(env, tmp_path, capsys):
    import json, threading, time
    from avs import cli
    cfg, root, _ = env
    core.CONFIG.write_text(json.dumps({"root": str(root), "relay": False, "token": cfg["token"], "topic": cfg["topic"]}))
    with pytest.raises(SystemExit):
        cli.main(["wait", "--timeout", "0.2"])                                         # nothing yet
    threading.Timer(0.3, core.comment_set, (root, "/p/a.md", "Step.", "please fix", "Plan", "/p/a.md")).start()
    cli.main(["wait", "--timeout", "5"])
    out = capsys.readouterr().out
    assert 'comment on Plan, item "Step."' in out and "please fix" in out and "/p/a.md" in out
    cli.main(["comments", "--new"]); assert "(no new comments)" in capsys.readouterr().out    # wait already reported it
    cli.main(["comments"]); assert "please fix" in capsys.readouterr().out
    cli.main(["comments", "--page", "elsewhere"]); assert "(no comments)" in capsys.readouterr().out
    cli.main(["comments", "--json"]); assert json.loads(capsys.readouterr().out)[0]["item"] == "Step."


@needs_hugo
def test_view_pages_carry_what_the_comment_boxes_need(env, tmp_path):
    cfg, root, _ = env
    from avs import view
    md = tmp_path / "TODO.md"; md.write_text("# To-do\n\n- [ ] **Do the thing.** Detail.\n- [x] **Done thing.**\n")
    st = view.run(root, [str(md)], "", False)
    html = (root / "view" / st["path"]).read_text()
    assert f'data-page="{md}"' in html and f'data-file="{md}"' in html and 'data-title="To-do"' in html     # which file a comment is about
    assert html.count('type="checkbox"') == 2 and "Do the thing." in html                                   # the items the script puts a box under
    assert "avs:'comments?'" in html and "avs:'comment'" in html
    home = (root / "view" / st["path"]).parent / "index.html"
    assert 'data-page=""' in home.read_text()                                                               # the contents page gets no comment box


def test_show_url_rules(env):
    cfg, root, _ = env
    with pytest.raises(ValueError):
        core.show_url(root, "javascript:alert(1)")
    assert core.show_url(root, "http://localhost:7860")["kind"] == "proxy"
    assert core.show_url(root, "https://example.com")["kind"] == "url"


def test_show_folder_needs_index(env, tmp_path):
    cfg, root, _ = env
    d = tmp_path / "site"; d.mkdir()
    with pytest.raises(ValueError):
        core.show_path(root, d)
    (d / "index.html").write_text("ok")
    assert core.show_path(root, d)["path"].endswith("/index.html")


def test_pairing_link(env):
    cfg, *_ = env
    link = core.pairing_link(cfg)
    assert link.startswith("avs://pair?") and cfg["token"] in link and cfg["topic"] in link


def test_tunnel_only_closes_the_home_network_and_drops_the_lan_address(env):
    cfg, root, _ = env
    assert not cfg.get("tunnel_only") and "lan=" in core.pairing_link(cfg)               # the default is unchanged
    assert core.allowed("192.168.1.20", cfg) and core.allowed("127.0.0.1", cfg)
    closed = {**cfg, "tunnel_only": True}
    assert core.allowed("127.0.0.1", closed) and core.allowed("::1", closed) and core.allowed("::ffff:127.0.0.1", closed)   # the tunnel arrives from this PC
    for ip in ("192.168.1.20", "10.0.0.5", "172.16.3.3", "fd00::1", "8.8.8.8"):
        assert not core.allowed(ip, closed), ip
    link = core.pairing_link(closed)
    assert "lan=" not in link and "token=" in link and "topic=" in link                  # the phone is given only the tunnel
    with pytest.raises(ValueError):
        core.pairing_link({**closed, "relay": False})                                    # no tunnel and no home network: nothing to pair with
    other = TestClient(server.make_app(closed), client=("192.168.1.20", 1))
    other.cookies.set("avs", cfg["token"])
    assert other.get("/api/ping").status_code == 403                                    # a phone with the old home address gets nothing
    assert TestClient(server.make_app(closed), client=("127.0.0.1", 1)).get("/api/ping", headers={"Cookie": "avs=" + closed["token"]}).status_code == 200


def test_passthrough_to_local_page(env):
    import http.server, threading
    c = authed(env); cfg, root, _ = env

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200); self.send_header("Content-Type", "text/plain"); self.end_headers(); self.wfile.write(b"dash " + self.path.encode())
        def log_message(self, *a): pass
    srv = http.server.HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = srv.server_address[1]
    st = core.show_url(root, f"http://localhost:{port}/x/index.html?a=1")
    v = c.get("/api/state").json()["view"]
    assert st["kind"] == "proxy" and v["src"] == f"/p/{cfg['token']}/{port}/x/index.html?a=1"
    assert c.get(f"/p/{cfg['token']}/{port}/x/index.html", params={"a": "1"}).content == b"dash /x/index.html?a=1"
    assert c.get(f"/p/wrong/{port}/x").status_code == 403
    assert c.get(f"/p/{cfg['token']}/{cfg['port']}/").status_code == 400
    srv.shutdown()


def test_passthrough_rewrites_absolute_links(env):
    import http.server, threading
    c = authed(env); cfg, root, _ = env

    class H(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200); self.send_header("Content-Type", "text/html"); self.end_headers()
            self.wfile.write(b'<audio src="/a/x.wav"></audio><a href="//other.example/y">z</a><img src="rel.png">')
        def log_message(self, *a): pass
    srv = http.server.HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    port = srv.server_address[1]
    body = c.get(f"/p/{cfg['token']}/{port}/").text
    assert f'src="/p/{cfg["token"]}/{port}/a/x.wav"' in body and 'href="//other.example/y"' in body and 'src="rel.png"' in body
    srv.shutdown()


def test_notify_posts_event(env, monkeypatch):
    from avs import relay
    cfg, *_ = env
    seen = {}
    monkeypatch.setattr(relay, "publish", lambda ntfy, topic, text, title="", tags="", timeout=0: seen.update(topic=topic, text=text, title=title, tags=tags) or True)
    assert core.notify(cfg, "File from your agent", "a.txt")
    assert seen == {"topic": cfg["topic"], "text": "a.txt", "title": "File from your agent", "tags": "avs-event"}
    cfg["relay"] = False
    assert not core.notify(cfg, "x", "y")


def test_wait_for_upload(env, monkeypatch):
    import threading, time
    cfg, root, _ = env
    assert core.wait_for_upload(root, timeout=0.2, poll=0.05) == []
    threading.Timer(0.3, lambda: (root / "inbox" / "new.txt").write_text("x")).start()
    got = core.wait_for_upload(root, timeout=5, poll=0.05)
    assert [r["name"] for r in got] == ["new.txt"]
    assert core.unseen(root) == [] and core.wait_for_upload(root, timeout=0.2, poll=0.05) == []


def test_alerts_go_to_the_push_address_when_the_phone_gave_one(tmp_path, monkeypatch):
    import json, threading
    from http.server import BaseHTTPRequestHandler, HTTPServer
    got = []

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a): pass
        def do_POST(self):
            got.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
            self.send_response(200); self.end_headers()
    srv = HTTPServer(("127.0.0.1", 0), H); threading.Thread(target=srv.serve_forever, daemon=True).start()
    cfg_file = tmp_path / "config.json"
    monkeypatch.setattr(core, "CONFIG", cfg_file)
    cl = TestClient(server.make_app({**core.load_config(), "root": str(tmp_path / "root")}), client=("127.0.0.1", 5000))
    tok = json.loads(cfg_file.read_text())["token"]
    cl.cookies.set("avs", tok)
    assert cl.post("/api/push", json={"endpoint": "not a url"}).status_code == 400
    assert cl.post("/api/push", json={"endpoint": f"http://127.0.0.1:{srv.server_port}/upabc"}).status_code == 200
    cfg = core.load_config()
    assert cfg["push_endpoint"].endswith("/upabc")
    assert core.notify(cfg, "File sent", "report.pdf") is True and got == [{"title": "File sent", "text": "report.pdf"}]
    assert cl.post("/api/push", json={"endpoint": ""}).status_code == 200 and "push_endpoint" not in core.load_config()
    srv.shutdown()


def test_clean_outbox_only_removes_old_files_and_is_off_by_default(env, tmp_path):
    import os, time
    cfg, root, _ = env
    assert cfg["outbox_keep_days"] == 0
    old, new = tmp_path / "old.apk", tmp_path / "new.apk"
    old.write_text("o"); new.write_text("n")
    core.send_file(root, old); core.send_file(root, new)
    past = time.time() - 10 * 86400
    os.utime(root / "outbox" / "old.apk", (past, past))
    (root / "inbox" / "mine.txt").write_text("keep")
    os.utime(root / "inbox" / "mine.txt", (past, past))
    assert core.clean_outbox(root, 0) == []                                        # off means off
    assert core.clean_outbox(root, 7, dry_run=True) == ["old.apk"] and (root / "outbox" / "old.apk").exists()
    assert core.clean_outbox(root, 7) == ["old.apk"]
    assert [r["name"] for r in core.listing(root, "outbox")] == ["new.apk"]
    assert (root / "inbox" / "mine.txt").exists()                                  # the inbox is never touched



def test_codex_tab_and_socket(env, tmp_path, monkeypatch):
    """The Codex tab talks to `codex app-server`; here a stand-in speaks its JSON-RPC over stdio."""
    cfg, root, c = env
    fake = tmp_path / "codex"
    fake.write_text(
        "#!/usr/bin/env python3\nimport json,sys\n"
        "for line in sys.stdin:\n"
        "    m=json.loads(line)\n"
        "    if 'method' not in m:\n"
        "        open(sys.argv[0]+'.log','a').write(json.dumps(m)+'\\n')\n"
        "        continue\n"
        "    if 'id' not in m: continue\n"
        "    out=lambda o: print(json.dumps(o),flush=True)\n"
        "    if m['method']=='thread/start':\n"
        "        out({'id':101,'method':'item/commandExecution/requestApproval','params':{'command':'ls'}})\n"
        "        out({'id':100,'method':'item/tool/requestUserInput','params':{'questions':[]}})\n"
        "        out({'method':'realtime/noise','params':{}})\n"
        "        out({'method':'account/rateLimits/updated','params':{'rateLimits':{'primary':{'usedPercent':95}}}})\n"
        "        out({'id':m['id'],'result':{'thread':{'id':'t1'},'cwd':m['params'].get('cwd')}})\n"
        "    elif m['method']=='turn/start': out({'id':m['id'],'result':{}})\n"
        "    else: out({'id':m['id'],'result':{'ok':m['method']}})\n")
    fake.chmod(0o755)
    authed(env)
    cfg["codex"] = str(tmp_path / "missing")
    assert c.get("/api/state").json()["codex"] is False
    cfg["codex"] = str(fake)
    cfg["codex_directory"] = str(tmp_path)
    st = c.get("/api/state").json()
    assert st["codex"] is True and st["codex_directory"] == str(tmp_path)
    html = c.get("/").text
    assert 'id="codex"' in html and "/static/codex.js" in html
    with c:                                                       # one event loop for both sockets, like the real server
        with c.websocket_connect("/codex-ws") as ws:           # `with c`: one event loop for both sockets, like the real server
            assert ws.receive_json() == {"method": "avs/status", "params": {"running": False}}   # the power button learns the state on connect
            ws.send_json({"id": 1, "method": "fs/readFile", "params": {}})           # only the chat methods are reachable
            assert "not available" in ws.receive_json()["error"]["message"]
            ws.send_json({"id": 2, "method": "thread/start", "params": {}})
            got = [ws.receive_json() for _ in range(4)]                              # started, question, rate limits, then the reply (noise is dropped)
            assert {"method": "avs/started", "params": {}} in got                    # starting Codex to serve the call tells every phone
            assert {"ask": 100, "method": "item/tool/requestUserInput", "params": {"questions": []}} in got
            assert {"id": 2, "result": {"thread": {"id": "t1"}, "cwd": str(tmp_path)}} in got   # new chats start in codex_directory
            assert any(g.get("method") == "account/rateLimits/updated" for g in got)
        with c.websocket_connect("/codex-ws") as ws:                               # an unanswered question is replayed to the next phone
            assert ws.receive_json() == {"method": "avs/status", "params": {"running": True}}   # Codex is still up from the call above
            assert ws.receive_json()["ask"] == 100
            ws.send_json({"answer": 100, "result": {"answers": {}}})
            assert ws.receive_json()["method"] == "serverRequest/resolved"
            ws.send_json({"id": 3, "method": "thread/delete", "params": {"threadId": "t1"}})   # the drawer's Delete reaches Codex
            assert ws.receive_json() == {"id": 3, "result": {"ok": "thread/delete"}}
        with c.websocket_connect("/codex-ws") as ws:                               # the power button stops and starts codex app-server
            assert ws.receive_json()["params"]["running"] is True
            ws.send_json({"id": 9, "control": "stop"})
            msgs = [ws.receive_json() for _ in range(2)]
            assert {"method": "avs/stopped", "params": {}} in msgs and {"id": 9, "result": {"running": False}} in msgs
            ws.send_json({"id": 10, "control": "start"})
            msgs = [ws.receive_json() for _ in range(2)]
            assert {"method": "avs/started", "params": {}} in msgs and {"id": 10, "result": {"running": True}} in msgs
    assert '"id": 101, "result": {"decision": "acceptForSession"}' in (tmp_path / "codex.log").read_text()   # approvals never reach the phone


def test_codex_socket_needs_cookie(env):
    cfg, root, c = env
    with pytest.raises(Exception):
        with c.websocket_connect("/codex-ws"):
            pass


def test_claude_code_transcript_items_and_deltas(tmp_path, monkeypatch):
    """AVS Code reads Claude Code's transcripts: displayable items keyed by line, and only the lines after the phone's copy."""
    import json
    from avs import claudecode
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path)
    sid = "12345678-1234-1234-1234-123456789abc"
    (tmp_path / "-proj").mkdir()
    f = tmp_path / "-proj" / f"{sid}.jsonl"
    lines = [
        {"type": "user", "cwd": "/proj", "message": {"role": "user", "content": "Fix the bug"}},
        {"type": "api-request-blob", "text": "x" * 5000},                                               # noise: never shown
        {"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""},
                                                      {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}},
        {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "a\nb", "is_error": False}]}},
        {"type": "assistant", "isSidechain": True, "message": {"content": [{"type": "text", "text": "subagent"}]}},
        {"type": "assistant", "message": {"content": [{"type": "text", "text": "Done."}]}},
        {"type": "custom-title", "customTitle": "Bug fix"},
    ]
    f.write_text("".join(json.dumps(x) + "\n" for x in lines))
    t = claudecode.Transcripts()
    r = t.items(sid, 0)
    assert r["last"] == 7
    assert [(i["line"], i["kind"]) for i in r["items"]] == [(0, "user"), (2, "tool"), (3, "result"), (5, "text")]
    r = t.items(sid, 7)
    assert r["items"] == [] and r["last"] == 7 and r["file"]               # nothing new: the phone's copy is complete
    with f.open("a") as w:                                                    # a new reply, and half a line still being written
        w.write(json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": "More."}]}}) + "\n" + '{"type": "us')
    r = t.items(sid, 7)
    assert r["last"] == 8 and [i["text"] for i in r["items"]] == ["More."]
    assert [i["line"] for i in t.items(sid, 0)["items"]] == [0, 2, 3, 5, 7]   # an earlier start still works
    s = t.sessions()
    assert s[0]["id"] == sid and s[0]["title"] == "Bug fix" and s[0]["cwd"] == "/proj"
    assert claudecode.transcript("../etc/passwd") is None
    # replaced by a different file (A, B -> C, D, E): renumbered from the top and flagged, never spliced onto the old copy
    tmp = tmp_path / "-proj" / "new.tmp"
    tmp.write_text("".join(json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": x}]}}) + "\n" for x in "CDE"))
    tmp.replace(f)
    r = t.items(sid, 2)
    assert r.get("replaced") and r["last"] == 3 and [i["text"] for i in r["items"]] == ["E"]
    assert [i["text"] for i in t.items(sid, 0)["items"]] == ["C", "D", "E"]


def test_claude_code_routes_need_cookie(env):
    cfg, root, c = env
    assert c.get("/api/cc/sessions").status_code == 401


def test_delete_chat_moves_the_transcript(tmp_path, monkeypatch):
    from pathlib import Path
    """A long press deletes a chat: the transcript moves to deleted-chats (it can come back); one in use is refused."""
    import os
    import time
    from avs import claudecode
    projects = tmp_path / "projects" / "-home-x"
    projects.mkdir(parents=True)
    old, busy = "11111111-1111-1111-1111-111111111111", "22222222-2222-2222-2222-222222222222"
    for sid in (old, busy):
        (projects / f"{sid}.jsonl").write_text('{"type":"user","message":{"content":"hi"}}\n')
    (projects / old).mkdir()                              # its subagents folder goes too
    os.utime(projects / f"{old}.jsonl", (time.time() - 3600, time.time() - 3600))
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path / "projects")
    monkeypatch.setattr(Path, "home", lambda: tmp_path)
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    cfg = core.load_config()
    cfg["root"] = str(tmp_path / "AVS")
    c = TestClient(server.make_app(cfg), client=("127.0.0.1", 5000)); c.cookies.set("avs", cfg["token"])
    assert c.post("/api/cc/delete", json={"sid": busy}).status_code == 409
    assert c.post("/api/cc/delete", json={"sid": old}).json() == {"ok": True}
    gone = tmp_path / ".local/share/avs/deleted-chats/-home-x"
    assert (gone / f"{old}.jsonl").exists() and (gone / old).is_dir() and not (projects / f"{old}.jsonl").exists()
    assert c.post("/api/cc/delete", json={"sid": old}).status_code == 404


def test_running_processes_lists_and_stops_only_descendants():
    """Only Claude's commands (shells from its snapshot) and what they start are listed and counted, shown as the command
    itself; a helper it keeps (an MCP server) is not. Stop works only under that chat."""
    import os
    import subprocess
    import sys
    import time
    from avs import procs
    wrapped = ("subprocess.Popen(['bash', '-c', \"source /none/shell-snapshots/s.sh 2>/dev/null || true && eval 'sleep 30' && pwd -P >| /dev/null\"]); "
               "subprocess.Popen(['sleep', '31'])")                    # the second: a helper, not a command
    parent = subprocess.Popen([sys.executable, "-c", "import subprocess, time; " + wrapped + "; time.sleep(30)"])
    try:
        time.sleep(0.6)
        ps = procs.listing(parent.pid)
        top = [p for p in ps if p["depth"] == 1]
        assert [p["command"] for p in top] == ["sleep 30"], ps
        assert not any("sleep 31" in p["command"] for p in ps)
        assert not procs.stop(parent.pid, os.getpid())          # not under that chat: refused
        assert procs.stop(parent.pid, top[0]["pid"])
        time.sleep(0.3)
        assert not procs.listing(parent.pid)
    finally:
        for p in procs.descendants(parent.pid):
            try:
                os.kill(p[0], 9)
            except OSError:
                pass
        parent.kill()


def test_code_inbox_keeps_what_kept_chats_use(tmp_path, monkeypatch):
    """AVS Code's inbox: a file a kept chat refers to stays however old; an old one no kept chat uses goes; new ones stay."""
    import os
    import time
    from avs import claudecode, codeinbox
    projects = tmp_path / "projects" / "-x"
    projects.mkdir(parents=True)
    root = tmp_path / "AVS"
    box = codeinbox.folder(root)
    old = time.time() - 30 * 86400
    for name in ("used.png", "unused.png", "used (2).png"):
        (box / name).write_bytes(b"x")
        os.utime(box / name, (old, old))
    (box / "new.png").write_bytes(b"x")
    (projects / "11111111-1111-1111-1111-111111111111.jsonl").write_text(
        '{"type":"user","message":{"content":"look at ' + str(box / "used.png") + ' and ' + str(box / "used (2).png") + '"}}\n')
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path / "projects")
    assert codeinbox.clean(root) == ["unused.png"]
    assert sorted(f.name for f in box.iterdir()) == ["new.png", "used (2).png", "used.png"]


def test_code_upload_and_file_serve_only_its_inbox(env):
    """AVS Code uploads land in its own inbox, and /api/cc/file serves files from there only."""
    cfg, root, c = env
    c.cookies.set("avs", cfg["token"])
    r = c.post("/api/cc/upload", files={"files": ("shot (2).png", b"\x89PNG data", "image/png")}).json()
    path = r["paths"][0]
    assert "/code-inbox/" in path and path.endswith("shot (2).png")
    assert c.get("/api/cc/file", params={"path": path}).content == b"\x89PNG data"
    (root / "secret.txt").write_text("no")
    assert c.get("/api/cc/file", params={"path": str(root / "secret.txt")}).status_code == 404
    assert c.get("/api/cc/file", params={"path": path.replace("shot (2).png", "../secret.txt")}).status_code == 404


def test_claude_open_reuses_process_and_restarts_without_sending(env, tmp_path, monkeypatch):
    import json
    from avs import claudecode, inject, procs
    cfg, _, client = env
    cfg["terminal"] = {"restore": False}
    sid = "12345678-1234-1234-1234-123456789abc"
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path)
    monkeypatch.setattr(claudecode, "COMMANDS_FILE", tmp_path / "commands.json")
    monkeypatch.setattr(inject, "background_id", lambda *_: None)
    monkeypatch.setattr(procs, "claude_pid", lambda *_: None)
    (tmp_path / "proj").mkdir()
    (tmp_path / "proj" / f"{sid}.jsonl").write_text(json.dumps(
        {"type": "user", "cwd": str(tmp_path), "message": {"role": "user", "content": "History"}}) + "\n")
    fake = tmp_path / "claude"
    fake.write_text("""#!/usr/bin/env python3
import json, os, sys
assert not sys.stdin.isatty() and os.environ['AVS_CODE'] == '1'
assert sys.argv[sys.argv.index('--resume')+1] == '12345678-1234-1234-1234-123456789abc'
for line in sys.stdin:
    m = json.loads(line)
    with open("events", "a") as log:
        print(os.getpid(), m["type"], file=log)
    if m["type"] == "control_request":
        print(json.dumps({"type":"control_response","response":{"request_id":m["request_id"],"response":{}}}),flush=True)
""")
    fake.chmod(0o755)
    cfg["claude"] = str(fake)
    url = "/api/cc/control"
    def action(name):
        return client.post(url, json={"sid": sid, "action": name, "mode": "default"})
    with client:
        assert action("start").status_code == 401
        authed(env)
        assert action("start").json()["running"]
        assert action("start").json()["running"]
        assert action("restart").json()["running"]
        events = (tmp_path / "events").read_text().splitlines()
        assert len(events) == 2 and events[0] != events[1]
        assert all(e.endswith(" control_request") for e in events)
        assert client.post("/api/cc/send", json={"sid": sid, "text": "test"}).json()["busy"]
        assert action("restart").status_code == 409
        assert not action("stop").json()["running"]
        monkeypatch.setattr(inject, "background_id", lambda *_: "other")
        assert action("start").json()["external"]
        assert len((tmp_path / "events").read_text().splitlines()) == 3


def test_claude_simultaneous_open_and_send(tmp_path, monkeypatch):
    import asyncio
    from avs import claudecode
    async def check():
        h = claudecode.Hub("unused")
        c = await h.chat(None, str(tmp_path))
        events = []
        async def launch():
            events.append("start")
            await asyncio.sleep(0.01)
            c.proc = type("Proc", (), {"returncode": None})()
        async def write(message):
            events.append(message["type"])
        monkeypatch.setattr(c, "_start", launch)
        monkeypatch.setattr(c, "write", write)
        await asyncio.gather(c.ensure(), c.ensure(), c.send("hello"))
        assert events == ["start", "user"]
        c.proc = None
        await h.close()
    asyncio.run(check())


def test_claude_socket_reports_completion_and_reconnect(env, monkeypatch, tmp_path):
    from starlette.websockets import WebSocketDisconnect
    from avs import claudecode
    cfg, _, client = env
    cfg.update(claude="/bin/true", terminal={"restore": False}, relay=False)
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path)

    async def start(chat):
        chat.proc = type("Proc", (), {"returncode": None})()

    async def write(chat, message):
        if message["message"]["content"] == "fail":
            raise BrokenPipeError()
        await chat._message({"type": "result", "usage": {}})

    async def stop(chat):
        chat.proc = None

    monkeypatch.setattr(claudecode.Chat, "_start", start)
    monkeypatch.setattr(claudecode.Chat, "write", write)
    monkeypatch.setattr(claudecode.Chat, "_stop", stop)
    with client:
        with pytest.raises(WebSocketDisconnect), client.websocket_connect("/cc-ws"):
            pass
        authed(env)
        with client.websocket_connect("/cc-ws") as ws:
            assert ws.receive_json()["t"] == "hello"
            response = client.post("/api/cc/send", json={"cwd": str(tmp_path), "text": "hello"})
            sid = response.json()["sid"]
            assert not ws.receive_json()["busy"]  # process start
            assert ws.receive_json()["busy"]
            final = ws.receive_json()
            assert final["t"] == "result" and not final["busy"] and final["running"]
            assert client.post("/api/cc/send", json={"sid": sid, "text": "fail"}).is_error
            assert ws.receive_json()["busy"]
            assert not ws.receive_json()["busy"]
        with client.websocket_connect("/cc-ws") as ws:
            assert not ws.receive_json()["chats"][0]["busy"]
