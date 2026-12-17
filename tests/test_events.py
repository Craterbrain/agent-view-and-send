import asyncio
import json
from types import SimpleNamespace

import pytest

from avs import claudecode, codex, events


@pytest.fixture
def mode():
    return "rust"


def test_stalled_listener_isolated(mode, monkeypatch):
    monkeypatch.setattr(events, "MAX_EVENTS", 3)

    async def run():
        for provider in [codex.Bridge("unused"), claudecode.Hub("unused")]:
            emit = provider._fan if isinstance(provider, codex.Bridge) else provider.fan
            with events.subscribe(provider.listeners) as fast, events.subscribe(provider.listeners) as slow:
                for i in range(50):
                    emit({"n": i, "text": "🧵"})
                    assert json.loads(await fast.get()) == {"n": i, "text": "🧵"}
                assert provider.listeners == {fast}
                assert await slow.get() is None
                assert not slow.release.alive
                assert not slow.push(b"late")
            assert not provider.listeners
    asyncio.run(run())


def test_byte_limit_and_cancelled_wait(mode, monkeypatch):
    monkeypatch.setattr(events, "MAX_BYTES", 6)

    async def run():
        q = events.Subscription()
        with pytest.raises(asyncio.TimeoutError):
            await asyncio.wait_for(q.get(), 0.001)
        assert q.push(b"a\x00b") and q.push(b"xyz")
        assert await q.get() == b"a\x00b"
        assert q.push(b"abc")
        assert await q.get() == b"xyz"
        assert not q.push("🧵".encode())
        assert await q.get() is None
        assert not events.Subscription().push(b"1234567")
    asyncio.run(run())


def test_blocked_socket_and_question_replay(mode, monkeypatch):
    monkeypatch.setattr(events, "MAX_EVENTS", 2)

    async def run():
        hub = claudecode.Hub("unused")
        stalled = asyncio.Event()
        received = []
        closes = []

        async def send_json(msg):
            received.append(msg)

        async def send_text(frame):
            stalled.set()
            await asyncio.Future()

        async def close(code):
            closes.append(code)

        async def receive(_sub):
            await asyncio.Future()

        socket = SimpleNamespace(send_json=send_json, send_text=send_text, close=close)
        task = asyncio.create_task(events.socket(socket, hub.listeners, hub.hello(), receive, ping=True))
        await asyncio.sleep(0)
        hub.fan({"t": "delta"})
        await stalled.wait()
        hub.add_ask(SimpleNamespace(sid="sid"), "q", {"tool_name": "AskUserQuestion"})
        hub.fan({"t": "delta"})
        hub.fan({"t": "delta"})
        await task
        assert closes == [1013] and not hub.listeners
        assert [e["t"] for e in received] == ["hello"]
        assert hub.hello()[1]["id"] == "q"
        hub.resolve("q")
        assert len(hub.hello()) == 1

    asyncio.run(asyncio.wait_for(run(), 2))


def test_pending_codex_survives_overflow(mode, monkeypatch):
    monkeypatch.setattr(events, "MAX_BYTES", 8)
    bridge = codex.Bridge("unused")
    bridge.asks[42] = {"method": "item/tool/requestUserInput", "params": {}}
    with events.subscribe(bridge.listeners) as sub:
        bridge._fan(bridge.pending()[0])
        assert sub.closed.is_set() and not bridge.listeners
        assert bridge.pending()[0]["ask"] == 42


def test_sse_overflow_and_reconnect(mode, monkeypatch, tmp_path):
    from avs import server

    async def run():
        async def connected():
            return False

        hub = claudecode.Hub("unused")
        monkeypatch.setattr(claudecode, "Hub", lambda *args: hub)
        monkeypatch.setattr(events, "MAX_EVENTS", 1)
        app = server.make_app({"token": "test", "root": str(tmp_path), "claude": "/bin/true"})
        endpoint = next(r.endpoint for r in app.routes if r.path == "/api/cc/events")
        request = SimpleNamespace(is_disconnected=connected)
        stream = (await endpoint(request)).body_iterator
        assert (await anext(stream)).startswith(b'data: {"t":"hello"')
        hub.fan({"t": "delta", "text": "ok"})
        assert json.loads((await anext(stream))[6:])["text"] == "ok"
        hub.fan({"t": "delta"})
        hub.add_ask(SimpleNamespace(sid="s"), "queued", {"tool_name": "AskUserQuestion"})
        assert not hub.listeners
        with pytest.raises(StopAsyncIteration):
            await anext(stream)
        stream = (await endpoint(request)).body_iterator
        assert json.loads((await anext(stream))[6:])["waiting"] == ["s"]
        assert json.loads((await anext(stream))[6:])["id"] == "queued"
        await stream.aclose()
        assert not hub.listeners

    asyncio.run(asyncio.wait_for(run(), 3))


def test_websocket_reconnect_replays_oversized_question(mode, monkeypatch, tmp_path):
    from fastapi.testclient import TestClient
    from starlette.websockets import WebSocketDisconnect
    from avs import server

    hub = claudecode.Hub("unused")
    monkeypatch.setattr(claudecode, "Hub", lambda *args: hub)
    monkeypatch.setattr(events, "MAX_BYTES", 64)
    cfg = {"token": "test", "root": str(tmp_path), "claude": "/bin/true", "allow": ["127.0.0.1/32"],
           "terminal": {"restore": False}, "relay": False}
    with TestClient(server.make_app(cfg), client=("127.0.0.1", 5000)) as client:
        client.cookies.set("avs", cfg["token"])
        with client.websocket_connect("/cc-ws") as ws:
            assert ws.receive_json()["t"] == "hello"
            client.portal.call(hub.add_ask, SimpleNamespace(sid="s"), "q", {"tool_name": "AskUserQuestion"})
            with pytest.raises(WebSocketDisconnect) as closed:
                ws.receive_json()
            assert closed.value.code == 1013
        with client.websocket_connect("/cc-ws") as ws:
            assert ws.receive_json()["waiting"] == ["s"]
            assert ws.receive_json()["id"] == "q"
            client.portal.call(hub.resolve, "q")
            assert ws.receive_json() == {"t": "resolved", "id": "q"}
        assert not hub.listeners


def test_terminal_queue_overflow_and_snapshot(mode, monkeypatch):
    from avs import term
    monkeypatch.setattr(term, "QUEUE_BYTES", 64)

    async def run():
        fast, slow = term.TerminalQueue(), term.TerminalQueue()
        snapshot = term.frame(term.SNAPSHOT, 2, b"s" * 100)
        fast.put_nowait(snapshot)
        slow.put_nowait(snapshot)
        assert await fast.get() == snapshot
        for i in range(50):
            frame = term.frame(term.BYTES, i, b"\0{\xff")
            fast.put_nowait(frame)
            slow.put_nowait(frame)
            assert await fast.get() == frame
        assert slow.overflow and await slow.get() is None
        assert slow.initial is None and not slow.release.alive
        assert not fast.overflow
        control = {"t": "sudo", "id": "abc", "prompt": "🔒"}
        fast.put_nowait(control)
        assert await fast.get() == control
        fast.put_nowait(None)
        assert await fast.get() is None and not fast.overflow
    asyncio.run(run())
