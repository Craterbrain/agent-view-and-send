"""Exercise the real AVS daemon entry point on private loopback ports with synthetic data."""
import argparse
import asyncio
import contextlib
import hashlib
import json
import os
from pathlib import Path
import secrets
import select
import signal
import ssl
import statistics
import struct
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
SID = "12345678-1234-1234-1234-123456789abc"
COUNT = 8
BLOCK = b"\x1b[0m" * 4096
REPEATS = 384
PROGRAM = r"""
import os, tty
tty.setraw(0)
os.write(1, b'READY')
if os.read(0,1) == b'x':
    block = b'\x1b[0m' * 4096
    for _ in range(384):
        pending = block
        while pending:
            pending = pending[os.write(1,pending):]
    os.write(1, b'DONE')
os.read(0, 1)
"""


def daemon():
    if os.environ.get("AVS_REPLAY_CHILD") != "1" or os.environ.get("AVS_CONFIG") != str(Path.cwd() / "config.json"):
        raise RuntimeError("Use the benchmark parent to create a temporary configuration")
    import uvicorn
    from avs import core, server, term   # the native library loads on import, or AVS fails
    if not term.find_library({}):
        raise RuntimeError("Build the PC Ghostty library first")
    if core.load_config()["relay"]:
        raise RuntimeError("Replay requires relay disabled")

    class LocalServer(uvicorn.Server):
        # Keep both real listeners, protocol guards, TLS, lifespan and sweep
        # thread. Only override the bind addresses and report assigned ports.
        def __init__(self, config):
            config.host, config.port = "127.0.0.1", 0
            super().__init__(config)

        async def startup(self, sockets=None):
            await super().startup(sockets)
            address, port = self.servers[0].sockets[0].getsockname()
            if address != "127.0.0.1":
                raise RuntimeError("Unexpected bind address")
            print(json.dumps(["https" if self.config.is_ssl else "http", port]), flush=True)

    uvicorn.Server = LocalServer
    server.main()


def prepare(home):
    token = secrets.token_urlsafe(32)
    config = dict(token=token, topic="unused", relay=False, allow=["127.0.0.1/32"],
                  root=str(home / "boxes"), codex="/no/cli", claude=sys.executable,
                  terminal={"shell":[sys.executable, "-c", PROGRAM], "max":COUNT},
                  terminal_state=str(home / "terms"))
    (home / "config.json").write_text(json.dumps(config))
    project = home / ".claude/projects/fixture"
    project.mkdir(parents=True)
    with (project / (SID + ".jsonl")).open("w") as out:
        for i in range(1024):
            print(json.dumps({"type":"progress", "text":"x" * 32768}), file=out)
            print(json.dumps({"type":"assistant", "message":{"content":f"message {i}"}}), file=out)
    return token


