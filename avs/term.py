"""Terminal sessions for AVS Code: a pty on this PC, streamed to the phone, where libghostty-vt draws it.

One Session per terminal (a shell or `claude`). It keeps:
- a byte ring buffer: every byte the pty produced has an offset (bytes since the session started). A phone that drops
  comes back with "I have everything up to N" and gets exactly the bytes after N;
- resize marks in the same offset space. The phone resizes its terminal only when the stream says so, at the same offset
  the PC mirror did, so both run identical input and stay identical;
- a mirror: a libghostty-vt terminal (ctypes on libghostty-vt.so) fed the same bytes. It answers the program's queries
  (cursor position, device attributes, sizes) whether or not a phone is there, and its snapshot catches up a phone whose
  offset has left the ring (or that has nothing). Without the library the session still works, from the ring alone.

Wire format on /term-ws/{id} (see docs/TERMINAL-DESIGN.md §3):
- phone -> PC, text JSON: {"t":"hello","offset":N|-1,"cols","rows","cw","ch","build"}, {"t":"resize",...}, {"t":"ping"}
  phone -> PC, binary: keyboard/paste bytes for the pty, unchanged.
- PC -> phone, binary: 1 byte kind + 8 byte big-endian offset + payload:
    1 bytes   (offset = where the payload starts)
    2 snapshot(offset = the stream position it was taken at; payload = libghostty snapshot)
    3 resize  (offset = where it applies; payload = cols u16, rows u16, cell w u32, cell h u32)
  PC -> phone, text JSON: {"t":"welcome",...}, {"t":"exit","code"}, {"t":"pong"}, {"t":"title","title"}, {"t":"error","error"}
"""
from __future__ import annotations

import asyncio
import contextlib
import ctypes
import json
import os
import re
import secrets
import shlex
import shutil
import signal
import struct
import time
from pathlib import Path

from . import events, ptyio, registry, replay, stdio, termstate

RING_BYTES = 4 << 20
MAX_MARKS = 320                 # replay needs up to two frames per mark, plus image inserts
QUEUE_BYTES = 8 << 20           # room for a full ring replay, resize marks and live output
BATCH_SECONDS = 0.004           # coalesce pty reads this long, or up to BATCH_BYTES, before sending a frame
BATCH_BYTES = 16 << 10
SEND_LIMIT = 256 << 10          # largest bytes frame
IDLE_SECONDS = 8 * 3600         # no phone attached for this long: end the session
EXITED_KEEP = 600               # an ended session stays this long (its last screen still readable)
SCROLLBACK_LINES = 10000

BYTES, SNAPSHOT, RESIZE = 1, 2, 3


def _load_trim():
    try:
        fn = ctypes.CDLL(None).malloc_trim
    except (AttributeError, OSError):     # not glibc
        return None
    fn.argtypes, fn.restype = (ctypes.c_size_t,), ctypes.c_int
    return fn


_malloc_trim = _load_trim()


def release_memory():
    """Give freed heap pages back to the system. A closed terminal frees megabytes of history, but glibc keeps large
    freed blocks for reuse once its adaptive mmap threshold has risen, so without this the daemon stays at its peak."""
    if _malloc_trim:
        _malloc_trim(0)
IMAGE_TYPES = {".png", ".jpg", ".jpeg", ".gif", ".webp"}
IMAGE_MAX = 30 << 20
HOOK = Path(__file__).resolve().parent.parent / "hooks" / "term_hook.py"


def anchor_texts(name: str) -> str:
    """What the phone looks for to place an image Claude read (the newest line with any of these, newline-separated).
    Claude Code prints `Read(name)` while a read runs in some versions and folds finished reads into `Read N files`."""
    return "\n".join([f"{name})"] + ["Read 1 file"] + [f"Read {n} files" for n in range(2, 10)])


