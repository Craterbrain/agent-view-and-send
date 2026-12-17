"""Claude Code on this PC, for the AVS Code app (a separate, native Android app that pairs with AVS).

Each open chat is one `claude` process in stream-json mode (--input-format/--output-format stream-json), started with
--permission-prompt-tool stdio so that whatever Claude Code would ask a person comes to us as a control request. The
permission mode defaults to "auto": Claude Code's own safeguards decide what they can, and only what they would ask a
person (an action they could not clear, a question from Claude) reaches the phone, as an "ask" held until answered.

History is read from Claude Code's own transcripts (~/.claude/projects/*/<session>.jsonl, append-only). Every displayable
entry is keyed by its line number, so the phone keeps what it has and asks only for lines after the last one it holds
(items(after=N)); while a chat runs, new lines are pushed as they are written, plus text deltas for the reply in progress.
"""
import asyncio
import contextlib
import json
import os
import re
import time
import uuid
from pathlib import Path

from . import chat, events, stdio

PROJECTS = Path.home() / ".claude" / "projects"
MODES = ("auto", "default", "acceptEdits", "plan", "bypassPermissions")
DEFAULT_MODE = "bypassPermissions"   # the user's choice (2026-12-09); questions from Claude still reach the phone
MODELS = [["", "Default"], ["opus", "Opus"], ["sonnet", "Sonnet"], ["haiku", "Haiku"], ["fable", "Fable"]]
EFFORTS = ("", "low", "medium", "high", "xhigh", "max")
TEXT_MAX = 20000          # one message's text
RESULT_MAX = 4000         # a tool's output, as shown on the phone
INPUT_MAX = 3000          # a tool call's input
# A chat's Claude Code keeps running while idle (0 = never stopped for being idle): stopping it ended whatever it had
# running in the background (commands, waits, scheduled check-ins), and resuming reloads the whole history, which costs
# usage. It runs until the chat is stopped or AVS restarts.
IDLE = 0
SID = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")


def clip(s, n):
    s = s if isinstance(s, str) else json.dumps(s, ensure_ascii=False)
    return s if len(s) <= n else s[:n] + f"\n… ({len(s) - n} more characters)"


# ---- transcripts ---------------------------------------------------------------------------------------------------------

def transcript(sid: str) -> Path | None:
    if not SID.match(sid or ""):
        return None
    for p in PROJECTS.glob(f"*/{sid}.jsonl"):
        return p
    return None


def _recent_records(path: Path):
    """Read newest first. A transcript can be hundreds of MB, including large single lines."""
    with path.open("rb") as f:
        pos = f.seek(0, os.SEEK_END)
        end = pos
        while pos:
            size = min(pos, 65536)
            pos -= size
            f.seek(pos)
            block = f.read(size)
            if len(block) != size:
                raise OSError("Transcript changed during compaction check")
            stop = size
            while (offset := block.rfind(b"\n", 0, stop)) >= 0:
                start = pos + offset + 1
                if end <= pos + size:
                    raw = block[offset + 1:end - pos]
                else:
                    # Read a large record once at its final size, without retaining chunks.
                    f.seek(start)
                    raw = f.read(end - start)
                    if len(raw) != end - start:
                        raise OSError("Transcript changed during compaction check")
                if raw.strip():
                    yield raw
                del raw
                end, stop = start - 1, offset
        if end:
            f.seek(0)
            raw = f.read(end)
            if len(raw) != end:
                raise OSError("Transcript changed during compaction check")
            if raw.strip():
                yield raw


def _session_action(record):
    if record.get("isSidechain"):
        return chat.IGNORE, None
    kind = record.get("type")
    if kind == "system" and record.get("subtype") == "compact_boundary":
        return chat.BOUNDARY, record.get("uuid")
    if kind == "attachment" and (record.get("attachment") or {}).get("type") == "queued_command":
        return chat.ACTIVITY, None
    if kind == "assistant":
        return chat.ACTIVITY, None
    if kind != "user":
        return chat.IGNORE, None
    content = (record.get("message") or {}).get("content")
    if record.get("isCompactSummary") and content:
        return chat.SUMMARY, None
    # Manual compaction echoes its command and output after writing the summary.
    if record.get("isMeta") or (isinstance(content, str) and content.startswith(
            ("<command-name>/compact</command-name>", "<local-command-stdout>Compacted"))):
        return chat.IGNORE, None
    return chat.ACTIVITY, None


