"""AVS Code terminals (avs/term.py) through the real routes: a scripted phone with its own libghostty-vt terminal connects,
drops, comes back with fresh and stale offsets and resizes, and after each step its screen must equal the PC mirror's."""
import ctypes
import json
import struct
import sys
import time

import pytest
from fastapi.testclient import TestClient

from avs import core, server, term

LIB = term.find_library({})
pytestmark = pytest.mark.skipif(not LIB, reason="libghostty-vt for the PC is not built (code-app/tools/fetch-libghostty.sh)")

PROGRAM = r'''
import os, sys, termios, tty
out = sys.stdout
for i in range(300):
    out.write(f"\x1b[3{i % 8}mline {i:03d}\x1b[0m \x1b[38;2;{i % 256};90;160mtrue colour\x1b[0m\r\n")
out.write("ready> "); out.flush()
fd = sys.stdin.fileno()
tty.setraw(fd)
buf = b""
while True:
    ch = os.read(fd, 1)
    if not ch:
        break
    if ch != b"\r":
        buf += ch
        os.write(1, ch)
        continue
    cmd, buf = buf.decode(), b""
    os.write(1, b"\r\n")
    if cmd.startswith("flood "):
        for i in range(int(cmd.split()[1])):
            os.write(1, f"\x1b[1mflood {i:05d}\x1b[0m {'x' * 60}\r\n".encode())
    elif cmd == "dsr":                    # ask the terminal where the cursor is: the PC mirror must answer
        os.write(1, b"\x1b[6n")
        r = b""
        while not r.endswith(b"R"):
            r += os.read(fd, 1)
        os.write(1, b"answer " + r[1:] + b"\r\n")
    elif cmd == "size":
        rows, cols = os.get_terminal_size(1)[1], os.get_terminal_size(1)[0]
        os.write(1, f"size {cols}x{rows}\r\n".encode())
    elif cmd == "quit":
        break
    os.write(1, b"ready> ")
'''


class Phone:
    """What AVS Code does with the stream: a libghostty-vt terminal fed bytes, snapshots and resize marks by offset."""

    def __init__(self):
        g = term.Ghostty(LIB)
        self.lib = g.lib
        L = self.lib
        L.ghostty_snapshot_decoder_new_buf.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p), ctypes.c_char_p, ctypes.c_size_t]
        L.ghostty_snapshot_decoder_decode.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p)]
        L.ghostty_snapshot_decoder_free.argtypes = [ctypes.c_void_p]
        L.ghostty_formatter_terminal_new.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p]
        L.ghostty_formatter_set.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p]
        L.ghostty_formatter_format_alloc.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.POINTER(ctypes.c_uint8)),
                                                     ctypes.POINTER(ctypes.c_size_t)]
        L.ghostty_formatter_free.argtypes = [ctypes.c_void_p]
        self.t = None
        self.offset = -1
        self.snapshots = self.replays = 0
        self.first_frame_offset = None
        self.events = []

    def apply(self, m: bytes):
        kind, off = struct.unpack(">BQ", m[:9])
        payload = m[9:]
        if self.first_frame_offset is None:
            self.first_frame_offset = (kind, off)
        L = self.lib
        if kind == term.SNAPSHOT:
            d, t = ctypes.c_void_p(), ctypes.c_void_p()
            assert L.ghostty_snapshot_decoder_new_buf(None, ctypes.byref(d), payload, len(payload)) == 0
            assert L.ghostty_snapshot_decoder_decode(d, ctypes.byref(t)) == 0
            L.ghostty_snapshot_decoder_free(d)
            if self.t:
                L.ghostty_terminal_free(self.t)
            self.t, self.offset = t, off
            self.snapshots += 1
        elif kind == term.RESIZE:
            cols, rows, cw, ch = struct.unpack(">HHII", payload)
            if self.t is None:
                t = ctypes.c_void_p()
                assert L.ghostty_terminal_new(None, ctypes.byref(t), cols, rows) == 0
                self.t = t
                self.offset = off
            assert off <= self.offset or self.offset == -1, f"resize mark at {off} after a gap (have {self.offset})"
            L.ghostty_terminal_resize(self.t, cols, rows, cw, ch)
        elif kind == term.BYTES:
            assert self.t is not None, "bytes before a snapshot or size"
            assert off <= self.offset, f"gap: frame starts at {off}, phone has {self.offset}"
            skip = self.offset - off            # an overlap after a reconnect: drop what the phone already has
            if skip < len(payload):
                data = payload[skip:]
                L.ghostty_terminal_vt_write(self.t, data, len(data))
                self.offset += len(data)
                self.replays += 1

    def text(self, t=None) -> str:
        L = self.lib
        f = ctypes.c_void_p()
        assert L.ghostty_formatter_terminal_new(None, ctypes.byref(f), t or self.t) == 0
        vt = ctypes.c_int(1)
        L.ghostty_formatter_set(f, 1, ctypes.byref(vt))
        ptr, n = ctypes.POINTER(ctypes.c_uint8)(), ctypes.c_size_t()
        assert L.ghostty_formatter_format_alloc(f, None, ctypes.byref(ptr), ctypes.byref(n)) == 0
        s = ctypes.string_at(ptr, n.value).decode(errors="replace")
        L.ghostty_free(None, ptr, n.value)
        L.ghostty_formatter_free(f)
        return s


