"""Compare shared read-only HTTP routes with fresh credentials and temporary files."""
import contextlib
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import select
import socket
import statistics
import subprocess
import sys
import tempfile
import time

native = Path(__file__).resolve().parent
sys.path.insert(0, str(native.parent))


def python_host():
    import uvicorn
    from avs import access, core, server

    cfg = dict(core.DEFAULTS, **json.loads(sys.stdin.readline()))
    cfg.update(terminal={"restore": False}, relay=False, tls_port=0, tunnel_only=True,
               codex="/no/cli", claude="/no/cli")
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        app = server.make_app(cfg)
        config = uvicorn.Config(app, http=access.guarded_protocol(cfg), proxy_headers=False, log_level="error")
        print(listener.getsockname()[1], flush=True)
        uvicorn.Server(config).run(sockets=[listener])


@contextlib.contextmanager
def launch(name, cfg):
    argv = [native / "target/release/avs-loopback"] if name == "rust" else [sys.executable, __file__, "--python-host"]
    with subprocess.Popen(argv, env={"HOME": cfg["root"], "PATH": os.environ["PATH"]},
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
        try:
            child.stdin.write(json.dumps(cfg).encode() + b"\n")
            child.stdin.close()
            if not select.select([child.stdout], [], [], 10)[0]:
                raise TimeoutError("Listener startup timed out")
            yield int(child.stdout.readline()), child.pid
        finally:
            child.terminate()
            child.wait(timeout=5)


def measure(name, cfg, digest):
    with launch(name, cfg) as (port, pid):
        def rss(key):
            row = next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines() if line.startswith(key + ":"))
            return round(int(row.split()[1]) / 1024, 2)

        def get(path):
            with contextlib.closing(http.client.HTTPConnection("127.0.0.1", port, timeout=10)) as client:
                client.request("GET", path, headers={"Cookie": "avs=" + cfg["token"], "Connection": "close"})
                response = client.getresponse()
                if response.status != 200:
                    raise RuntimeError("Unexpected response status")
                if path.startswith("/api/files/"):
                    sha = hashlib.sha256()
                    while data := response.read(65536):
                        sha.update(data)
                    if sha.digest() != digest:
                        raise RuntimeError("Download mismatch")
                else:
                    return json.loads(response.read())

        if get("/api/ping") != {"avs": 1} or len(get("/api/state")["outbox"]) != 1:
            raise RuntimeError("Unexpected response")
        idle = rss("VmRSS")
        times = {}
        for path in ("/api/ping", "/api/state"):
            samples = []
            for _ in range(100):
                start = time.perf_counter()
                get(path)
                samples.append((time.perf_counter() - start) * 1000)
            times[path] = round(statistics.median(samples), 3)
        get("/api/files/outbox/burst.bin")
        print(name, "warm MiB", idle, "peak MiB", rss("VmHWM"), "median ms", times)


if __name__ == "__main__":
    if sys.argv[1:] == ["--python-host"]:
        python_host()
    else:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "inbox").mkdir()
            (root / "outbox").mkdir()
            sha = hashlib.sha256()
            with (root / "outbox/burst.bin").open("wb") as handle:
                for _ in range(32):
                    block = os.urandom(1 << 20)
                    sha.update(block)
                    handle.write(block)
            cfg = dict(root=tmp, token=secrets.token_urlsafe(24))
            for name in ("python", "rust"):
                measure(name, cfg, sha.digest())