def image_size(path) -> tuple[int, int] | None:
    """Width and height from an image file's header (PNG, JPEG, GIF, WebP), without decoding it. `path` may also be an
    open binary file (io.BytesIO of an image's bytes)."""
    try:
        with (contextlib.nullcontext(path) if hasattr(path, "read") else open(path, "rb")) as f:
            head = f.read(64)
            if head[:8] == b"\x89PNG\r\n\x1a\n":
                return struct.unpack(">II", head[16:24])
            if head[:6] in (b"GIF87a", b"GIF89a"):
                return struct.unpack("<HH", head[6:10])
            if head[:4] == b"RIFF" and head[8:12] == b"WEBP":
                kind = head[12:16]
                if kind == b"VP8 ":
                    w, h = struct.unpack("<HH", head[26:30])
                    return w & 0x3FFF, h & 0x3FFF
                if kind == b"VP8L":
                    b = int.from_bytes(head[21:25], "little")
                    return (b & 0x3FFF) + 1, ((b >> 14) & 0x3FFF) + 1
                if kind == b"VP8X":
                    return int.from_bytes(head[24:27], "little") + 1, int.from_bytes(head[27:30], "little") + 1
            if head[:2] == b"\xff\xd8":
                f.seek(2)
                while True:
                    m = f.read(2)
                    if len(m) < 2 or m[0] != 0xFF:
                        return None
                    if m[1] in (0xD8, 0x01) or 0xD0 <= m[1] <= 0xD7:
                        continue
                    n = struct.unpack(">H", f.read(2))[0]
                    if 0xC0 <= m[1] <= 0xCF and m[1] not in (0xC4, 0xC8, 0xCC):
                        h, w = struct.unpack(">xHH", f.read(5))
                        return w, h
                    f.seek(n - 2, 1)
    except (OSError, struct.error):
        return None
    return None


# ---- libghostty-vt (the mirror) --------------------------------------------------------------------------------------------
class _Size(ctypes.Structure):
    _fields_ = [("rows", ctypes.c_uint16), ("columns", ctypes.c_uint16), ("cell_width", ctypes.c_uint32), ("cell_height", ctypes.c_uint32)]


_WRITE_PTY = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint8), ctypes.c_size_t)
_SIZE_FN = ctypes.CFUNCTYPE(ctypes.c_bool, ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(_Size))
OPT_USERDATA, OPT_WRITE_PTY, OPT_SIZE, OPT_SCROLLBACK_MAX_BYTES, OPT_SCROLLBACK_MAX_LINES = 1, 2, 7, 28, 29


def find_library(cfg: dict) -> str | None:
    """libghostty-vt.so for the PC: `ghostty_lib` in the config, else the AVS Code checkout's native/pc (tools/fetch-libghostty.sh)."""
    here = Path(__file__).resolve().parent.parent
    for p in (cfg.get("ghostty_lib"), here / "code-app/native/pc/libghostty-vt.so",
              Path.home() / ".local/share/avs/libghostty/pc/libghostty-vt.so"):
        if p and Path(p).expanduser().is_file():
            return str(Path(p).expanduser())
    return None


class Ghostty:
    """The few libghostty-vt calls the mirror needs."""
    _libs: dict[str, ctypes.CDLL] = {}

    def __init__(self, path: str):
        if path not in self._libs:
            lib = ctypes.CDLL(path)
            lib.ghostty_version.restype = ctypes.c_char_p
            lib.ghostty_terminal_new.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p), ctypes.c_uint16, ctypes.c_uint16]
            lib.ghostty_terminal_free.argtypes = [ctypes.c_void_p]
            lib.ghostty_terminal_vt_write.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_size_t]
            lib.ghostty_terminal_resize.argtypes = [ctypes.c_void_p, ctypes.c_uint16, ctypes.c_uint16, ctypes.c_uint32, ctypes.c_uint32]
            lib.ghostty_terminal_set.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p]
            lib.ghostty_snapshot_encode_alloc.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.POINTER(ctypes.c_uint8)),
                                                          ctypes.POINTER(ctypes.c_size_t)]
            lib.ghostty_free.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t]
            lib.ghostty_formatter_terminal_new.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p), ctypes.c_void_p]
            lib.ghostty_formatter_set.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_void_p]
            lib.ghostty_formatter_format_alloc.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.POINTER(ctypes.POINTER(ctypes.c_uint8)),
                                                           ctypes.POINTER(ctypes.c_size_t)]
            lib.ghostty_formatter_free.argtypes = [ctypes.c_void_p]
            self._libs[path] = lib
        self.lib = self._libs[path]
        self.version = self.lib.ghostty_version().decode()