def compacted_boundary(sid: str) -> str | None:
    """Latest completed summary, only while no subsequent conversation activity is present."""
    path = transcript(sid)
    if not path:
        return None
    summary = False
    for raw in _recent_records(path):
        action, marker = chat.session_record(raw, _session_action)
        del raw
        if action == chat.BOUNDARY:
            return marker if summary else None
        if action == chat.ACTIVITY:
            return None
        if action == chat.SUMMARY:
            summary = True
    return None


def items_of(n: int, m: dict) -> list[dict]:
    """The displayable parts of transcript line n."""
    t = m.get("type")
    if t == "system" and m.get("subtype") == "compact_boundary":
        return [{"line": n, "kind": "note", "text": "Conversation compacted"}]
    if t == "attachment" and not m.get("isSidechain"):
        # a message the person sent while Claude was working: Claude Code queues it and records it as an attachment,
        # not as a user line, so it needs its own item to show in the chat
        a = m.get("attachment") or {}
        if a.get("type") != "queued_command" or a.get("commandMode") != "prompt":
            return []
        prompt = a.get("prompt")
        blocks = [{"type": "text", "text": prompt}] if isinstance(prompt, str) else prompt if isinstance(prompt, list) else []
        out = []
        for bi, b in enumerate(blocks):
            if not isinstance(b, dict):
                continue
            if b.get("type") == "text" and b.get("text", "").strip() and not b["text"].lstrip().startswith("<"):
                out.append({"line": n, "kind": "user", "text": clip(b["text"], TEXT_MAX), "ts": a.get("timestamp") or m.get("timestamp", ""),
                            "queued": True})
            elif b.get("type") == "image":
                out.append({"line": n, "kind": "image", "b": bi, "queued": True, "text": "[image]", **_dims(b)})
        for i, it in enumerate(out):
            it["i"] = i
        return out
    if t not in ("user", "assistant") or m.get("isSidechain") or m.get("isMeta"):
        return []
    content = (m.get("message") or {}).get("content")
    ts = m.get("timestamp", "")
    out = []
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    for bi, b in enumerate(content or []):
        k = b.get("type")
        if t == "user" and k == "text":
            text = b.get("text", "")
            if text.startswith(("<local-command-caveat>", "<system-reminder>")):
                continue
            if text.startswith("<command-name>"):
                name = re.search(r"<command-name>(.*?)</command-name>", text)
                args = re.search(r"<command-args>(.*?)</command-args>", text, re.S)
                text = (name.group(1) if name else "") + (" " + args.group(1).strip() if args and args.group(1).strip() else "")
            elif text.startswith("<local-command-stdout>"):
                out.append({"line": n, "kind": "note", "text": clip(re.sub(r"</?local-command-stdout>", "", text).strip(), 2000)})
                continue
            out.append({"line": n, "kind": "user", "text": clip(text, TEXT_MAX), "ts": ts})
        elif t == "user" and k == "image":
            # a photo in the prompt: the phone shows it small, fetched by place (image_of), never inlined here
            out.append({"line": n, "kind": "image", "b": bi, "text": "[image]", "ts": ts, **_dims(b)})
        elif t == "user" and k == "tool_result":
            c = b.get("content")
            images = []
            if isinstance(c, list):
                images = [[bi, si, d.get("w", 0), d.get("h", 0)] for si, x in enumerate(c)       # an image Read
                          if isinstance(x, dict) and x.get("type") == "image" for d in [_dims(x)]]
                c = "\n".join(x.get("text", "[image]" if x.get("type") == "image" else "") for x in c)
            r = {"line": n, "kind": "result", "id": b.get("tool_use_id"), "text": clip(c or "", RESULT_MAX), "error": bool(b.get("is_error"))}
            if images:
                r["images"] = images
            out.append(r)
        elif t == "assistant" and k == "text" and b.get("text", "").strip():
            out.append({"line": n, "kind": "text", "text": clip(b["text"], TEXT_MAX), "ts": ts})
        elif t == "assistant" and k == "thinking" and b.get("thinking", "").strip():
            out.append({"line": n, "kind": "thinking", "text": clip(b["thinking"], TEXT_MAX)})
        elif t == "assistant" and k == "tool_use":
            out.append({"line": n, "kind": "tool", "id": b.get("id"), "name": b.get("name", ""),
                        "input": clip(b.get("input") or {}, INPUT_MAX)})
    for i, it in enumerate(out):
        it["i"] = i
    return out