class Server:
    """The real AVS app on a free port (uvicorn in a thread), so the phone talks over real WebSockets."""

    def __init__(self, cfg, tls=False):
        import threading
        import uvicorn
        self.cfg = cfg
        self.app = server.make_app(cfg)
        self.token = cfg["token"]
        self.tls = tls
        extra = {}
        if tls:
            cert, key = core.tls_files(cfg)
            extra = {"ssl_certfile": str(cert), "ssl_keyfile": str(key)}
        self.srv = uvicorn.Server(uvicorn.Config(self.app, host="127.0.0.1", port=0, log_level="warning", ws="websockets", **extra))
        self.thread = threading.Thread(target=self.srv.run, daemon=True)
        self.thread.start()
        while not self.srv.started:
            time.sleep(0.02)
        self.port = self.srv.servers[0].sockets[0].getsockname()[1]

    def post(self, path, body=None):
        import httpx
        r = httpx.post(f"{'https' if self.tls else 'http'}://127.0.0.1:{self.port}{path}", json=body or {}, cookies={"avs": self.token},
                       verify=False)
        r.raise_for_status()
        return r.json()

    def connect(self, sid):
        from websockets.sync.client import connect
        import ssl
        ctx = None
        if self.tls:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
        url = f"{'wss' if self.tls else 'ws'}://127.0.0.1:{self.port}/term-ws/{sid}"
        for attempt in range(3):
            try:
                # a quick reconnect over TLS now and then gets no handshake answer (about 1 in 6 runs, with either uvicorn
                # websockets backend; see TERMINAL-DESIGN.md "Known issues"). The phone retries on a timeout; so does this.
                return connect(url, additional_headers={"Cookie": f"avs={self.token}"}, max_size=None, ssl=ctx,
                               open_timeout=3 if self.tls else 10)
            except TimeoutError:
                if attempt == 2:
                    raise

    def session(self, sid):
        return self.app.state.terms["h"].get(sid)

    def on_loop(self, fn):
        """Run fn on the server's event loop (where the sessions live) and return its result."""
        import asyncio
        async def call():
            return fn()
        return asyncio.run_coroutine_threadsafe(call(), self.srv_loop()).result(5)

    def srv_loop(self):
        if not getattr(self, "_loop", None):              # the loop the sessions live on (kept: a restart empties them)
            self._loop = next(iter(self.app.state.terms["h"].sessions.values())).loop
        return self._loop

    def stop(self):
        self.srv.should_exit = True
        self.thread.join(5)


@pytest.fixture
def srv(tmp_path, monkeypatch):
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    cfg = core.load_config()
    cfg["root"] = str(tmp_path / "AVS")
    cfg["relay"] = False                      # no notifications to ntfy.sh from tests
    monkeypatch.setattr(term.Host, "argv_for", lambda self, kind: [sys.executable, "-c", PROGRAM])
    s = Server(cfg)
    yield s
    s.on_loop(lambda: s.app.state.terms["h"].close()) if s.app.state.terms.get("h") and s.app.state.terms["h"].sessions else None
    s.stop()


