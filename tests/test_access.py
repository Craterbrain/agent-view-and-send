import json
import os
import select
import socket
import subprocess
import threading
import time
import uuid
from pathlib import Path

import pytest
import uvicorn
from fastapi.testclient import TestClient

from avs import access, core, server


@pytest.fixture
def cfg(tmp_path, monkeypatch):
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    return dict(core.load_config(), root=str(tmp_path / "AVS"))


def test_discovery_scope(cfg):
    c = TestClient(server.make_app(cfg), client=("127.0.0.1", 1))
    for path in ("/static/chat.js", "/manifest.webmanifest", "/api/ping", "/missing", "/api/state"):
        r = c.get(path)
        assert r.status_code == 401 and not r.content
    for age in (0, 600):
        nonce = f"{int(time.time()) - age}.{uuid.uuid4()}"
        challenge = "testserver/" + nonce
        headers = {"X-AVS-Ping": nonce + "." + access.proof(cfg["token"], "ping/" + challenge)}
        r = c.get("/api/ping", headers=headers)
        if age:
            assert r.status_code == 401
            continue
        assert r.headers["x-avs-pong"] == access.proof(cfg["token"], "pong/" + challenge)
        assert c.get("/api/state", headers=headers).status_code == 401
        assert c.get("/api/ping", headers={**headers, "Host": "other"}).status_code == 401
        assert c.post("/api/ping", headers=headers).status_code == 401


@pytest.fixture
def listener(cfg):
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    addr = sock.getsockname()
    sv = uvicorn.Server(uvicorn.Config(server.make_app(cfg), http=access.guarded_protocol(cfg),
                                      proxy_headers=False, log_level="error"))
    thread = threading.Thread(target=sv.run, kwargs={"sockets": [sock]}, daemon=True)
    thread.start()
    try:
        for _ in range(300):
            if sv.started:
                break
            time.sleep(.01)
        assert sv.started
        yield addr
    finally:
        sv.should_exit = True
        thread.join(5)
        sock.close()


def test_socket_gate(listener, cfg):
    def request(path, extra="", method="GET", body=""):
        with socket.create_connection(listener, timeout=3) as s:
            s.sendall(f"{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n{body}".encode())
            try:
                return s.recv(4096)
            except ConnectionResetError:
                return b""
    cookie = "Cookie: avs=" + cfg["token"] + "\r\n"
    upgrade = ("Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
               "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n")
    for path in ("/", "/api/ping", "/static/chat.js", "/manifest.webmanifest", "/api/state", "/v/wrong/x", "/unknown"):
        assert not request(path)
        assert not request(path, "Cookie: avs=wrong\r\nCF-Connecting-IP: 127.0.0.1\r\n")
    assert not request("/api/upload", "Content-Length: 3\r\nExpect: 100-continue\r\n", "POST", "abc")
    assert not request("/cc-ws", upgrade)
    assert not request("/?t=" + cfg["token"], upgrade)
    nonce = f"{int(time.time())}.{uuid.uuid4()}"
    signed = "X-AVS-Ping: " + nonce + "." + access.proof(cfg["token"], "ping/localhost/" + nonce) + "\r\n"
    assert request("/api/ping", signed).startswith(b"HTTP/1.1 200")
    assert not request("/api/ping", signed)
    assert request("/api/ping", cookie).startswith(b"HTTP/1.1 200")
    assert request("/?t=" + cfg["token"]).startswith(b"HTTP/1.1 303")
    assert request("/cc-ws", cookie + upgrade).startswith(b"HTTP/1.1 101")


def test_android_discovery(listener, cfg, tmp_path):
    android_probe(listener, cfg, tmp_path)


def android_probe(listener, cfg, tmp_path):
    source = tmp_path / "Probe.java"
    source.write_text("""
import app.avs.shared.PairedPing;
import java.net.*;
class Probe {
    public static void main(String[] args) throws Exception {
        URL url = new URL(args[0]);
        if (!PairedPing.check((HttpURLConnection) url.openConnection(), args[1], 3000)
            || PairedPing.check((HttpURLConnection) url.openConnection(), "wrong", 3000))
            throw new AssertionError();
    }
}
""")
    subprocess.run(["javac", "-d", tmp_path, Path("shared/PairedPing.java"), source], check=True)
    subprocess.run(["java", "-cp", tmp_path, "Probe", f"http://127.0.0.1:{listener[1]}/api/ping", cfg["token"]], check=True)