def _dims(block: dict) -> dict:
    """{w, h} of an image block (from its header), so the phone sizes the thumbnail before it loads; {} if unknown."""
    import base64
    import io
    from .term import image_size
    try:
        src = block.get("source") or {}
        size = image_size(io.BytesIO(base64.b64decode(src.get("data", "")))) if src.get("type") == "base64" else None
    except (ValueError, TypeError):
        size = None
    return {"w": size[0], "h": size[1]} if size and min(size) > 0 else {}


def image_of(sid: str, line: int, block: int, sub: int = -1) -> tuple[bytes, str] | None:
    """The bytes and type of an image in a transcript: content block `block` of line `line`, or item `sub` inside that
    block when it is a tool result (an image Claude read)."""
    import base64
    p = transcript(sid)
    if not p or line < 0:
        return None
    with p.open("rb") as f:
        for i, raw in enumerate(f):
            if i < line:
                continue
            try:
                m = json.loads(raw)
                content = (m.get("message") or {}).get("content")
                if m.get("type") == "attachment":
                    content = (m.get("attachment") or {}).get("prompt")
                b = content[block]
                if sub >= 0:
                    b = b["content"][sub]
                src = b["source"] if b.get("type") == "image" else None
                if src and src.get("type") == "base64":
                    return base64.b64decode(src["data"]), src.get("media_type") or "image/png"
            except (ValueError, KeyError, IndexError, TypeError, AttributeError):
                pass
            return None
    return None


COMMANDS_FILE = Path.home() / ".cache" / "avs" / "claude-commands.json"


def _load_commands() -> list[str]:
    try:
        v = json.loads(COMMANDS_FILE.read_text())
        return [c for c in v if isinstance(c, str)] if isinstance(v, list) else []
    except (OSError, ValueError):
        return []


def _save_commands(names: list[str]):
    with contextlib.suppress(OSError):
        COMMANDS_FILE.parent.mkdir(parents=True, exist_ok=True)
        COMMANDS_FILE.write_text(json.dumps(names))