def pump(ws, phone, until=None, quiet=0.4, limit=15.0):
    """Read frames into the phone until `until(screen text)` holds and the stream has been quiet for `quiet` seconds."""
    end = time.time() + limit
    last = time.time()
    while time.time() < end:
        try:
            m = ws.recv(timeout=0.05)
        except TimeoutError:
            m = None
        if isinstance(m, bytes):
            phone.apply(m)
            last = time.time()
        elif isinstance(m, str):
            phone.events.append(json.loads(m))
            last = time.time()
        elif time.time() - last > quiet and (until is None or (phone.t and until(phone.text()))):
            return
    raise AssertionError("timed out; phone screen ends:\n" + (phone.text()[-800:] if phone.t else "(none)"))


def hello(ws, phone, cols=80, rows=24, build=None):
    ws.send(json.dumps({"t": "hello", "offset": phone.offset, "cols": cols, "rows": rows, "cw": 9, "ch": 18,
                        "build": build if build is not None else term.Ghostty(LIB).version}))


def same_as_mirror(srv, sid, phone):
    s = srv.session(sid)
    want = srv.on_loop(lambda: (phone.text(s.mirror.t), s.end))
    assert phone.offset == want[1], f"phone at {phone.offset}, PC at {want[1]}"
    assert phone.text() == want[0]


def type_line(ws, text):
    ws.send(text.encode() + b"\r")


@pytest.fixture(params=["direct", "rust"])
def terminal_transport(request, srv, monkeypatch):
    import httpx
    if request.param == "direct":
        with httpx.Client(base_url=f"http://127.0.0.1:{srv.port}", cookies={"avs": srv.token}) as client:
            yield client
        return
    import ssl
    from native.listener_replay import launch, native
    from websockets.sync.client import connect
    if not (native / "target/release/avs-loopback").exists():
        pytest.skip("Build native release binaries first")
    cert, _ = core.tls_files(srv.cfg)
    ctx = ssl.create_default_context(cafile=str(cert))
    ctx.check_hostname = False
    cfg = dict(root=str(core.root_of(srv.cfg)), token=srv.token, terminal_port=srv.port, tls_dir=str(cert.parent))
    with launch("rust", cfg) as (port, _):
        def via_rust(sid):
            return connect(f"wss://127.0.0.1:{port}/term-ws/{sid}", ssl=ctx,
                           additional_headers={"Cookie": f"avs={srv.token}"}, max_size=None, open_timeout=5)
        monkeypatch.setattr(srv, "connect", via_rust)
        with httpx.Client(base_url=f"https://127.0.0.1:{port}", verify=ctx, cookies={"avs": srv.token}) as client:
            def post(path, body=None):
                response = client.post(path, json=body or {})
                response.raise_for_status()
                return response.json()
            monkeypatch.setattr(srv, "post", post)
            yield client