@pytest.fixture
def native_listener(cfg):
    binary = Path(__file__).resolve().parents[1] / "native/target/release/avs-loopback"
    if not binary.exists():
        pytest.fail("Build the native release binaries first")
    root = core.root_of(cfg)
    with subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env={}) as child:
        try:
            child.stdin.write(json.dumps(dict(token=cfg["token"], root=str(root))).encode() + b"\n")
            child.stdin.close()
            assert select.select([child.stdout], [], [], 5)[0]
            yield ("127.0.0.1", int(child.stdout.readline()))
        finally:
            child.terminate()
            child.wait(timeout=5)


def exchange(addr, path, headers="", method="GET"):
    with socket.create_connection(addr, timeout=3) as s:
        s.sendall(f"{method} {path} HTTP/1.1\r\nHost: localhost\r\n{headers}\r\n".encode())
        try:
            with s.makefile("rb") as reader:
                return reader.read()
        except ConnectionResetError:
            return b""


def test_native_discovery(native_listener, cfg, tmp_path):
    android_probe(native_listener, cfg, tmp_path)
    cookie = f"Cookie: avs={cfg['token']}\r\n"
    for age in [300, -300, 0]:
        nonce = f"{int(time.time()) - age}.{uuid.uuid4()}"
        signed = "X-AVS-Ping: " + nonce + "." + access.proof(cfg["token"], "ping/localhost/" + nonce) + "\r\n"
        assert not exchange(native_listener, "/api/state", signed)
        assert not exchange(native_listener, "/api/ping", signed, "POST")
        response = exchange(native_listener, "/api/ping", signed)
        if age:
            assert not response
        else:
            assert response.endswith(b'{"avs":1}')
            assert access.proof(cfg["token"], "pong/localhost/" + nonce).encode() in response
            assert not exchange(native_listener, "/api/ping", signed)
    assert not exchange(native_listener, "/api/ping", cookie + "X-AVS-Ping: invalid\r\n")
    assert exchange(native_listener, "/api/ping", cookie).startswith(b"HTTP/1.1 200")


def test_native_pairing_and_drop(native_listener, cfg):
    token = cfg["token"]
    cookie = f"Cookie: avs={token}\r\n"
    upgrade = "Connection: upgrade\r\nUpgrade: websocket\r\n"
    with socket.create_connection(native_listener, timeout=3) as stalled:
        stalled.sendall(b"GET /api/state HTTP/1.1\r\n")
        for path in ["/", "/api/state", "/api/ping", "/cc-ws", "/v/wrong/x", "/api/files/outbox/a", "/static/chat.js"]:
            assert not exchange(native_listener, path)
            assert not exchange(native_listener, path, "Cookie: avs=wrong\r\nCF-Connecting-IP: 127.0.0.1\r\n")
        assert not exchange(native_listener, "/api/state", cookie + "Host: other\r\n")
        assert not exchange(native_listener, "/api/state", cookie + "Cookie: avs=wrong\r\n")
        assert not exchange(native_listener, "/api/state", f"X-AVS-Token: {token}\r\n")
        assert not exchange(native_listener, "/?t=" + token, upgrade)
        assert not exchange(native_listener, "/cc-ws", upgrade)
        assert not exchange(native_listener, "/api/upload", "Expect: 100-continue\r\nContent-Length: 9\r\n", "POST")
        response = exchange(native_listener, "/?t=" + token)
        assert response.startswith(b"HTTP/1.1 303") and f"Set-Cookie: avs={token};".encode() in response
        assert exchange(native_listener, "/api/state", cookie).startswith(b"HTTP/1.1 200")


def test_native_files(native_listener, cfg, tmp_path):
    root = core.root_of(cfg)
    cookie = f"Cookie: avs={cfg['token']}\r\n"
    content = os.urandom(2 << 20)
    (root / "outbox" / "two words.txt").write_bytes(content)
    (root / "inbox" / "in.txt").write_bytes(b"in")
    (root / "inbox" / ".hidden").write_bytes(b"hidden")
    (tmp_path / "outside").write_bytes(b"private")
    (root / "inbox" / "link").symlink_to(tmp_path / "outside")
    os.mkfifo(root / "inbox" / "pipe")
    state = json.loads(exchange(native_listener, "/api/state", cookie).split(b"\r\n\r\n", 1)[1])
    assert [r["name"] for r in state["inbox"]] == ["in.txt"]
    assert state["outbox"][0]["size"] == len(content)
    file_path = "/api/files/outbox/two%20words.txt"
    assert exchange(native_listener, file_path, cookie).split(b"\r\n\r\n", 1)[1] == content
    assert exchange(native_listener, file_path, cookie, "DELETE").startswith(b"HTTP/1.1 501")
    assert (root / "outbox" / "two words.txt").exists()
    for tail in [".hidden", "link", "pipe", "%2e%2e%2foutside", "../outside", "foo%00bar"]:
        assert exchange(native_listener, "/api/files/inbox/" + tail, cookie).startswith(b"HTTP/1.1 404")