class Transcripts:
    """Reads transcripts incrementally: where each file's last read ended, so a delta never re-reads the whole file."""

    def __init__(self):
        self.pos: dict[Path, tuple[int, int, int]] = {}  # path -> (inode, complete lines read, byte offset after them)
        self.meta: dict[Path, tuple[float, int, dict]] = {}

    def items(self, sid: str, after: int = 0) -> dict:
        p = transcript(sid)
        if not p:
            return {"items": [], "last": 0, "missing": True}
        st = p.stat()
        ino, lines, off = self.pos.get(p, (st.st_ino, 0, 0))
        replaced = ino != st.st_ino or off > st.st_size    # a different file now, or a shorter one: lines were renumbered
        if replaced or after < lines:                      # (or an earlier start): read from the top
            lines, off = 0, 0
        out = []
        with p.open("rb") as f:
            f.seek(off)
            # Stop at this snapshot even if Claude keeps appending. Retry an
            # unfinished line next time without advancing the phone's cursor.
            while off < st.st_size:
                raw = f.readline(st.st_size - off)
                if not raw.endswith(b"\n"):
                    break
                if lines >= after:
                    with contextlib.suppress(ValueError):
                        out.extend(chat.transcript_items(raw, lines, items_of))
                off += len(raw)
                del raw  # Release this record before allocating the next large line.
                lines += 1
        self.pos[p] = (st.st_ino, lines, off)
        r = {"items": out, "last": lines, "file": str(st.st_ino)}   # the phone reloads when the file is a different one
        if replaced:
            r["replaced"] = True
        return r

    def info(self, p: Path) -> dict:
        st = p.stat()
        cached = self.meta.get(p)
        if cached and cached[0] == st.st_mtime and cached[1] == st.st_size:
            return cached[2]
        title, ai, first, cwd, n = "", "", "", "", 0
        with p.open("rb") as f:
            for raw in f:
                n += 1
                if b'"custom-title"' not in raw and b'"ai-title"' not in raw and b'"summary"' not in raw and (first and cwd):
                    continue
                with contextlib.suppress(ValueError):
                    m = json.loads(raw)
                    t = m.get("type")
                    if t == "custom-title":
                        title = m.get("customTitle") or title
                    elif t in ("ai-title", "summary"):
                        ai = m.get("aiTitle") or m.get("summary") or ai
                    if not cwd and m.get("cwd"):
                        cwd = m["cwd"]
                    if not first and t == "user" and not m.get("isMeta") and not m.get("isSidechain"):
                        c = (m.get("message") or {}).get("content")
                        text = c if isinstance(c, str) else next((b.get("text", "") for b in c or [] if b.get("type") == "text"), "")
                        if text and not text.startswith("<"):
                            first = text.strip().splitlines()[0][:120]
        info = {"id": p.stem, "title": title or ai or first or "(no messages)", "cwd": cwd, "updated": st.st_mtime,
                "lines": n}
        self.meta[p] = (st.st_mtime, st.st_size, info)
        return info

    def sessions(self, limit: int = 150, keep_days: float = 7, keep_hours: float = 20) -> list[dict]:
        """The chats AVS Code lists, newest first: those updated in the last `keep_days`, or, when that is less, the
        `keep_hours` before the newest one (so a week away still leaves the last day's chats). Older transcripts stay on
        the PC; they are only left out here, and the phone drops its copies of them."""
        files = sorted((p for p in PROJECTS.glob("*/*.jsonl") if SID.match(p.stem)), key=lambda p: p.stat().st_mtime,
                       reverse=True)[:limit]
        if files:
            cutoff = chat.cutoff(time.time(), files[0].stat().st_mtime, keep_days, keep_hours)
            files = [p for p in files if p.stat().st_mtime >= cutoff]
        out = []
        for p in files:
            with contextlib.suppress(OSError):
                i = self.info(p)
                if i["title"] != "(no messages)":
                    out.append(i)
        return out


# ---- running chats ----------------------------------------------------------------------------------------------------------