class Mirror:
    """A libghostty-vt terminal fed every pty byte. Replies to the program's queries go back into the pty."""

    def __init__(self, g: Ghostty, cols: int, rows: int, reply):
        self.g, self.lib = g, g.lib
        self.size = (cols, rows, 0, 0)
        t = ctypes.c_void_p()
        if self.lib.ghostty_terminal_new(None, ctypes.byref(t), cols, rows) != 0:
            raise RuntimeError("ghostty_terminal_new failed")
        self.t = t
        # keep the callbacks alive as long as the terminal
        self._reply = _WRITE_PTY(lambda _t, _u, data, n: reply(ctypes.string_at(data, n)))
        self._size = _SIZE_FN(self._on_size)
        # Not ctypes.cast: its result shares the callback's _objects dict and stores the callback there, a cycle
        # that keeps the callback, its closure and the whole Session (with its replay history) alive until cyclic GC.
        self.lib.ghostty_terminal_set(t, OPT_WRITE_PTY, ctypes.c_void_p.from_buffer(self._reply))
        self.lib.ghostty_terminal_set(t, OPT_SIZE, ctypes.c_void_p.from_buffer(self._size))
        lines = ctypes.c_size_t(SCROLLBACK_LINES)
        unlimited = ctypes.c_size_t(2 ** 64 - 1)
        self.lib.ghostty_terminal_set(t, OPT_SCROLLBACK_MAX_LINES, ctypes.byref(lines))
        self.lib.ghostty_terminal_set(t, OPT_SCROLLBACK_MAX_BYTES, ctypes.byref(unlimited))

    def _on_size(self, _t, _u, out):
        cols, rows, cw, ch = self.size
        out.contents.columns, out.contents.rows, out.contents.cell_width, out.contents.cell_height = cols, rows, cw, ch
        return True

    def write(self, data: bytes):
        self.lib.ghostty_terminal_vt_write(self.t, data, len(data))

    def resize(self, cols: int, rows: int, cw: int, ch: int):
        self.size = (cols, rows, cw, ch)
        self.lib.ghostty_terminal_resize(self.t, cols, rows, cw, ch)

    def snapshot(self) -> bytes:
        ptr, n = ctypes.POINTER(ctypes.c_uint8)(), ctypes.c_size_t()
        if self.lib.ghostty_snapshot_encode_alloc(self.t, None, ctypes.byref(ptr), ctypes.byref(n)) != 0:
            raise RuntimeError("snapshot failed")
        try:
            return ctypes.string_at(ptr, n.value)
        finally:
            self.lib.ghostty_free(None, ptr, n.value)

    def write_history(self, out):
        """Everything on screen and in scrollback as VT text (styles kept, soft wraps joined so it re-wraps at any width):
        what a session is saved as, to be written into a new terminal after AVS restarts."""
        f = ctypes.c_void_p()
        if self.lib.ghostty_formatter_terminal_new(None, ctypes.byref(f), self.t) != 0:
            raise OSError("Terminal history formatting failed")
        try:
            vt, yes, none = ctypes.c_int(1), ctypes.c_bool(True), ctypes.c_uint32(0)
            self.lib.ghostty_formatter_set(f, 1, ctypes.byref(vt))         # EMIT: VT
            self.lib.ghostty_formatter_set(f, 2, ctypes.byref(yes))        # UNWRAP
            self.lib.ghostty_formatter_set(f, 5, ctypes.byref(none))       # EXTRAS: none (no old modes or cursor)
            ptr, n = ctypes.POINTER(ctypes.c_uint8)(), ctypes.c_size_t()
            if self.lib.ghostty_formatter_format_alloc(f, None, ctypes.byref(ptr), ctypes.byref(n)) != 0:
                raise OSError("Terminal history formatting failed")
            try:
                # The formatter owns the full VT image. Compress bounded slices
                # while its allocation is live, then release it immediately.
                if n.value:
                    address = ctypes.addressof(ptr.contents)
                    for offset in range(0, n.value, termstate.CHUNK):
                        out.write(ctypes.string_at(address + offset, min(termstate.CHUNK, n.value - offset)))
            finally:
                self.lib.ghostty_free(None, ptr, n.value)
        finally:
            self.lib.ghostty_formatter_free(f)

    def close(self):
        if self.t:
            self.lib.ghostty_terminal_free(self.t)
            self.t = None
            # ctypes callbacks retain bound methods and therefore the entire
            # session including its replay history until cyclic GC runs.
            self._reply = self._size = None


# ---- one terminal session ----------------------------------------------------------------------------------------------------
def frame(kind: int, offset: int, payload: bytes | memoryview = b"") -> bytes:
    return struct.pack(">BQ", kind, offset) + payload


class TerminalQueue(events.Subscription):
    """Binary frames start with kind 1..3. Control objects start with an opening brace."""

    def __init__(self):
        super().__init__(budget=QUEUE_BYTES)
        self.initial = None
        self.first = True
        self.overflow = False

    def close(self):
        self.initial = None
        super().close()

    def put_nowait(self, item):
        if self.closed.is_set():
            return
        if item is None:
            self.close()
            return
        # A full mirror snapshot can exceed the ordinary backlog budget.
        # Only the very first frame is eligible, before the sender starts.
        initial = self.first
        self.first = False
        if initial and isinstance(item, bytes) and item[0] == SNAPSHOT:
            self.initial = item
            return
        if not self.push(item if isinstance(item, bytes) else events.encode(item)):
            self.overflow = True

    async def get(self):
        if self.initial is not None:
            item, self.initial = self.initial, None
            return item
        item = await super().get()
        return json.loads(item) if item and item.startswith(b"{") else item