def test_verifier_failure_denies(cfg, monkeypatch):
    from starlette.requests import Request
    req = Request(dict(type="http", client=("127.0.0.1", 1), method="GET", path="/api/state",
                       headers=[], query_string=b""))
    assert access.authorize(req, cfg) == 401
    monkeypatch.setattr(access, "_verify", lambda *_: 500)
    assert access.authorize(req, cfg) == 403
    req = Request(dict(type="http", client=("192.0.2.1", 1), method="GET", path="/api/state",
                       headers=[], query_string=b""))
    monkeypatch.setattr(access, "_verify", lambda *_: 0)
    assert access.authorize(req, cfg) == 403        # the network allowlist stays ahead of the verifier


@pytest.fixture
def encrypted(cfg, listener):
    import ssl
    from native.listener_replay import launch, native
    if not (native / "target/release/avs-loopback").exists():
        pytest.skip("Build native release binaries first")
    cert, _ = core.tls_files(cfg)
    context = ssl.create_default_context(cafile=str(cert))
    context.check_hostname = False  # the phone checks the paired public key instead
    options = dict(token=cfg["token"], root=cfg["root"], tls_dir=str(cert.parent),
                   max_upload_mb=1, chat_port=listener[1])
    with launch("rust", options) as (port, _):
        yield port, context


def test_rust_tls_pairing(encrypted, cfg):
    import base64
    import hashlib
    from cryptography import x509
    from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat
    port, context = encrypted
    with socket.create_connection(("127.0.0.1", port), timeout=3) as tcp, context.wrap_socket(tcp) as tls:
        cert = x509.load_der_x509_certificate(tls.getpeercert(binary_form=True))
        der = cert.public_key().public_bytes(Encoding.DER, PublicFormat.SubjectPublicKeyInfo)
        pin = base64.urlsafe_b64encode(hashlib.sha256(der).digest()).rstrip(b"=").decode()
        assert pin == core.tls_fingerprint(cfg)
        tls.sendall(b"GET /cc-ws HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n")
        assert tls.recv(1024) == b""
    with socket.create_connection(("127.0.0.1", port), timeout=3) as tcp, context.wrap_socket(tcp) as tls:
        tls.sendall(f"GET /?t={cfg['token']} HTTP/1.1\r\nHost: localhost\r\n\r\n".encode())
        response = tls.recv(1024)
        assert b"303 See Other" in response and b"; Secure" in response


def test_rust_chat_delivery(encrypted, cfg, tmp_path):
    from websockets.sync.client import connect
    port, context = encrypted
    fake = tmp_path / "codex-test"
    fake.write_text("""#!/usr/bin/env python3
import json,sys
for raw in sys.stdin:
    m = json.loads(raw)
    if m.get("method") == "model/list":
        print(json.dumps({"method":"item/tool/requestUserInput","id":17,"params":{"questions":[]}}),flush=True)
    if "id" in m and "method" in m:
        print(json.dumps({"id":m["id"],"result":{}}),flush=True)
""")
    fake.chmod(0o700)
    cfg.update(claude="/bin/true", codex=str(fake), codex_directory=str(tmp_path))

    def open_ws(route):
        return connect(f"wss://127.0.0.1:{port}/{route}", ssl=context, proxy=None,
                       additional_headers={"Cookie": "avs=" + cfg["token"]}, close_timeout=1, open_timeout=3)

    with open_ws("cc-ws") as ws:
        assert json.loads(ws.recv(timeout=3))["t"] == "hello"
        assert ws.ping().wait(2)
    with open_ws("codex-ws") as ws:
        assert json.loads(ws.recv(timeout=3))["method"] == "avs/status"
        ws.send(json.dumps({"id": 102, "method": "model/list"}))
        frames = [json.loads(ws.recv(timeout=3)) for _ in range(3)]
        assert any(m.get("ask") == 17 for m in frames)
        assert {"id": 102, "result": {}} in frames
    with open_ws("codex-ws") as ws:
        assert json.loads(ws.recv(timeout=3))["params"]["running"]
        assert json.loads(ws.recv(timeout=3))["ask"] == 17
        ws.send(json.dumps({"answer": 17, "result": {}}))
        assert json.loads(ws.recv(timeout=3))["method"] == "serverRequest/resolved"