class Chat:
    """One `claude` process for one session."""

    def __init__(self, hub: "Hub", sid: str, cwd: str, resume: bool, model: str, mode: str, effort: str):
        self.hub, self.sid, self.cwd, self.resume = hub, sid, cwd, resume
        self.model, self.mode, self.effort = model, mode if mode in MODES else DEFAULT_MODE, effort
        self.proc = None
        self.busy = False
        self.compaction: asyncio.Future | None = None
        self.used = time.time()
        self.requests = chat.Requests()
        self.counter = 0
        self.tasks: set = set()
        self.cost = 0.0
        self.context = None
        self.lock = asyncio.Lock()                      # one start at a time: two quick sends must not start two writers

    def state(self) -> dict:
        return {"sid": self.sid, "busy": self.busy, "running": self.running(), "model": self.model, "mode": self.mode,
                "effort": self.effort, "cwd": self.cwd, "cost": round(self.cost, 4)}

    def running(self) -> bool:
        return bool(self.proc and self.proc.returncode is None)

    async def ensure(self, *, restart=False):
        """Resume on open or first send. Concurrent callers share the same handshake."""
        async with self.lock:
            if restart and self.running():
                if self.busy or any(a["chat"] is self for a in self.hub.asks.values()):
                    raise RuntimeError("Claude is working in this chat")
                await self._stop()
            await self._ensure()

    async def _ensure(self):
        if self.running():
            return
        try:
            await self._start()
        except BaseException:
            await self._stop()
            raise
        self.hub.fan({"t": "state", **self.state()})

    async def _start(self):
        args = [self.hub.binary, "--output-format", "stream-json", "--verbose", "--input-format", "stream-json",
                "--include-partial-messages", "--permission-prompt-tool", "stdio",
                "--allow-dangerously-skip-permissions",             # so a chat can be switched into bypass and back
                "--permission-mode", self.mode]
        args += ["--resume", self.sid] if self.resume else ["--session-id", self.sid]
        if self.model:
            args += ["--model", self.model]
        if self.effort:
            args += ["--effort", self.effort]
        # AVS_CODE=1: the AVS prompt hook (hooks/claude_hook.py) leaves this process alone; its prompts come here instead
        env = {**os.environ, "AVS_CODE": "1", "AVS_CLAUDE_SESSION_ID": self.sid}
        self.proc = await stdio.launch(*args, cwd=self.cwd, env=env)
        self.requests.stopped(RuntimeError, "Claude Code stopped")
        self.requests = chat.Requests()
        if self.resume and self.sid not in self.hub.sent:    # a resumed chat: push only what is written from now on
            self.hub.sent[self.sid] = self.hub.transcripts.items(self.sid, 1 << 30)["last"]
        self._spawn(self._read(self.proc))
        self._spawn(self._tail(self.proc))
        init = await self.control({"subtype": "initialize", "hooks": None}, timeout=60)
        self.hub.commands = [c.get("name") for c in (init or {}).get("commands", []) if c.get("name")] or self.hub.commands
        _save_commands(self.hub.commands)

    def _spawn(self, coro):
        t = asyncio.create_task(coro)
        self.tasks.add(t)
        t.add_done_callback(self.tasks.discard)

    async def write(self, m: dict):
        self.proc.stdin.write((json.dumps(m) + "\n").encode())
        await self.proc.stdin.drain()

    async def control(self, request: dict, timeout: float = 30):
        self.counter += 1
        rid = f"avs_{self.counter}_{uuid.uuid4().hex[:6]}"
        message = {"type": "control_request", "request_id": rid, "request": request}
        return await self.requests.call(rid, self.write, message, timeout)

    async def send(self, text: str):
        async with self.lock:
            if self.compaction is not None:
                raise RuntimeError("Claude is compacting this chat. Try again when it finishes.")
            await self._ensure()
            await self._submit(text)

    async def _submit(self, text: str):
        self.used = time.time()
        was_busy = self.busy
        self.busy = True
        self.hub.fan({"t": "state", **self.state()})
        try:
            await self.write({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": None,
                              "session_id": self.sid})
        except BaseException:
            if not was_busy:
                self.busy = False
                self.hub.fan({"t": "state", **self.state()})
            raise
        self.resume = True

    async def compact(self) -> bool:
        """Compact only this live process. A successful result alone doesn't prove a summary was saved."""
        async with self.lock:
            if (not self.running() or self.busy or self.compaction is not None
                    or any(a["chat"] is self for a in self.hub.asks.values())):
                raise RuntimeError("Claude must be running and idle to compact.")
            if await asyncio.to_thread(compacted_boundary, self.sid):
                return False
            self.compaction = asyncio.get_running_loop().create_future()
        try:
            await self._submit("/compact")
            if not await asyncio.wait_for(self.compaction, 300):
                raise RuntimeError("Claude did not finish compacting.")
            # Claude can flush its JSONL just after the result frame.
            for _ in range(25):
                if await asyncio.to_thread(compacted_boundary, self.sid):
                    return True
                await asyncio.sleep(0.2)
            raise RuntimeError("Claude did not save a completed summary.")
        finally:
            self.compaction = None

    async def _tail(self, proc):
        """New transcript lines while the process lives (and once more after it ends, for its last lines): pushed as
        items, which the phone appends to its copy. A replaced transcript makes the phone reload the chat."""
        last = None
        while True:
            alive = proc.returncode is None
            await asyncio.sleep(0.4)
            if proc is not self.proc:
                break
            p = transcript(self.sid)
            if p:
                st = p.stat()
                if (st.st_ino, st.st_size) != last:
                    last = (st.st_ino, st.st_size)
                    prev = self.hub.sent.get(self.sid, 0)
                    r = self.hub.transcripts.items(self.sid, prev)
                    if r.pop("replaced", False):
                        self.hub.sent[self.sid] = r["last"]
                        self.hub.fan({"t": "reset", "sid": self.sid})
                    elif r["items"] or r["last"] != prev:
                        self.hub.sent[self.sid] = r["last"]
                        # "from": the phone appends only if its copy reaches this line, else it fetches the gap
                        self.hub.fan({"t": "items", "sid": self.sid, "from": prev, **r})
            if not alive:
                break

    async def _read(self, proc):
        try:
            async for m in chat.messages(proc.stdout, chat.CLAUDE):
                if proc is not self.proc:
                    break
                with contextlib.suppress(ValueError):
                    await self._message(m)
        finally:
            if proc is self.proc:                           # an older process of this chat: the current one owns the state
                self.requests.stopped(RuntimeError, "Claude Code stopped")
                if self.compaction is not None and not self.compaction.done():
                    self.compaction.set_result(False)
                self.hub.drop_asks(self)
                self.busy = False
                self.hub.fan({"t": "state", **self.state()})

    async def _message(self, m: dict):
        t = m.get("type")
        if t == "stream_event":
            ev = m.get("event") or {}
            if ev.get("type") == "content_block_delta" and (ev.get("delta") or {}).get("type") == "text_delta":
                self.hub.fan({"t": "delta", "sid": self.sid, "text": ev["delta"].get("text", "")})
            elif ev.get("type") == "message_start":
                self.hub.fan({"t": "delta", "sid": self.sid, "reset": True})
        elif t == "control_response":
            r = m.get("response") or {}
            error = RuntimeError(r.get("error", "failed")) if r.get("subtype") == "error" else None
            self.requests.finish(r.get("request_id"), r.get("response"), error)
        elif t == "control_request":
            r = m.get("request") or {}
            if r.get("subtype") == "can_use_tool":
                self.hub.add_ask(self, m["request_id"], r)
            else:
                await self.write({"type": "control_response", "response": {"subtype": "error", "request_id": m.get("request_id"),
                                                                            "error": "not supported by AVS"}})
        elif t == "control_cancel_request":
            self.hub.resolve(m.get("request_id"))
        elif t == "system" and m.get("subtype") == "init":
            self.model = m.get("model", self.model)
            self.mode = m.get("permissionMode", self.mode)
            self.hub.fan({"t": "state", **self.state()})
        elif t == "result":
            if self.compaction is not None and not self.compaction.done():
                self.compaction.set_result(not m.get("is_error") and m.get("subtype") == "success")
            self.busy = False
            self.used = time.time()
            self.cost += m.get("total_cost_usd") or 0
            u = m.get("usage") or {}
            self.context = (u.get("input_tokens") or 0) + (u.get("cache_read_input_tokens") or 0) + (u.get("cache_creation_input_tokens") or 0)
            self.hub.fan({"t": "result", "sid": self.sid, "error": bool(m.get("is_error")), "context": self.context,
                          "text": clip(m.get("result") or "", 300) if m.get("is_error") else "", **self.state()})
            if not self.hub.listeners:
                self.hub.notify("Claude Code finished", self.hub.title(self.sid))

    async def interrupt(self):
        if self.running():
            await self.control({"subtype": "interrupt"})

    async def set(self, model: str | None = None, mode: str | None = None):
        if model is not None:
            self.model = model
            if self.running():
                await self.control({"subtype": "set_model", "model": model or None})
        if mode is not None and mode in MODES:
            self.mode = mode
            if self.running():
                await self.control({"subtype": "set_permission_mode", "mode": mode})
        self.hub.fan({"t": "state", **self.state()})

    async def stop(self):
        async with self.lock:                               # a start in progress finishes first, then is stopped
            await self._stop()

    async def _stop(self):
        await stdio.stop(self.proc)


