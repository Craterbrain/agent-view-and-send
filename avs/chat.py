"""Shared read-only chat operations, backed by the native library (native/)."""
import asyncio
import json
import logging
from pathlib import Path

log = logging.getLogger(__name__)
CODEX, CLAUDE, TRANSCRIPT = 1, 2, 3
NOTIFY = ("item/", "turn/", "thread/", "serverRequest/resolved", "account/rateLimits/updated", "warning", "error")
CLAUDE_EVENTS = ("stream_event", "control_response", "control_request", "control_cancel_request", "system", "result")
DISPLAY = ("system", "attachment", "user", "assistant")


def _load():
    import ctypes as c
    lib = c.CDLL(str(Path(__file__).resolve().parents[1] / "native/target/release/libavs_chat.so"))
    lib.avs_keep_v1.argtypes = (c.c_uint8, c.c_char_p, c.c_size_t)
    lib.avs_keep_v1.restype = c.c_bool
    lib.avs_cutoff_v1.argtypes = (c.c_double,) * 4
    lib.avs_cutoff_v1.restype = c.c_double
    lib.avs_project_v1.argtypes = (c.c_char_p, c.c_size_t, c.c_uint64, c.c_void_p, c.c_size_t)
    lib.avs_project_v1.restype = c.c_size_t
    lib.avs_session_record_v1.argtypes = (c.c_char_p, c.c_size_t)
    lib.avs_session_record_v1.restype = c.c_uint8
    return lib


# Required: AVS does not start without the native library. Build it with native/build.sh.
_lib = _load()


def cutoff(now, newest, days, hours):
    return _lib.avs_cutoff_v1(now, newest, days, hours)


def decode(source, raw):
    # Small messages cost less to decode directly than to scan. Never log payloads.
    if len(raw) >= 4096 and not _lib.avs_keep_v1(source, raw, len(raw)):
        return None
    try:
        msg = json.loads(raw)
    except ValueError:
        return None
    if not isinstance(msg, dict):
        return None
    return msg


MAX_RECORD = 64 << 20


async def _line(reader):
    """Keep the pipe window small, accumulating only the current large JSON line."""
    parts = []
    size = 0
    while True:
        try:
            data = await reader.readuntil(b"\n")
        except asyncio.LimitOverrunError as exc:
            data = await reader.readexactly(exc.consumed)
            size += len(data)
            if size <= MAX_RECORD:
                parts.append(data)
            else:
                parts.clear()
            continue
        except asyncio.IncompleteReadError as exc:
            data = exc.partial
        if size + len(data) - int(data.endswith(b"\n")) > MAX_RECORD:
            # Drop the entire invalid record without losing framing for the next one.
            log.warning("Chat record exceeded the size limit")
            return b"\n"
        return b"".join((*parts, data)) if parts else data


async def messages(reader, source):
    # readline may complete synchronously for an entire buffered burst. Give
    # healthy subscribers time to drain before reading another batch.
    batch = 0
    while raw := await _line(reader):
        msg = decode(source, raw)
        if msg is not None:
            yield msg
            batch += 1
            if batch >= 64 or len(raw) >= 262144:
                batch = 0
                await asyncio.sleep(0)


def _project(raw, line):
    import ctypes
    buf = ctypes.create_string_buffer(65536)
    size = _lib.avs_project_v1(raw, len(raw), line, buf, len(buf))
    if 0 < size <= len(buf):
        try:
            items = json.loads(buf[:size])
        except ValueError:
            return None
        if isinstance(items, list):
            return items
    return None


def transcript_items(raw, line, render):
    # Rust projects large records. Small ones, and the record kinds it declines
    # (commands, tool input needing Python's JSON formatting, output over 64 KiB), use the renderer.
    if len(raw) >= 4096 and (items := _project(raw, line)) is not None:
        return items
    msg = decode(TRANSCRIPT, raw)
    return render(line, msg) if msg is not None else []


class Requests:
    """Outstanding RPCs for one provider process. The first reply wins."""

    def __init__(self):
        self.pending = {}

    async def call(self, key, send, message, timeout):
        if key in self.pending:
            raise ValueError("duplicate request ID")
        future = self.pending[key] = asyncio.get_running_loop().create_future()
        try:
            await send(message)
            return await asyncio.wait_for(future, timeout)
        finally:
            self.pending.pop(key, None)
            # A disconnect can fail the write and the reader simultaneously.
            if future.done() and not future.cancelled():
                future.exception()

    def finish(self, key, value=None, error=None):
        future = self.pending.get(key)
        if future is not None and not future.done():
            if error is None:
                future.set_result(value)
            else:
                future.set_exception(error)

    def stopped(self, error_type, reason):
        for key in self.pending:
            self.finish(key, error=error_type(reason))

# Wire values shared with native/src/session.rs. Zero requests Python decoding.
IGNORE, ACTIVITY, SUMMARY, BOUNDARY = range(1, 5)


def session_record(raw, classify):
    action = _lib.avs_session_record_v1(raw, len(raw))
    if action in (IGNORE, ACTIVITY, SUMMARY):
        return action, None
    # Zero (needs decoding) or BOUNDARY: the caller extracts the boundary ID.
    return classify(json.loads(raw))