class Client:
    """One phone connection: what it has been sent so far, and its outgoing queue."""

    def __init__(self):
        self.sent = -1                       # stream offset the next bytes frame starts at; -1 until the hello
        self.queue = TerminalQueue()
        self.marks = 0                       # how many resize marks it has been given (index into Session.marks)


class Session:
    def __init__(self, sid: str, kind: str, argv: list[str], cwd: str, ghostty: Ghostty | None, env: dict | None = None,
                 cols: int = 80, rows: int = 24, cw: int = 0, ch: int = 0, history: bytes | Path = b"", base: int = 0):
        self.id, self.kind, self.argv, self.cwd = sid, kind, argv, cwd
        self.title = " ".join(Path(argv[0]).name.split()) if argv else kind
        self.created = time.time()
        self.ring = replay.Ring()
        self.start = base                    # offset of ring[0] (a restored session starts past its old end, see Host.restore)
        self.end = base                      # offset just after the last byte
        self.resume_id = ""                  # Claude Code's session id, to resume it after AVS restarts
        self.saved_at_end = -1               # self.end when last saved
        self.marks: list[tuple[int, tuple]] = []       # (offset, (cols, rows, cw, ch)) resize marks still in reach
        self.last_lost_mark = -1             # an offset at or before this needs a snapshot
        self.mark_base = 0                   # index of marks[0] since the session began
        self.inserts: dict[str, dict] = {}   # what the phone draws between rows (images Claude read), by id
        self.registry = None
        self.shared = False                  # the one shell every chat's header button opens (Host.shared)
        self.sudo: dict = {}                 # live sudo password requests (askpass.Request), by id
        self.size = (cols, rows, cw, ch)
        self.marks.append((base, self.size))
        self.clients: set[Client] = set()
        self.last_client = time.time()
        self.exit_code: int | None = None
        self.ended_at = 0.0
        self.writer = None
        self.mirror = Mirror(ghostty, cols, rows, self._reply) if ghostty else None
        if self.mirror:
            self.mirror.resize(*self.size)
        self.build = ghostty.version if ghostty else ""
        self._flush_at: asyncio.TimerHandle | None = None
        self._reaping = False
        self.loop = asyncio.get_running_loop()
        self.fd = -1
        e = dict(os.environ)
        for k in ("AVS_TOKEN", "CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT"):
            e.pop(k, None)
        e.update({"TERM": "xterm-256color", "COLORTERM": "truecolor", "TERM_PROGRAM": "avs-code", "AVS_TERM_SESSION": sid})
        e.update(env or {})
        try:
            if isinstance(history, Path):
                for block in termstate.history(history):
                    self._append(block)
            elif history:
                self._append(history)
            self.fd, self.proc = stdio.terminal(argv, cwd, e, self._dimensions(*self.size))
            self.writer = ptyio.Writer(self.fd)
            self.loop.add_reader(self.fd, self._readable)
        except BaseException:
            if hasattr(self, "proc"):
                self.close()
            else:
                if self.fd >= 0:
                    os.close(self.fd)
                if self.mirror:
                    self.mirror.close()
                if self._flush_at:
                    self._flush_at.cancel()
            raise

    # -- pty --------------------------------------------------------------------------------------------------------------------
    @staticmethod
    def _dimensions(cols, rows, cw, ch):
        return rows, cols, min(65535, cols * cw), min(65535, rows * ch)

    def _winsize(self, cols, rows, cw, ch):
        ptyio.resize(self.fd, self._dimensions(cols, rows, cw, ch))

    def _reply(self, data: bytes):
        if self.writer:
            self.writer.submit(data)

    def _readable(self):
        try:
            data = ptyio.read(self.fd)
        except BlockingIOError:
            return
        except OSError:
            data = b""
        if not data:
            self._ended()
            return
        self._append(data)

    def _append(self, data: bytes):
        retained = self.ring.append(data, RING_BYTES)
        self.end += len(data)
        if self.end - retained > self.start:
            self.start = self.end - retained
            while self.marks and self.marks[0][0] < self.start:
                self.marks.pop(0)
                self.mark_base += 1
        if self.mirror:
            self.mirror.write(data)
        if self.end - min((c.sent for c in self.clients if c.sent >= 0), default=self.end) >= BATCH_BYTES:
            self.flush()
        elif not self._flush_at:
            self._flush_at = self.loop.call_later(BATCH_SECONDS, self.flush)

    def _ended(self):
        self.writer.close()
        with contextlib.suppress(Exception):
            self.loop.remove_reader(self.fd)
        self.flush()
        self._reap()

    def _reap(self):
        if not self._reaping:
            self._reaping = True
            self.loop.create_task(self._reap_child())

    def broadcast(self, m: dict):
        for c in self.clients:
            c.queue.put_nowait(m)

    async def _reap_child(self):
        code = await self.proc.wait()
        self.exit_code = code
        self.ended_at = time.time()
        if self.registry:
            self.registry.update(self)
        for c in self.clients:
            c.queue.put_nowait({"t": "exit", "code": self.exit_code})

    def input(self, data: bytes):
        if self.exit_code is None and data and not self.writer.submit(data):
            self.broadcast({"t": "error", "error": "Terminal input unavailable."})

    def resize(self, cols: int, rows: int, cw: int, ch: int):
        cols, rows = max(2, min(int(cols), 1000)), max(1, min(int(rows), 500))
        cw, ch = max(0, min(int(cw), 1000)), max(0, min(int(ch), 1000))
        size = (cols, rows, cw, ch)
        if size == self.size:
            return
        self.flush()                         # bytes before the mark go out before it
        self.size = size
        self.marks.append((self.end, size))
        # Resizing a quiet shell produces no PTY bytes to age out old marks.
        if len(self.marks) > MAX_MARKS:
            self.last_lost_mark = self.marks.pop(0)[0]
            self.mark_base += 1
        if self.mirror:
            self.mirror.resize(*size)
        if self.exit_code is None:
            self._winsize(*size)             # the program gets SIGWINCH and redraws after the mark
        self.flush()

    # -- phones -----------------------------------------------------------------------------------------------------------------
    def flush(self):
        """Send every phone what it has not had yet: bytes and resize marks, in stream order."""
        if self._flush_at:
            self._flush_at.cancel()
            self._flush_at = None
        for c in list(self.clients):
            if c.sent < 0 or c.queue.closed.is_set():
                continue
            if c.sent < self.start:          # fell behind the ring (a very slow phone): catch it up from the mirror
                self._catch_up(c)
            while not c.queue.closed.is_set():
                nxt = self.mark_base + len(self.marks)
                index = max(0, c.marks - self.mark_base)
                pending = self.marks[index] if index < len(self.marks) else None
                stop = pending[0] if pending else self.end
                while c.sent < stop and not c.queue.closed.is_set():
                    n = min(stop - c.sent, SEND_LIMIT)
                    a = c.sent - self.start
                    c.queue.put_nowait(frame(BYTES, c.sent, self.ring.read(a, n)))
                    c.sent += n
                if not pending:
                    c.marks = nxt
                    break
                o, s = pending
                c.queue.put_nowait(frame(RESIZE, o, struct.pack(">HHII", *s)))
                c.marks = self.mark_base + index + 1

    def _position(self, c: Client, offset: int, build: str):
        """Where a phone starts: at `offset` if the ring still has it (replay), else at a mirror snapshot, else (no mirror or a
        different libghostty on the phone) from the oldest byte the ring has."""
        if self.last_lost_mark < offset and self.start <= offset <= self.end:
            c.sent = offset
            c.marks = self.mark_base + sum(1 for o, _ in self.marks if o < offset)   # marks at the offset again: resizing is idempotent
        elif self.mirror and build == self.build:
            c.queue.put_nowait(frame(SNAPSHOT, self.end, self.mirror.snapshot()))
            c.sent = self.end
            c.marks = self.mark_base + len(self.marks)
        elif self.start == 0 and self.last_lost_mark < 0:                # the ring holds the whole session, starting with its first size mark
            c.sent = 0
            c.marks = self.mark_base
        else:
            if build != self.build:
                c.queue.put_nowait({"t": "error", "error": "The phone's terminal library differs from the PC's; showing recent output only. Update AVS Code or the PC."})
            c.queue.put_nowait(frame(RESIZE, self.start, struct.pack(">HHII", *self.size)))
            c.sent = self.start
            c.marks = self.mark_base + len(self.marks)

    def _catch_up(self, c: Client):
        self._position(c, -1, self.build)

    def attach(self, c: Client, offset: int, build: str):
        """The hello. Runs without awaiting, so no pty bytes can land between the snapshot (or replay point) and the live stream."""
        self.flush()
        self.clients.add(c)
        self.last_client = time.time()
        if self.registry:
            self.registry.update(self)
        self._position(c, offset, build)
        self.flush()
        for ins in self.inserts.values():     # the phone keeps those it already has (by id)
            c.queue.put_nowait(ins)
        for req in self.sudo.values():        # still waiting for a password: ask again (an empty field)
            c.queue.put_nowait(req.message())
        if self.exit_code is not None:
            c.queue.put_nowait({"t": "exit", "code": self.exit_code})

    def event(self, tool: str, inp: dict, cwd: str) -> dict | None:
        """A tool call Claude Code just finished (hooks/term_hook.py). An image it read becomes an insert: the phone finds the
        tool's line in its own terminal (both run the same bytes) and draws the image under it, sized before it loads."""
        if tool != "Read" or not isinstance(inp.get("file_path"), str):
            return None
        path = Path(inp["file_path"]).expanduser()
        if not path.is_absolute():
            path = Path(cwd or self.cwd) / path
        if path.suffix.lower() not in IMAGE_TYPES or not path.is_file() or path.stat().st_size > IMAGE_MAX:
            return None
        size = image_size(path)
        if not size or min(size) <= 0:
            return None
        iid = secrets.token_hex(5)
        ins = {"t": "insert", "id": iid, "kind": "image", "at": self.end, "needle": anchor_texts(path.name), "after": 0,
               "w": size[0], "h": size[1], "name": path.name, "path": str(path)}
        self.inserts[iid] = ins
        while len(self.inserts) > 200:
            self.inserts.pop(next(iter(self.inserts)))
        self.flush()                          # the tool's lines go out before the insert that anchors on them
        for c in self.clients:
            c.queue.put_nowait(ins)
        return ins

    def detach(self, c: Client):
        self.clients.discard(c)
        c.queue.close()
        self.last_client = time.time()
        if self.registry:
            self.registry.update(self)

    def info(self) -> dict:
        return {"id": self.id, "kind": self.kind, "title": self.title, "cwd": self.cwd, "created": int(self.created),
                "running": self.exit_code is None, "exit": self.exit_code, "attached": len(self.clients), "inserts": len(self.inserts),
                "shared": self.shared, "sudo": len(self.sudo), "restored": bool(getattr(self, "restored", False)),
                "cols": self.size[0], "rows": self.size[1]}

    def kill(self):
        """Hang up, as closing a terminal window does; programs that ignore that (Claude Code does) get SIGTERM after 3 s
        and SIGKILL after 6 s."""
        if self.exit_code is not None or self.proc.poll() is not None:
            return
        # Delayed escalation needs the process only. Avoid keeping a closed
        # session and its entire replay buffer alive for six more seconds.
        proc = self.proc

        def send(sig):
            if proc.poll() is None:
                with contextlib.suppress(ProcessLookupError, PermissionError):
                    os.killpg(proc.pid, sig)

        send(signal.SIGHUP)
        self.loop.call_later(3, send, signal.SIGTERM)
        self.loop.call_later(6, send, signal.SIGKILL)

    def close(self):
        if self.fd < 0:
            return
        if self._flush_at:
            self._flush_at.cancel()
            self._flush_at = None
        if self.writer:
            self.writer.close()
        self.kill()
        self._reap()                          # the reader goes now, so it never sees the end: collect the exit here
        with contextlib.suppress(Exception):
            self.loop.remove_reader(self.fd)
        with contextlib.suppress(OSError):
            os.close(self.fd)
        self.fd = -1
        if self.mirror:
            self.mirror.close()
            self.mirror = None