def test_connect_drop_resume_stale_resize_and_queries(terminal_transport, srv, monkeypatch):
    info = srv.post("/api/term/new", {"kind": "shell", "cols": 80, "rows": 24, "cw": 9, "ch": 18})
    sid = info["id"]
    time.sleep(0.5)                                     # the program prints its 300 lines before anyone is attached

    # 1. a new phone: snapshot, then live
    p = Phone()
    with srv.connect(sid) as ws:
        hello(ws, p)
        pump(ws, p, lambda t: "ready>" in t)
        assert p.snapshots == 1 and p.events[0]["t"] == "welcome"
        same_as_mirror(srv, sid, p)
        type_line(ws, "flood 50")
        pump(ws, p, lambda t: "flood 00049" in t)
        same_as_mirror(srv, sid, p)
    dropped_at = p.offset

    # 2. output while the phone is away, then it comes back with its offset: exact replay from there, no snapshot
    with srv.connect(sid) as ws:
        ws.send(json.dumps({"t": "hello", "offset": p.offset, "cols": 80, "rows": 24, "cw": 9, "ch": 18}))
        # nothing new yet; make some while attached
        type_line(ws, "flood 20")
        p.first_frame_offset = None
        pump(ws, p, lambda t: "flood 00019" in t)
        assert p.snapshots == 1 and p.first_frame_offset[1] == dropped_at
        same_as_mirror(srv, sid, p)

    # 3. a resize mid-stream reaches the phone as a mark at the right offset; the program sees the new size
    with srv.connect(sid) as ws:
        hello(ws, p)
        pump(ws, p)
        ws.send(json.dumps({"t": "resize", "cols": 60, "rows": 30, "cw": 9, "ch": 18}))
        type_line(ws, "size")
        pump(ws, p, lambda t: "size 60x30" in t)
        same_as_mirror(srv, sid, p)

        # 4. the program asks the terminal where its cursor is: the PC mirror answers through the pty
        type_line(ws, "dsr")
        pump(ws, p, lambda t: "answer [" in t)
        same_as_mirror(srv, sid, p)
        stale = p.offset

    # 5. a stale offset (the ring has moved past it): the phone gets a snapshot, not a desynchronised screen
    monkeypatch.setattr(term, "RING_BYTES", 64 << 10)
    q = Phone()
    with srv.connect(sid) as ws:
        hello(ws, q, cols=60, rows=30)
        pump(ws, q)
        type_line(ws, "flood 3000")
        pump(ws, q, lambda t: "flood 02999" in t)
        same_as_mirror(srv, sid, q)
    assert srv.session(sid).start > stale
    with srv.connect(sid) as ws:
        p.snapshots = 0
        hello(ws, p, cols=60, rows=30)
        pump(ws, p, lambda t: "flood 02999" in t)
        assert p.snapshots == 1
        same_as_mirror(srv, sid, p)

    # 6. two phones at once both stay in step
    a, b = Phone(), Phone()
    with srv.connect(sid) as wa, srv.connect(sid) as wb:
        hello(wa, a, cols=60, rows=30)
        hello(wb, b, cols=60, rows=30)
        pump(wa, a)
        pump(wb, b)
        type_line(wa, "flood 200")
        pump(wa, a, lambda t: "flood 00199" in t)
        pump(wb, b, lambda t: "flood 00199" in t)
        same_as_mirror(srv, sid, a)
        same_as_mirror(srv, sid, b)

    # 7. the program ends: the phone is told, and the session is listed as ended
    with srv.connect(sid) as ws:
        hello(ws, p, cols=60, rows=30)
        type_line(ws, "quit")
        pump(ws, p, lambda t: True, quiet=1.0)
        assert any(e.get("t") == "exit" for e in p.events)
    assert srv.post("/api/term/" + sid + "/kill")["running"] is False


