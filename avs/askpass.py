"""Sudo password requests from AVS terminal sessions, answered on the phone (code-app/docs/TERMINAL-DESIGN.md §6a).

How a request travels:
- Each session's PATH starts with avs/bin, whose `sudo` runs the real sudo with `-A` and SUDO_ASKPASS=hooks/avs_askpass.py.
  sudo only runs the helper when it needs a password, so cached authorization asks nothing.
- The helper connects to this server's private Unix socket (a 0700 folder, peer uid checked), sends {sid, prompt, command}
  and waits.
- The session sends {t: "sudo", id, ...} to its phones (again on every attach while it waits), and pushes a notification
  when no phone is watching.
- The phone answers once over direct pinned TLS or a paired encrypted channel through the relay (sudo_channel.py).
  Cancellation needs no password. The password goes from that message straight to the waiting helper: never
  into the pty, the ring, snapshots, logs or notifications.
- Cancel, expiry (5 min) or the helper going away (sudo interrupted) closes the request, and the phones get {t: "sudo-done"}.
"""
from __future__ import annotations

import asyncio
import contextlib
import json
import os
import secrets
import socket
import struct
import time
from pathlib import Path

EXPIRES = 300                                  # seconds; sudo's own passwd_timeout is 5 minutes too
HELPER = Path(__file__).resolve().parent.parent / "hooks" / "avs_askpass.py"
WRAPPERS = Path(__file__).resolve().parent / "bin"


def socket_path() -> Path:
    base = Path(os.environ.get("XDG_RUNTIME_DIR") or f"/tmp/avs-{os.getuid()}")
    return base / "avs" / f"askpass-{os.getpid()}.sock"     # one per AVS process (tests run beside the real one)


class Request:
    def __init__(self, sid: str, prompt: str, command: str):
        self.id = secrets.token_urlsafe(12)
        self.sid, self.prompt, self.command = sid, prompt, command
        self.created = time.time()
        self.answer: asyncio.Future = asyncio.get_running_loop().create_future()

    def message(self) -> dict:
        return {"t": "sudo", "id": self.id, "prompt": self.prompt, "command": self.command, "user": os.environ.get("USER", ""),
                "host": socket.gethostname(), "expires": int(self.created + EXPIRES)}


class Askpass:
    def __init__(self, host, cfg: dict):
        self.host, self.cfg = host, cfg
        self.path = socket_path()
        self.server: asyncio.AbstractServer | None = None

    def env(self, real_sudo: str | None) -> dict:
        """What a session needs for its sudo to ask the phone."""
        if not real_sudo or not self.server:
            return {}
        return {"PATH": f"{WRAPPERS}:{os.environ.get('PATH', '')}", "AVS_REAL_SUDO": real_sudo, "AVS_ASKPASS_SOCK": str(self.path),
                "AVS_ASKPASS_HELPER": str(HELPER)}

    async def start(self):
        if self.server:
            return
        d = self.path.parent
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)
        for old in d.glob("askpass-*.sock"):                   # left by an AVS that was killed
            with contextlib.suppress(ValueError, OSError):
                pid = int(old.stem.split("-")[1])
                if pid == os.getpid() or not Path(f"/proc/{pid}").exists():
                    old.unlink()
        self.server = await asyncio.start_unix_server(self._helper, path=str(self.path))
        os.chmod(self.path, 0o600)

    def close(self):
        if self.server:
            self.server.close()
            self.server = None
        with contextlib.suppress(FileNotFoundError):
            self.path.unlink()

    async def _helper(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter):
        req = None
        try:
            sock = writer.get_extra_info("socket")
            _pid, uid, _gid = struct.unpack("3i", sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, struct.calcsize("3i")))
            if uid != os.getuid():
                return
            line = await asyncio.wait_for(reader.readline(), 5)
            ask = json.loads(line or b"{}")
            s = self.host.get(str(ask.get("sid", "")))
            if not s or s.exit_code is not None:
                return
            req = Request(s.id, str(ask.get("prompt", ""))[:200], str(ask.get("command", ""))[:500])
            s.sudo[req.id] = req
            s.broadcast(req.message())
            if not s.clients:
                await asyncio.to_thread(self._notify)
            gone = asyncio.ensure_future(reader.read(1))      # EOF: sudo was interrupted, the helper is gone
            done, _ = await asyncio.wait({req.answer, gone}, timeout=max(1, req.created + EXPIRES - time.time()),
                                         return_when=asyncio.FIRST_COMPLETED)
            gone.cancel()
            if req.answer in done and req.answer.result() is not None:
                writer.write(json.dumps({"password": req.answer.result()}).encode() + b"\n")
            else:
                writer.write(b'{"cancel": true}\n')
            with contextlib.suppress(Exception):
                await writer.drain()
        except Exception:
            pass
        finally:
            if req:
                s = self.host.get(req.sid)
                if s:
                    s.sudo.pop(req.id, None)
                    s.broadcast({"t": "sudo-done", "id": req.id})
                if not req.answer.done():
                    req.answer.set_result(None)
            with contextlib.suppress(Exception):
                writer.close()

    def _notify(self):
        from . import core
        core.notify(self.cfg, "Sudo password needed", "A terminal on your PC is waiting for your password.")

    @staticmethod
    def answer(s, rid: str, password: str | None) -> str:
        """The phone's single reply to one live request of this session; "" when taken, else why not."""
        req = s.sudo.get(rid)
        if not req or req.answer.done():
            return "This request is no longer waiting."
        s.sudo.pop(rid, None)                  # single use: a duplicate or late reply finds nothing
        req.answer.set_result(password)
        return ""
