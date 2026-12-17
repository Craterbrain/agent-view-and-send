import asyncio
import json

import pytest

from avs import chat, claudecode


@pytest.fixture
def native():
    return chat._lib


def record(**fields):
    return json.dumps(dict(fields, body="秘密" * 3000)).encode() + b"\n"


def test_native_routes(native):
    for prefix in chat.NOTIFY:
        assert chat.decode(chat.CODEX, record(method=prefix + "x"))
    for kind in chat.CLAUDE_EVENTS:
        assert chat.decode(chat.CLAUDE, record(type=kind))
    for kind in chat.DISPLAY:
        assert chat.decode(chat.TRANSCRIPT, record(type=kind))
    for msg in (dict(id=None, method="unknown"), dict(id=7, result={}), dict(id="x", error={})):
        assert chat.decode(chat.CODEX, record(**msg))
    assert chat.decode(chat.CODEX, record(method="watcher/event")) is None
    assert chat.decode(chat.CLAUDE, record(type="assistant")) is None
    assert chat.decode(chat.TRANSCRIPT, record(type="progress")) is None
    assert chat.cutoff(1000000, 90000, 7, 20) == 18000
    assert chat.cutoff(1000000, 990000, 0.5, 1) == 956800


def test_stream(native):
    async def run():
        reader = asyncio.StreamReader()
        reader.feed_data(b"bad json\n" + record(type="assistant") + record(type="result"))
        reader.feed_eof()
        return [m["type"] async for m in chat.messages(reader, chat.CLAUDE)]
    assert asyncio.run(run()) == ["result"]


def test_cursor(native, tmp_path, monkeypatch):
    path = tmp_path / "test.jsonl"
    monkeypatch.setattr(claudecode, "transcript", lambda sid: path)
    partial = record(type="user", message={"content": "ok"})
    path.write_bytes(record(type="progress") + b"bad json\n" + partial[:-1])
    t = claudecode.Transcripts()
    assert t.items("test")["last"] == 2
    with path.open("ab") as f:
        f.write(b"\n")
    delta = t.items("test", 2)
    assert delta["last"] == 3
    assert [(m["line"], m["text"]) for m in delta["items"]] == [(2, "ok")]


def encoded_image(header):
    import base64
    return {"type": "image", "source": {"type": "base64", "data": base64.b64encode(header + bytes(8192)).decode()}}


@pytest.mark.parametrize("header", [
    b"\x89PNG\r\n\x1a\n" + bytes(8) + (340).to_bytes(4, "big") + (250).to_bytes(4, "big"),
    b"GIF89a\x54\x01\xfa\x00",
    b"RIFF....WEBPVP8 " + bytes(10) + b"\x54\x01\xfa\x00",
    b"RIFF....WEBPVP8X" + bytes(8) + b"\x53\x01\x00\xf9\x00\x00",
    b"RIFF....WEBPVP8L" + bytes(5) + (339 + (249 << 14)).to_bytes(4, "little"),
    b"\xff\xd8\xff\xe1\x10\x02" + bytes(4096) + b"\xff\xc2\x00\x11\x08\x00\xfa\x01\x54",
])
def test_image_projection(native, header):
    img = encoded_image(header)
    assert claudecode._dims(img) == {"w": 340, "h": 250}
    text = {"type": "text", "text": "hello"}
    tool = {"type": "tool_result", "tool_use_id": "t", "content": [text, img], "is_error": True}
    for msg in [
        {"type": "user", "timestamp": "now", "message": {"content": [text, img, tool]}},
        {"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "prompt",
                                              "timestamp": "then", "prompt": [text, img]}},
    ]:
        actual = chat._project(json.dumps(msg).encode(), 19)
        assert actual == claudecode.items_of(19, msg)
        assert img["source"]["data"] not in str(actual)


def test_projection_unicode_and_fallback(native, monkeypatch):
    for msg in [
        {"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": "🧵" * 2001 + "語" * 18001}]}},
        {"type": "user", "message": {"content": [{"type": "tool_result", "content": "é" * 4050}]}},
        {"type": "system", "subtype": "compact_boundary"},
        {"type": "user", "isSidechain": True, "message": {"content": "skip"}},
    ]:
        assert chat._project(record(**msg), 31) == claudecode.items_of(31, msg)
    for msg in [
        {"type": "assistant", "message": {"content": [{"type": "tool_use", "input": {"x": 1}}]}},
        {"type": "user", "message": {"content": "<command-name>/compact</command-name>"}},
        {"type": "user", "message": {"content": [encoded_image(b"unknown")]}},
        {"type": "user", "message": {"content": "🧵" * 20001}},
    ]:
        raw = record(**msg)
        assert chat._project(raw, 9) is None
        assert chat.transcript_items(raw, 9, claudecode.items_of) == claudecode.items_of(9, msg)


def test_requests_cleanup():
    async def run():
        requests = chat.Requests()

        async def fail(msg):
            raise BrokenPipeError()

        async def reply(msg):
            requests.finish(1, "first")
            requests.finish(1, "late")

        async def idle(msg):
            pass

        assert await requests.call(1, reply, {}, 1) == "first"
        with pytest.raises(BrokenPipeError):
            await requests.call(1, fail, {}, 1)
        with pytest.raises(asyncio.TimeoutError):
            await requests.call(1, idle, {}, 0)
        task = asyncio.create_task(requests.call(1, idle, {}, 1))
        await asyncio.sleep(0)
        with pytest.raises(ValueError):
            await requests.call(1, idle, {}, 1)
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        task = asyncio.create_task(requests.call(1, idle, {}, 1))
        await asyncio.sleep(0)
        requests.stopped(RuntimeError, "gone")
        with pytest.raises(RuntimeError, match="gone"):
            await task
        requests.finish(1, "late")
        assert not requests.pending
    asyncio.run(run())


def test_old_reader_cannot_modify_new_session():
    from types import SimpleNamespace
    from avs import codex

    async def run():
        bridge = codex.Bridge("unused")
        bridge.proc = object()
        bridge.asks[1] = {"method": "pending"}
        events = asyncio.Queue()
        bridge.listeners.add(events)
        hub = claudecode.Hub("unused")
        session = claudecode.Chat(hub, "sid", ".", False, "", "", "")
        session.proc = object()
        session.busy = True
        for provider, data in [(bridge, b'{"method":"turn/completed"}'), (session, b'{"type":"result"}')]:
            reader = asyncio.StreamReader()
            reader.feed_data(data + b"\n")
            reader.feed_eof()
            await provider._read(SimpleNamespace(stdout=reader))
        assert session.busy
        assert events.empty()
        assert 1 in bridge.asks
    asyncio.run(run())


def test_pipe_window_and_record_limit(monkeypatch):
    monkeypatch.setattr(chat, "MAX_RECORD", 128)

    async def run():
        reader = asyncio.StreamReader(limit=16)
        first = json.dumps({"msg": "x" * 117}).encode()
        assert len(first) == 128
        second = json.dumps({"msg": "y" * 129}).encode()
        last = json.dumps({"msg": "z" * 100}).encode()

        async def feed():
            records = b"\n".join((first, second, last))
            for i in range(0, len(records), 13):
                reader.feed_data(records[i:i + 13])
                await asyncio.sleep(0)
            reader.feed_eof()

        feeder = asyncio.create_task(feed())
        result = [m["msg"] async for m in chat.messages(reader, chat.CODEX)]
        await feeder
        assert result == ["x" * 117, "z" * 100]
    asyncio.run(run())