def test_rust_upload(encrypted, cfg, tmp_path):
    import http.client
    from urllib.parse import urlencode
    port, context = encrypted
    root = Path(cfg["root"])
    headers = {"Cookie": "avs=" + cfg["token"], "Content-Type": "multipart/form-data; boundary=avs-test"}

    def upload(path, files, chunked=False, final=True):
        data = b"".join(b'--avs-test\r\nContent-Disposition: form-data; name="files"; filename="' +
                        name.encode() + b'"\r\nContent-Type: application/octet-stream\r\n\r\n' + raw + b"\r\n"
                        for name, raw in files)
        if final:
            data += b"--avs-test--\r\n"
        body = (data[i:i+8191] for i in range(0, len(data), 8191)) if chunked else data
        conn = http.client.HTTPSConnection("127.0.0.1", port, context=context, timeout=5)
        try:
            conn.request("POST", path, body, headers, encode_chunked=chunked)
            response = conn.getresponse()
            return response.status, json.loads(response.read())
        finally:
            conn.close()

    content = os.urandom(1 << 20)
    outside = tmp_path / "outside"
    outside.write_bytes(b"untouched")
    (root / "inbox" / "doc.txt").symlink_to(outside)
    status, result = upload("/api/upload", [("../../doc.txt", content), ("doc.txt", b"2")], True)
    assert status == 200 and result["saved"] == ["doc (2).txt", "doc (3).txt"]
    assert Path(result["paths"][0]).read_bytes() == content
    assert outside.read_bytes() == b"untouched"
    status, result = upload("/api/cc/upload", [("photo.png", b"photo")])
    assert status == 200 and result["paths"] == [str(root / "code-inbox/photo.png")]
    for path, expected in [(result["paths"][0], 200), (str(outside), 404)]:
        conn = http.client.HTTPSConnection("127.0.0.1", port, context=context, timeout=5)
        conn.request("GET", "/api/cc/file?" + urlencode({"path": path}), headers=headers)
        response = conn.getresponse()
        assert response.status == expected
        if expected == 200:
            assert response.read() == b"photo"
        conn.close()
    assert upload("/api/cc/upload", [("bad", b"partial")], final=False)[0] == 400
    assert upload("/api/cc/upload", [("ok", b"first"), ("oversize", content + b"!")])[0] == 413
    assert [f.name for f in (root / "code-inbox").iterdir()] == ["photo.png"]


def test_rust_lan_event_stream(encrypted, cfg):
    import http.client
    port, context = encrypted
    cfg["claude"] = "/bin/true"
    conn = http.client.HTTPSConnection("127.0.0.1", port, context=context, timeout=4)
    try:
        conn.request("GET", "/api/cc/events", headers={"Cookie": "avs=" + cfg["token"]})
        with conn.getresponse() as res:
            assert res.status == 200 and res.headers["Content-Type"] == "text/event-stream"
            line = res.readline()
            assert line.startswith(b"data: ") and json.loads(line[6:])["t"] == "hello"
            assert res.readline() == b"\n"
    finally:
        conn.close()


def test_rust_rapid_reconnect(encrypted, cfg):
    from websockets.sync.client import connect

    port, context = encrypted
    cfg["claude"] = "/bin/true"
    for _ in range(50):
        with connect(f"wss://127.0.0.1:{port}/cc-ws", ssl=context, proxy=None,
                     additional_headers={"Cookie": "avs=" + cfg["token"]}, open_timeout=3, close_timeout=1) as ws:
            assert json.loads(ws.recv(timeout=3))["t"] == "hello"
        assert ws.close_code == 1000


def test_rust_upload_requires_authentication(encrypted, cfg):
    port, context = encrypted
    root = Path(cfg["root"])
    for auth in ("", "Cookie: avs=invalid\r\n"):
        with socket.create_connection(("127.0.0.1", port), timeout=3) as tcp, context.wrap_socket(tcp) as tls:
            tls.sendall(f"POST /api/upload HTTP/1.1\r\nHost: localhost\r\n{auth}Expect: 100-continue\r\n"
                        "Content-Length: 20000\r\nContent-Type: multipart/form-data; boundary=a\r\n\r\n".encode())
            assert tls.recv(1024) == b""
    assert not list((root / "inbox").iterdir())