class Hub:
    def __init__(self, binary: str, notify=None):
        self.binary = binary
        self.chats: dict[str, Chat] = {}
        self.asks: dict[str, dict] = {}                   # request id -> {chat, request}
        self.listeners: set[events.Subscription] = set()
        self.transcripts = Transcripts()
        self.sent: dict[str, int] = {}                    # session -> transcript lines already pushed
        self.commands: list[str] = _load_commands()     # the last list Claude Code reported, kept across restarts
        self.notify_fn = notify
        self.reaper = None
        self.extra_asks = lambda: []                    # set by the server: prompts held for sessions running elsewhere
        self.inject_lock = asyncio.Lock()               # one typed message at a time

    def fan(self, m: dict):
        events.broadcast(self.listeners, m)

    def notify(self, title: str, text: str):
        if self.notify_fn:
            with contextlib.suppress(Exception):
                self.notify_fn(title, text)

    def title(self, sid: str) -> str:
        p = transcript(sid)
        return self.transcripts.info(p)["title"] if p else ""

    def hello(self) -> list[dict]:
        out = [{"t": "hello", "waiting": [a["chat"].sid for a in self.asks.values()], "chats": [c.state() for c in self.chats.values()], "models": MODELS, "modes": list(MODES),
                "efforts": list(EFFORTS), "commands": self.commands}]
        return out + [self.ask_message(rid, a) for rid, a in self.asks.items()] + list(self.extra_asks())

    # asks: what Claude Code would ask a person
    def ask_message(self, rid: str, a: dict) -> dict:
        r = a["request"]
        return {"t": "ask", "id": rid, "sid": a["chat"].sid, "tool": r.get("tool_name", ""), "title": r.get("title") or "",
                "reason": r.get("decision_reason") or r.get("description") or "", "input": r.get("input") or {},
                "always": bool(r.get("permission_suggestions")), "question": r.get("tool_name") == "AskUserQuestion"}

    def add_ask(self, chat: Chat, rid: str, request: dict):
        self.asks[rid] = {"chat": chat, "request": request}
        self.fan(self.ask_message(rid, self.asks[rid]))
        if not self.listeners:
            tool = request.get("tool_name", "")
            self.notify("Claude Code asks you", "A question" if tool == "AskUserQuestion" else f"Allow {tool}?")

    def resolve(self, rid: str):
        if self.asks.pop(rid, None):
            self.fan({"t": "resolved", "id": rid})

    def drop_asks(self, chat: "Chat"):
        for rid in [r for r, a in self.asks.items() if a["chat"] is chat]:
            self.resolve(rid)

    async def answer(self, rid: str, ans: dict) -> bool:
        a = self.asks.get(rid)
        if not a:
            return False
        r, chat = a["request"], a["chat"]
        inp = r.get("input") or {}
        if r.get("tool_name") == "AskUserQuestion" and isinstance(ans.get("answers"), dict):
            known = {q.get("question") for q in inp.get("questions", [])}
            resp = {"behavior": "allow", "updatedInput": {**inp, "answers": {k: str(v) for k, v in ans["answers"].items() if k in known}}}
        elif ans.get("allow"):
            resp = {"behavior": "allow", "updatedInput": inp}
            if ans.get("always") and r.get("permission_suggestions"):
                resp["updatedPermissions"] = r["permission_suggestions"]
        else:
            resp = {"behavior": "deny", "message": str(ans.get("message") or "The person declined this on their phone.")[:500]}
        await chat.write({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": resp}})
        self.resolve(rid)                                   # only once Claude Code has it: a failed write keeps the ask
        return True

    async def chat(self, sid: str | None, cwd: str | None, model: str = "", mode: str = DEFAULT_MODE, effort: str = "") -> Chat:
        if sid and sid in self.chats:
            c = self.chats[sid]
            if not c.running():                             # stopped: it starts again with what the phone asks for now
                c.model, c.mode, c.effort = model, mode if mode in MODES else DEFAULT_MODE, effort
            return c
        if sid:
            p = transcript(sid)
            if not p:
                raise KeyError("no such chat")
            c = Chat(self, sid, self.transcripts.info(p)["cwd"] or str(Path.home()), True, model, mode, effort)
        else:
            d = Path(cwd or Path.home()).expanduser()
            if not d.is_dir():
                raise KeyError("no such folder")
            c = Chat(self, str(uuid.uuid4()), str(d), False, model, mode, effort)
        self.chats[c.sid] = c
        if not self.reaper:
            self.reaper = asyncio.create_task(self._reap())
        return c

    async def _reap(self):
        while True:
            await asyncio.sleep(60)
            for c in list(self.chats.values()):
                busy = c.busy or any(a["chat"] is c for a in self.asks.values())
                if IDLE and not busy and time.time() - c.used > IDLE:
                    self.chats.pop(c.sid, None)             # first: a send arriving meanwhile starts a fresh chat
                    await c.stop()
                    self.fan({"t": "state", **c.state()})

    def dirs(self) -> list[str]:
        seen, out = set(), []
        for s in self.transcripts.sessions(300):
            if s["cwd"] and s["cwd"] not in seen and Path(s["cwd"]).is_dir():
                seen.add(s["cwd"])
                out.append(s["cwd"])
        return out[:40]

    async def close(self):
        if self.reaper:
            self.reaper.cancel()
            await asyncio.gather(self.reaper, return_exceptions=True)
            self.reaper = None
        await asyncio.gather(*(c.stop() for c in list(self.chats.values())))