@contextlib.contextmanager
def launch(home, mode):
    env = dict(AVS_REPLAY_CHILD="1", HOME=str(home), PATH=os.environ["PATH"], XDG_RUNTIME_DIR=str(home),
               AVS_CONFIG=str(home / "config.json"))
    with subprocess.Popen([sys.executable, __file__, "--daemon"], cwd=home, env=env,
                          stdout=subprocess.PIPE, bufsize=0, start_new_session=True) as proc:
        try:
            ports = {}
            for _ in range(2):
                if not select.select([proc.stdout], [], [], 15)[0]:
                    raise TimeoutError("Daemon startup")
                name, port = json.loads(proc.stdout.readline())
                ports[name] = port
            yield proc.pid, ports
        finally:
            if proc.poll() is None:
                proc.send_signal(signal.SIGTERM)
                try:
                    proc.wait(10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise


def rss(pid, key="VmRSS"):
    row = next(line for line in Path(f"/proc/{pid}/status").read_text().splitlines() if line.startswith(key + ":"))
    return int(row.split()[1]) / 1024


async def receive(ws, offset, length):
    digest = hashlib.sha256()
    end = offset + length
    while offset < end:
        frame = await asyncio.wait_for(ws.recv(), 10)
        if isinstance(frame, str):
            if json.loads(frame)["t"] != "welcome":
                raise RuntimeError("Unexpected terminal control frame")
            continue
        kind, start = struct.unpack(">BQ", frame[:9])
        if kind == 3:
            continue
        if kind != 1 or start != offset:
            raise RuntimeError("Unexpected replay offset or frame")
        digest.update(frame[9:])
        offset += len(frame) - 9
    if offset != end:
        raise RuntimeError("Extra terminal output")
    return digest.digest()


async def measure(mode):
    import httpx
    from websockets.asyncio.client import connect
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        token = prepare(home)
        with launch(home, mode) as (pid, ports):
            ctx = ssl.create_default_context(cafile=str(home / "tls/cert.pem"))
            ctx.check_hostname = False
            base = f"127.0.0.1:{ports['https']}"
            headers = {"Cookie":"avs=" + token}
            def attach(sid):
                return connect(f"wss://{base}/term-ws/{sid}", ssl=ctx, additional_headers=headers,
                               max_size=32 << 20, open_timeout=5, proxy=None)

            with httpx.Client(base_url="https://" + base, verify=ctx, headers=headers,
                              trust_env=False, timeout=15) as client:
                client.get(f"http://127.0.0.1:{ports['http']}/api/ping").raise_for_status()
                client.get("/api/term").raise_for_status()
                result = {"idle":rss(pid)}
                items = client.get("/api/cc/items/" + SID).raise_for_status().json()
                if items["last"] != 2048 or [v["text"] for v in items["items"]] != [f"message {i}" for i in range(1024)]:
                    raise RuntimeError("Transcript mismatch")
                result["chat"] = rss(pid)
                ids = []
                expected = hashlib.sha256(BLOCK * REPEATS + b"DONE").digest()
                length = len(BLOCK) * REPEATS + 4
                for i in range(COUNT):
                    path = "/api/term/shared" if i == 0 else "/api/term/new"
                    sid = client.post(path, json={"kind":"shell"}).raise_for_status().json()["id"]
                    ids.append(sid)
                    async with attach(sid) as ws:
                        await ws.send(json.dumps({"t":"hello","offset":0}))
                        if await receive(ws, 0, 5) != hashlib.sha256(b"READY").digest():
                            raise RuntimeError("Terminal not ready")
                        await ws.send(b"x")
                        if await receive(ws, 5, length) != expected:
                            raise RuntimeError("PTY output mismatch")
                if client.post("/api/term/shared", json={}).json()["id"] != ids[0]:
                    raise RuntimeError("Shared terminal changed")
                result["loaded"] = rss(pid)
                children = Path(f"/proc/{pid}/task/{pid}/children").read_text().split()
                if len(children) != COUNT:
                    raise RuntimeError("Unexpected child count")
                result["children_rss_sum"] = sum(rss(child) for child in children)
                for sid in ids:
                    async with attach(sid) as ws:
                        offset = length + 5 - 4100
                        await ws.send(json.dumps({"t":"hello","offset":offset}))
                        if await receive(ws, offset, 4100) != hashlib.sha256(BLOCK[-4096:] + b"DONE").digest():
                            raise RuntimeError("Reconnect mismatch")
                result["reconnected"] = rss(pid)
                for sid in ids:
                    client.post(f"/api/term/{sid}/close", json={}).raise_for_status()
                if client.get("/api/term").json()["sessions"]:
                    raise RuntimeError("Sessions leaked")
                time.sleep(.4)
                result["closed"] = rss(pid)
                result["peak"] = rss(pid, "VmHWM")
                return {k:round(v, 2) for k,v in result.items()}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--daemon", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--runs", type=int, default=3)
    args = parser.parse_args()
    if args.daemon:
        daemon()
    else:
        samples = {"avs": []}
        for i in range(args.runs):
            for mode in (reversed(samples) if i % 2 else samples):
                sample = asyncio.run(measure(mode))
                samples[mode].append(sample)
                print(mode, sample, flush=True)
        for mode, rows in samples.items():
            print(mode, "median MiB", {k:statistics.median(row[k] for row in rows) for k in rows[0]})