def test_rust_android_ws_and_upload(encrypted, cfg, tmp_path):
    cfg["claude"] = "/bin/true"
    port, _ = encrypted
    # The two platform-only references in the actual app's Ws.java.
    build = tmp_path / "Build.java"
    build.write_text("package android.os; public class Build { public static class VERSION { public static final int SDK_INT=35; } }")
    base64 = tmp_path / "Base64.java"
    base64.write_text("""package android.util;
public class Base64 {
    public static final int NO_WRAP = 2;
    public static String encodeToString(byte[] b, int flags) { return java.util.Base64.getEncoder().encodeToString(b); }
}
""")
    subprocess.run(["javac", "-d", tmp_path, build, base64, "code-app/src/app/avs/code/Ws.java",
                    "tests/NativePhone.java"], check=True)
    subprocess.run(["java", "-cp", tmp_path, "app.avs.code.NativePhone", f"https://127.0.0.1:{port}"],
                   input=cfg["token"] + "\n" + core.tls_fingerprint(cfg) + "\n", text=True, check=True, timeout=15)
    assert (Path(cfg["root"]) / "code-inbox/phone.bin").read_bytes() == bytes(200000)


def test_terminal_relay_rejects_before_backend(cfg):
    import ssl
    from native.listener_replay import launch, native
    if not (native / "target/release/avs-loopback").exists():
        pytest.skip("Build native release binaries first")
    cert, _ = core.tls_files(cfg)
    ctx = ssl.create_default_context(cafile=str(cert))
    ctx.check_hostname = False
    with socket.socket() as backend:
        backend.bind(("127.0.0.1", 0))
        backend.listen()
        options = dict(token=cfg["token"], root=str(core.root_of(cfg)), terminal_port=backend.getsockname()[1])
        path = "/term-ws/012345abcdef"
        upgrade = ("Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n"
                   "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n")
        cookie = f"Cookie: avs={cfg['token']}\r\n"
        with launch("rust", options) as (port, _):
            assert exchange(("127.0.0.1", port), path, cookie + upgrade).startswith(b"HTTP/1.1 501")
        with launch("rust", dict(options, tls_dir=str(cert.parent))) as (port, _):
            for target, auth in [(path, ""), (path, "Cookie: avs=wrong\r\n"), (path + "%2Fmore", cookie)]:
                with socket.create_connection(("127.0.0.1", port), timeout=3) as tcp, ctx.wrap_socket(tcp) as stream:
                    stream.sendall(f"GET {target} HTTP/1.1\r\nHost: localhost\r\n{auth}{upgrade}\r\n".encode())
                    data = stream.recv(1024)
                    if auth == cookie:
                        assert data.startswith(b"HTTP/1.1 501")
                    else:
                        assert not data
        assert not select.select([backend], [], [], 0)[0]


def test_terminal_http_rejected_before_backend(cfg):
    import httpx
    import ssl
    from native.listener_replay import launch, native
    if not (native / "target/release/avs-loopback").exists():
        pytest.skip("Build native release binaries first")
    cert, _ = core.tls_files(cfg)
    ctx = ssl.create_default_context(cafile=str(cert))
    ctx.check_hostname = False
    with socket.socket() as backend:
        backend.bind(("127.0.0.1", 0))
        backend.listen()
        options = dict(token=cfg["token"], root=str(core.root_of(cfg)), terminal_port=backend.getsockname()[1])
        with launch("rust", options) as (port, _):
            assert exchange(("127.0.0.1", port), "/api/term", f"Cookie: avs={cfg['token']}\r\n").startswith(b"HTTP/1.1 404")
        with launch("rust", dict(options, tls_dir=str(cert.parent))) as (port, _):
            with httpx.Client(base_url=f"https://127.0.0.1:{port}", verify=ctx, timeout=2) as client:
                for headers in ({}, {"Cookie": "avs=bad"}, {"X-AVS-Token": cfg["token"]}):
                    with pytest.raises((httpx.RemoteProtocolError, httpx.ReadError, httpx.WriteError)):
                        client.post("/api/term/new", json={}, headers=headers)
                client.cookies.set("avs", cfg["token"])
                assert client.post("/api/term/012345abcdef/event", json={}).status_code == 501
                assert client.post("/api/term/new", json=[]).status_code == 400
                assert client.post("/api/term/new", content=b"").status_code == 400
                assert client.post("/api/term/shared", content=b"{" * 65537).status_code == 413
                assert client.post("/api/term/new", content=iter([b" " * 65536, b"{}"])).status_code == 413
        assert not select.select([backend], [], [], 0)[0]