# ---- all sessions ------------------------------------------------------------------------------------------------------------
class Host:
    KINDS = ("claude", "codex", "shell")

    def __init__(self, cfg: dict):
        self.cfg = cfg
        self.sessions: dict[str, Session] = {}
        self.registry = registry.Registry()
        lib = find_library(cfg)
        self.ghostty = Ghostty(lib) if lib else None
        self._reaper: asyncio.Task | None = None
        from .askpass import Askpass
        self.askpass = Askpass(self, cfg)
        self.real_sudo = shutil.which("sudo")

    def build(self) -> str:
        return self.ghostty.version if self.ghostty else ""

    def allowed_kinds(self) -> list[str]:
        t = self.cfg.get("terminal") or {}
        return [k for k in self.KINDS if t.get(k, True)]

    def argv_for(self, kind: str) -> list[str]:
        if kind == "claude":
            binary = shutil.which(self.cfg.get("claude") or "claude")
            if not binary:
                raise ValueError("Claude Code (claude) is not installed on the PC")
            run = [{"type": "command", "command": f"{shutil.which('python3') or 'python3'} {HOOK}", "timeout": 5}]
            # Read: images to draw inline; SessionStart: the conversation's id (it changes on /clear), to resume it later
            hook = {"hooks": {"PostToolUse": [{"matcher": "Read", "hooks": run}], "SessionStart": [{"hooks": run}]}}
            return [binary, "--settings", __import__("json").dumps(hook)]
        if kind == "codex":
            binary = shutil.which(self.cfg.get("codex") or "codex")
            if not binary:
                raise ValueError("Codex (codex) is not installed on the PC")
            return [binary, "--no-alt-screen"]         # inline, like Claude Code: finished output goes to scrollback
        t = self.cfg.get("terminal") or {}
        if t.get("shell"):                    # a launch command of the person's own, e.g. ["fish", "-l", "--private"]
            return [str(a) for a in t["shell"]] if isinstance(t["shell"], list) else shlex.split(str(t["shell"]))
        shell = os.environ.get("SHELL") or shutil.which("bash") or "/bin/sh"
        argv = [shell, "-l"]
        if not t.get("greeting", False) and Path(shell).name == "fish":
            # No welcome message (CachyOS's fish greeting is fastfetch: a screen of colour on a phone). Other shells can
            # check AVS_TERM_QUIET=1 in their own config. "greeting": true in the AVS config's terminal section keeps it.
            argv += ["-C", "function fish_greeting; end"]
        return argv

    def create(self, kind: str, cwd: str = "", cols: int = 80, rows: int = 24, cw: int = 0, ch: int = 0,
               restore: dict | None = None) -> Session:
        if kind not in self.allowed_kinds():
            raise ValueError(f"{kind} sessions are switched off in the AVS config")
        if self.registry.running(self.sessions) >= int((self.cfg.get("terminal") or {}).get("max", 8)):
            raise ValueError("Too many terminal sessions are running")
        d = Path(cwd).expanduser() if cwd else Path(self.cfg.get("claude_directory") or Path.home())
        if not d.is_dir():
            raise ValueError(f"No such folder: {d}")
        r = restore or {}
        sid = r.get("id") or secrets.token_hex(6)
        if not re.fullmatch("[0-9a-f]{12}", sid):    # the native registry keys sessions by this 48-bit value
            raise ValueError("Invalid terminal session ID")
        if sid in self.sessions:
            raise ValueError("Terminal session already exists")
        quiet = {} if (self.cfg.get("terminal") or {}).get("greeting", False) else {"AVS_TERM_QUIET": "1"}
        quiet.update(self.askpass.env(self.real_sudo))   # sudo asks the phone (askpass.py); needs askpass.start() first
        argv = self.argv_for(kind)
        resume_id = ""
        if kind == "claude":
            # a session id of our own, so the conversation can be resumed after AVS restarts (--resume once it exists)
            resume_id = r.get("resume_id") or str(__import__("uuid").uuid4())
            from . import claudecode
            argv = argv + (["--resume", resume_id] if r.get("resume_id") and claudecode.transcript(resume_id) else ["--session-id", resume_id])
        s = Session(sid, kind, argv, str(d), self.ghostty, env=quiet, cols=max(2, min(cols, 1000)), rows=max(1, min(rows, 500)),
                    cw=max(0, min(cw, 1000)), ch=max(0, min(ch, 1000)), history=r.get("history", b""), base=int(r.get("base", 0)))
        s.resume_id = resume_id
        if r.get("history") is not None and "base" in r:
            s.restored = True
            s.shared = bool(r.get("shared"))
            s.created = float(r.get("created", s.created))
        self.sessions[sid] = s
        s.registry = self.registry
        self.registry.update(s)
        if not self._reaper:
            self._reaper = asyncio.get_running_loop().create_task(self._reap())
        return s

    @staticmethod
    def askpass_answer(s: "Session", rid: str, password: str | None) -> str:
        from .askpass import Askpass
        return Askpass.answer(s, rid, password)

    def shared(self, cols: int = 80, rows: int = 24, cw: int = 0, ch: int = 0) -> Session:
        """The person's shared shell: one shell in the home folder that the terminal button in every chat's header opens,
        so whatever is running there is still there from the next chat. Started on first use and again after it ends."""
        s = self.registry.shared(self.sessions)
        if s is not None:
            return s
        s = self.create("shell", str(Path.home()), cols, rows, cw, ch)
        s.shared = True
        self.registry.update(s)
        return s

    def get(self, sid: str) -> Session | None:
        return self.sessions.get(sid)

    def remove(self, sid: str):
        s = self.sessions.pop(sid, None)
        if s:
            # A late exit or disconnect must not update a replacement with the same ID.
            s.registry = None
            self.registry.remove(s)
        self.forget(sid)
        if s:
            for c in s.clients:
                c.queue.put_nowait(None)
            s.close()
            # Drop the last local reference first, so the session's history is freed before the trim. Phones still
            # attached keep it until their senders end; the next removal trims what they leave.
            s = None
            release_memory()

    def listing(self) -> list[dict]:
        return sorted((s.info() for s in self.sessions.values()), key=lambda i: -i["created"])

    async def _reap(self):
        while True:
            await asyncio.sleep(20)
            self.save_all()                   # what changed since the last pass, for a restart (or a crash)
            self._expire(time.time())

    def _expire(self, now):
        for sid in self.registry.due(self.sessions, now, IDLE_SECONDS, EXITED_KEEP):
            self.remove(sid)

    def _stop_reaper(self):
        if self._reaper:
            self._reaper.cancel()
            self._reaper = None

    def close(self):
        self._stop_reaper()
        for sid in list(self.sessions):
            self.remove(sid)
        self.askpass.close()

    # -- surviving an AVS restart (no tmux): each running session is saved as compressed VT text --------------------------
    # On a restart the programs end with AVS, but each session comes back with its id, size and everything it showed
    # (written into a fresh terminal), followed by the program again: Claude Code resumes its conversation
    # (--resume), a shell starts in the folder it was in, Codex starts anew. Phones reconnect to the same id and get a
    # snapshot, because a restored session's offsets start past the old ones.
    def state_dir(self) -> Path:
        from . import core
        return Path(self.cfg.get("terminal_state") or core.CONFIG.parent / "terms")

    def save(self, s: Session, force: bool = False):
        if s.exit_code is not None or not s.mirror or (s.end == s.saved_at_end and not force):
            return
        d = self.state_dir()
        d.mkdir(parents=True, exist_ok=True)
        os.chmod(d, 0o700)                     # a terminal's contents are private
        cwd = s.cwd
        if s.kind == "shell":
            with contextlib.suppress(OSError):
                cwd = os.readlink(f"/proc/{s.proc.pid}/cwd")
        meta = {"id": s.id, "kind": s.kind, "cwd": cwd, "shared": s.shared, "resume_id": s.resume_id, "size": list(s.size),
                "created": s.created, "end": s.end, "saved": time.time()}
        termstate.save(d, meta, s.mirror.write_history)
        s.saved_at_end = s.end

    def save_all(self, force: bool = False, stopping: bool = False):
        for s in list(self.sessions.values()):
            if s.exit_code is not None:
                # its program ended: nothing to bring back. Not while AVS stops: systemd ends the whole service's
                # processes (shells too) at the same time, and those must come back
                if not stopping:
                    self.forget(s.id)
                continue
            try:
                self.save(s, force)
            except Exception as e:            # never in the way of AVS; say why, once per pass
                print(f"avs: could not save terminal session {s.id}: {e!r}", flush=True)

    def forget(self, sid: str):
        for ext in (".json", ".vt.gz"):
            with contextlib.suppress(OSError):
                (self.state_dir() / f"{sid}{ext}").unlink()

    def shutdown(self):
        """AVS is stopping: save every running session, then end them (their programs would end with AVS anyway)."""
        self._stop_reaper()
        self.save_all(force=True, stopping=True)
        for s in list(self.sessions.values()):
            s.registry = None
            self.registry.remove(s)
            for c in s.clients:
                c.queue.put_nowait(None)
            s.close()
        self.sessions.clear()
        self.askpass.close()

    def restore(self) -> int:
        """Brings back the sessions saved before AVS last stopped. Returns how many."""
        d = self.state_dir()
        n = 0
        for f in sorted(d.glob("*.json")) if d.is_dir() else []:
            try:
                meta = json.loads(f.read_text())
                if meta["id"] in self.sessions or meta["kind"] not in self.allowed_kinds():
                    continue
                if meta["id"] != f.stem:
                    raise ValueError("Terminal checkpoint ID mismatch")
                hist = d / f"{f.stem}.vt.gz"
                cols, rows, cw, ch = (list(meta.get("size") or []) + [80, 24, 0, 0])[:4]
                cwd = meta.get("cwd") or ""
                if not Path(cwd).is_dir():
                    cwd = ""
                self.create(meta["kind"], cwd, cols, rows, cw, ch, restore={
                    "id": meta["id"], "resume_id": meta.get("resume_id", ""), "shared": meta.get("shared"), "created": meta.get("created"),
                    "history": hist, "base": int(meta.get("end", 0)) + (1 << 20)})
                n += 1
            except Exception as e:
                print(f"avs: could not restore terminal session from {f.name}: {e!r}", flush=True)
                continue
        return n