def test_image_insert_from_hook(terminal_transport, srv, tmp_path):
    """A hook reports Claude read an image: every phone gets an insert (sized from the file header, with the texts to anchor
    on), a phone that connects later gets it too, and only reported files are served."""
    import base64
    import httpx
    png = tmp_path / "shot.png"
    png.write_bytes(base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAMAAAACCAYAAACddGYaAAAAEklEQVR4nGP4z8DwH4YZGBgYAGh0Bf2Xx8mHAAAAAElFTkSuQmCC"))
    sid = srv.post("/api/term/new", {"kind": "shell", "cols": 40, "rows": 10})["id"]
    p = Phone()
    with srv.connect(sid) as ws:
        hello(ws, p, cols=40, rows=10)
        pump(ws, p, lambda t: "ready>" in t)
        base = f"http://127.0.0.1:{srv.port}/api/term/{sid}"
        r = httpx.post(base + "/event", json={"tool": "Read", "input": {"file_path": str(png)}, "cwd": str(tmp_path)},
                       headers={"X-AVS-Token": srv.token})
        iid = r.json()["insert"]
        assert iid
        pump(ws, p, lambda t: any(e.get("t") == "insert" for e in p.events))
        ins = next(e for e in p.events if e.get("t") == "insert")
        assert (ins["w"], ins["h"]) == (3, 2) and "shot.png)" in ins["needle"] and "Read 1 file" in ins["needle"]
        # not an image, or not a Read: nothing
        assert httpx.post(base + "/event", json={"tool": "Read", "input": {"file_path": __file__}}, headers={"X-AVS-Token": srv.token}).json()["insert"] is None
        assert httpx.post(base + "/event", json={"tool": "Edit", "input": {"file_path": str(png)}}, headers={"X-AVS-Token": srv.token}).json()["insert"] is None
        # the hook's token is the only way in without the cookie
        assert httpx.post(base + "/event", json={}).status_code in (401, 403)
        got = terminal_transport.get(f"/api/term/{sid}/image/{iid}")
        assert got.status_code == 200 and got.content == png.read_bytes()
        assert terminal_transport.get(f"/api/term/{sid}/image/0000000000").status_code == 404
    q = Phone()
    with srv.connect(sid) as ws:
        hello(ws, q, cols=40, rows=10)
        pump(ws, q, lambda t: any(e.get("t") == "insert" and e["id"] == iid for e in q.events))


def test_close_ends_a_program_that_ignores_hangup(srv, monkeypatch):
    """Claude Code ignores SIGHUP: closing its session must still end it (SIGTERM, then SIGKILL), and collect it (no zombie)."""
    import os
    stubborn = "import signal, time\nsignal.signal(signal.SIGHUP, signal.SIG_IGN)\nprint('ready>', flush=True)\ntime.sleep(60)\n"
    monkeypatch.setattr(term.Host, "argv_for", lambda self, kind: [sys.executable, "-c", stubborn])
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    time.sleep(0.5)
    pid = srv.session(sid).proc.pid
    srv.post(f"/api/term/{sid}/close")
    for _ in range(50):
        time.sleep(0.2)
        try:
            os.kill(pid, 0)
        except (ProcessLookupError, FileNotFoundError):
            break
    else:
        raise AssertionError("the program is still running 10 s after its session was closed")


def test_closed_session_is_freed_without_cyclic_gc(srv):
    """A closed terminal's history (up to RING_BYTES) must go when it closes, not whenever the cyclic GC next runs:
    no reference cycle may hold the Session (the mirror's ctypes callbacks once did, through ctypes.cast)."""
    import gc
    import weakref
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    time.sleep(0.5)
    ref = srv.on_loop(lambda: weakref.ref(srv.session(sid)))
    assert ref() is not None and ref().mirror is not None
    gc.disable()
    try:
        srv.post(f"/api/term/{sid}/close")
        for _ in range(30):                   # the request handler's frame lets go once the reply is sent
            if srv.on_loop(ref) is None:
                break
            time.sleep(0.1)
        assert ref() is None, [type(r).__name__ for r in gc.get_referrers(ref())]
    finally:
        gc.enable()


def test_shared_shell_is_one_session_until_it_ends(terminal_transport, srv):
    """Every chat's header button opens the same shell; once it ends, the next press starts a fresh one."""
    a = srv.post("/api/term/shared", {"cols": 60, "rows": 20})
    b = srv.post("/api/term/shared", {"cols": 60, "rows": 20})
    assert a["id"] == b["id"] and a["shared"] and a["kind"] == "shell"
    other = srv.post("/api/term/new", {"kind": "shell"})
    assert not other["shared"] and other["id"] != a["id"]
    srv.post(f"/api/term/{a['id']}/close")
    c = srv.post("/api/term/shared", {})
    assert c["id"] != a["id"] and c["shared"]
    listing = terminal_transport.get("/api/term").json()
    assert {s["id"] for s in listing["sessions"]} == {other["id"], c["id"]}
    assert terminal_transport.post(f"/api/term/{a['id']}/kill", json={}).status_code == 404


def test_shell_starts_without_a_welcome_message(monkeypatch):
    """fish's greeting (fastfetch on CachyOS) is switched off unless the config asks for it; a custom command wins."""
    monkeypatch.setenv("SHELL", "/usr/bin/fish")
    monkeypatch.setattr(term, "find_library", lambda cfg: None)
    assert term.Host({}).argv_for("shell") == ["/usr/bin/fish", "-l", "-C", "function fish_greeting; end"]
    assert term.Host({"terminal": {"greeting": True}}).argv_for("shell") == ["/usr/bin/fish", "-l"]
    assert term.Host({"terminal": {"shell": "bash --norc"}}).argv_for("shell") == ["bash", "--norc"]
    monkeypatch.setenv("SHELL", "/bin/bash")
    assert term.Host({}).argv_for("shell") == ["/bin/bash", "-l"]


ASKS = """import os, subprocess, sys
helper = os.environ["AVS_ASKPASS_HELPER"]
for _ in range(2):
    r = subprocess.run([sys.executable, helper, "[sudo] password for me: "], capture_output=True, text=True)
    print("answer", r.returncode, "right" if r.stdout == "hunter2\\n" else "none", flush=True)
input()
"""


def _sudo_event(ws, phone, want="sudo"):
    end = time.time() + 10
    while time.time() < end:
        m = ws.recv(timeout=10)
        if isinstance(m, bytes):
            phone.apply(m)
        elif json.loads(m).get("t") == want:
            return json.loads(m)
    raise AssertionError("no " + want)


def _askpass_session(srv, monkeypatch):
    monkeypatch.setattr(term.Host, "argv_for", lambda self, kind: [sys.executable, "-c", ASKS])
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    ws, phone = srv.connect(sid), Phone()
    hello(ws, phone)
    return sid, ws, phone


def test_sudo_password_needs_the_encrypted_connection_and_cancels(terminal_transport, srv, monkeypatch):
    """Over plain ws a password is refused (the request stays open); cancel ends it, and sudo's helper gets nothing."""
    sid, ws, phone = _askpass_session(srv, monkeypatch)
    ask = _sudo_event(ws, phone)
    assert ask["prompt"].startswith("[sudo] password") and ask["command"] is not None
    assert srv.session(sid).info()["sudo"] == 1
    ws.send(json.dumps({"t": "sudo-reply", "id": ask["id"], "password": "hunter2"}))
    res = _sudo_event(ws, phone, "sudo-result")
    assert not res["ok"] and "encrypted" in res["message"]
    assert srv.session(sid).sudo                                    # still waiting
    ws.send(json.dumps({"t": "sudo-reply", "id": ask["id"], "cancel": True}))
    assert _sudo_event(ws, phone, "sudo-result")["ok"]
    assert _sudo_event(ws, phone, "sudo-done")["id"] == ask["id"]
    ask2 = _sudo_event(ws, phone)                                   # the program asks again (sudo would, too)
    assert ask2["id"] != ask["id"]
    ws.send(json.dumps({"t": "sudo-reply", "id": ask["id"], "cancel": True}))   # a late reply to the old one
    assert not _sudo_event(ws, phone, "sudo-result")["ok"]
    ws.send(json.dumps({"t": "sudo-reply", "id": ask2["id"], "cancel": True}))
    pump(ws, phone, until=lambda t: t.count("answer 1 none") == 2)
    assert "hunter2" not in phone.text() and b"hunter2" not in bytes(srv.session(sid).ring)
    ws.close()


@pytest.fixture
def tls_srv(tmp_path, monkeypatch):
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    cfg = core.load_config()
    cfg["root"] = str(tmp_path / "AVS")
    cfg["relay"] = False                      # no notifications to ntfy.sh from tests
    s = Server(cfg, tls=True)
    yield s
    s.on_loop(lambda: s.app.state.terms["h"].close()) if s.app.state.terms.get("h") and s.app.state.terms["h"].sessions else None
    s.stop()


def test_sudo_password_over_tls_goes_to_the_helper_once(tls_srv, monkeypatch):
    sid, ws, phone = _askpass_session(tls_srv, monkeypatch)
    ask = _sudo_event(ws, phone)
    ws.close()                                                      # the phone drops: the request survives and is asked again
    ws, phone = tls_srv.connect(sid), Phone()
    hello(ws, phone)
    again = _sudo_event(ws, phone)
    assert again["id"] == ask["id"]
    ws.send(json.dumps({"t": "sudo-reply", "id": ask["id"], "password": "hunter2"}))
    assert _sudo_event(ws, phone, "sudo-result")["ok"]
    ws.send(json.dumps({"t": "sudo-reply", "id": ask["id"], "password": "hunter2"}))   # a duplicate
    assert not _sudo_event(ws, phone, "sudo-result")["ok"]
    ask2 = _sudo_event(ws, phone)
    ws.send(json.dumps({"t": "sudo-reply", "id": ask2["id"], "cancel": True}))
    pump(ws, phone, until=lambda t: "answer 0 right" in t and "answer 1 none" in t)
    assert b"hunter2" not in bytes(tls_srv.session(sid).ring)
    ws.close()


def test_sudo_wrapper_adds_askpass(tmp_path):
    from pathlib import Path
    import subprocess
    fake = tmp_path / "sudo"
    fake.write_text('#!/bin/sh\necho "ASKPASS=$SUDO_ASKPASS ARGS=$*"\n')
    fake.chmod(0o755)
    sock = tmp_path / "s.sock"
    import socket as so
    l = so.socket(so.AF_UNIX); l.bind(str(sock))
    env = {"PATH": "/usr/bin:/bin", "AVS_REAL_SUDO": str(fake), "AVS_ASKPASS_HELPER": "/h", "AVS_ASKPASS_SOCK": str(sock)}
    run = lambda *a: subprocess.run([str(Path(term.__file__).parent / "bin" / "sudo"), *a], env=env, capture_output=True, text=True).stdout.strip()
    assert run("pacman", "-Syu") == "ASKPASS=/h ARGS=-A pacman -Syu"
    assert run("-u", "root", "id") == "ASKPASS=/h ARGS=-A -u root id"
    assert run("-n", "true") == "ASKPASS= ARGS=-n true"
    assert run("-S", "true") == "ASKPASS= ARGS=-S true"
    l.close()


def test_sessions_come_back_after_a_restart(srv, monkeypatch):
    """Saved as compressed VT text; a new host (AVS restarted) brings the session back with the same id, its old screen
    and scrollback, and the program running again. A phone with its old offset gets a snapshot of that."""
    info = srv.post("/api/term/new", {"kind": "shell", "cols": 60, "rows": 12, "cw": 9, "ch": 18})
    sid = info["id"]
    ws, phone = srv.connect(sid), Phone()
    hello(ws, phone, cols=60, rows=12)
    pump(ws, phone, until=lambda t: "ready>" in t)
    for i in range(30):                                   # enough to go into scrollback
        type_line(ws, f"line{i:02d}")
    pump(ws, phone, until=lambda t: "line29" in t)
    old_offset = phone.offset
    ws.close()
    h = srv.app.state.terms["h"]
    srv.on_loop(lambda: h.save_all(force=True))
    d = h.state_dir()
    assert (d / f"{sid}.json").exists() and (d / f"{sid}.vt.gz").exists()
    srv.on_loop(lambda: h.shutdown())                     # AVS stops: programs end, files stay
    assert (d / f"{sid}.json").exists()
    h2 = srv.on_loop(lambda: term.Host(h.cfg))            # AVS starts again
    srv.app.state.terms["h"] = h2
    assert srv.on_loop(lambda: h2.restore()) == 1
    s2 = h2.get(sid)
    assert s2 and s2.restored and s2.start > old_offset
    ws, phone = srv.connect(sid), Phone()
    phone.offset = old_offset                             # the phone remembers where it was
    hello(ws, phone, cols=60, rows=12)
    pump(ws, phone, until=lambda t: "ready>" in t and "resumed" in t)
    text = phone.text()
    assert phone.snapshots == 1
    assert "line00" in text and "line29" in text and text.index("line29") < text.index("resumed")
    ws.close()
    srv.post(f"/api/term/{sid}/close")
    assert not (d / f"{sid}.json").exists()               # closed for good: not brought back again


def test_unsupported_slash_command_opens_the_interface_and_types_it(srv, tmp_path):
    """/api/cc/tui: a command the headless chat lacks runs in Claude Code's own interface, typed once it is up."""
    info = srv.post("/api/cc/tui", {"command": "/remote-control", "cwd": str(tmp_path), "cols": 70, "rows": 20})
    assert info["kind"] == "claude" and info["running"]
    ws, phone = srv.connect(info["id"]), Phone()
    hello(ws, phone, cols=70, rows=20)
    pump(ws, phone, until=lambda t: "/remote-control" in t, limit=10)
    ws.close()


def test_remote_sudo_java_phone(terminal_transport, srv, monkeypatch, tmp_path):
    """The relay hop is plain ws. Only an authenticated ciphertext can reach the waiting helper."""
    import shutil
    import subprocess
    from pathlib import Path
    if not shutil.which("javac"):
        pytest.skip("needs a JDK to run the Android channel")
    root = Path(__file__).resolve().parent.parent
    subprocess.run(["javac", "--release", "17", "-d", tmp_path, root / "code-app/src/app/avs/code/SudoChannel.java",
                    root / "tests/SudoPhone.java"], check=True)
    monkeypatch.setattr(term.Host, "argv_for", lambda self, kind: [sys.executable, "-c", ASKS])
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    ws, phone = srv.connect(sid), Phone()
    with subprocess.Popen(["java", "-cp", tmp_path, "app.avs.code.SudoPhone"], text=True,
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as java:
        ws.send(json.dumps({"t": "hello", "sudoKey": java.stdout.readline().strip()}))
        proof = _sudo_event(ws, phone, "welcome")["sudoChannel"]
        packet = _sudo_event(ws, phone, "sudo-sealed")
        assert set(packet) == {"t", "sealed"}
        for line in [sid, core.tls_fingerprint({}), proof["identity"], proof["key"], proof["signature"], packet["sealed"]]:
            print(line, file=java.stdin, flush=True)
        ask = json.loads(java.stdout.readline())
        assert ask["prompt"].startswith("[sudo] password")
        print(ask["id"], file=java.stdin, flush=True)
        sealed = java.stdout.readline().strip()
        assert java.wait(timeout=5) == 0
    reply = {"t": "sudo-reply", "id": ask["id"], "sealed": sealed}
    for invalid in [dict(reply, sealed="AAAA" + sealed), dict(reply, sealed=None, password="hunter2")]:
        ws.send(json.dumps(invalid))
        assert not _sudo_event(ws, phone, "sudo-result")["ok"]
        assert ask["id"] in srv.session(sid).sudo
    ws.send(json.dumps(reply))
    assert _sudo_event(ws, phone, "sudo-result")["ok"]
    ws.send(json.dumps(reply))
    assert not _sudo_event(ws, phone, "sudo-result")["ok"]
    pump(ws, phone, until=lambda text: "answer 0 right" in text)
    assert "answer 0 right" in phone.text() and "hunter2" not in phone.text()
    ws.close()


def test_terminal_overflow_reconnect(terminal_transport, srv, monkeypatch):
    """A phone that misses bytes retries from its last applied offset with the same PTY."""
    from websockets.exceptions import ConnectionClosed
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    phone = Phone()
    with monkeypatch.context() as patch:
        patch.setattr(term, "QUEUE_BYTES", 128)
        with srv.connect(sid) as ws:
            hello(ws, phone)
            # Initial output can arrive after the snapshot. In either case
            # force a frame larger than this connection's tiny test budget.
            with pytest.raises(ConnectionClosed) as closed:
                while True:
                    m = ws.recv(timeout=5)
                    if isinstance(m, bytes):
                        phone.apply(m)
                        if phone.snapshots == 1 and "ready>" in phone.text():
                            type_line(ws, "flood 200")
            assert closed.value.rcvd.code == 1013
    with srv.connect(sid) as ws:
        hello(ws, phone)
        pump(ws, phone, lambda text: "ready>" in text)
        type_line(ws, "size")
        pump(ws, phone, lambda text: "size 80x24" in text)
        same_as_mirror(srv, sid, phone)


def test_quiet_terminal_ages_resize_history(srv, monkeypatch):
    monkeypatch.setattr(term, "MAX_MARKS", 4)
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    phone = Phone()
    with srv.connect(sid) as ws:
        hello(ws, phone)
        pump(ws, phone, lambda text: "ready>" in text)
    session = srv.session(sid)

    def resize():
        for cols in range(71, 81):
            session.resize(cols, 24, 9, 18)
        assert len(session.marks) == 4
        assert session.last_lost_mark == phone.offset

    srv.on_loop(resize)
    with srv.connect(sid) as ws:
        hello(ws, phone)
        pump(ws, phone)
        assert phone.snapshots == 2
        same_as_mirror(srv, sid, phone)


def test_large_binary_paste(terminal_transport, srv, monkeypatch):
    """A slow PTY forces short writes. Check every byte including embedded NULs."""
    import hashlib
    data = bytes(range(256)) * 8192
    script = """
import hashlib, os, sys, time, tty
tty.setraw(0)
print("ready>", flush=True)
remaining = int(sys.argv[1])
h = hashlib.sha256()
while remaining:
    chunk = os.read(0, min(4096, remaining))
    if not chunk:
        sys.exit(1)
    remaining -= len(chunk)
    h.update(chunk)
    time.sleep(.0005)
os.write(1, b"\\r\\n" + h.hexdigest().encode())
"""
    monkeypatch.setattr(term.Host, "argv_for", lambda self, kind: [sys.executable, "-c", script, str(len(data))])
    sid = srv.post("/api/term/new", {"kind": "shell"})["id"]
    phone = Phone()
    with srv.connect(sid) as ws:
        hello(ws, phone)
        pump(ws, phone, lambda text: "ready>" in text)
        ws.send(data)
        pump(ws, phone, lambda text: hashlib.sha256(data).hexdigest() in text, limit=8)
        assert srv.session(sid).exit_code == 0
