import asyncio
import sys
from types import SimpleNamespace

import pytest

from avs import registry, term


@pytest.fixture
def mode():
    return "rust"


def test_lifecycle(mode, caplog):
    index = registry.Registry()
    sessions = {}
    for key in range(3):
        s = SimpleNamespace(id=f"{key:012x}", shared=key < 2, last_client=10., clients=set(),
                            exit_code=None, ended_at=0.)
        sessions[s.id] = s
        index.update(s)
    first, second, last = sessions.values()
    assert index.running(sessions) == 3 and index.shared(sessions) is first
    first.clients.add(1)
    index.update(first)
    assert index.due(sessions, 30, 20, 5) == []
    assert index.due(sessions, 31, 20, 5) == [second.id, last.id]
    first.exit_code = 0
    first.ended_at = 35
    index.update(first)
    assert index.shared(sessions) is second and index.running(sessions) == 2
    assert first.id not in index.due(sessions, 100, 20, 5)
    first.clients.clear()
    first.last_client = 101
    index.update(first)
    assert first.id not in index.due(sessions, 106, 20, 5)
    assert index.due(sessions, 107, 20, 5) == list(sessions)
    for s in list(sessions.values()):
        index.remove(s)
        del sessions[s.id]
    assert index.running(sessions) == 0 and index.shared(sessions) is None
    assert index.due(sessions, 200, 20, 5) == []
    assert "Terminal index" not in caplog.text


def test_stale_native_expiry_cannot_remove_attached_session(mode, caplog):
    index = registry.Registry()
    s = SimpleNamespace(id="abcdef012345", shared=False, last_client=0., clients=set(), exit_code=None, ended_at=0.)
    index.update(s)
    s.clients.add(1)  # Deliberately omit the update.
    assert not index.due({s.id:s}, 100, 10, 10)
    assert "do not confirm" in caplog.text


def test_host_lifecycle_and_late_detach(mode, tmp_path, monkeypatch):
    monkeypatch.setenv("XDG_RUNTIME_DIR", str(tmp_path))
    monkeypatch.setattr(term, "find_library", lambda cfg: None)
    cfg = {"terminal_state": str(tmp_path / "terms"), "terminal": {
        "max": 1, "shell": [sys.executable, "-c", "import time;time.sleep(15)"]}}

    async def run():
        host = term.Host(cfg)
        try:
            first = host.shared()
            assert host.shared() is first
            with pytest.raises(ValueError, match="Too many"):
                host.create("shell")
            phone = term.Client()
            first.attach(phone, -1, "")
            host._expire(first.last_client + term.IDLE_SECONDS + 1)
            assert host.get(first.id) is first
            host.remove(first.id)
            replacement = host.create("shell", restore={"id":first.id, "base":123, "history":b"text", "shared":True})
            first.detach(phone)
            assert host.shared() is replacement
            host._expire(replacement.last_client + term.IDLE_SECONDS)
            assert host.get(first.id) is replacement
            host._expire(replacement.last_client + term.IDLE_SECONDS + 1)
            assert not host.sessions
            while first.exit_code is None or replacement.exit_code is None:
                await asyncio.sleep(.01)
            assert host.registry.running(host.sessions) == 0
        finally:
            task = host._reaper
            host.shutdown()
            await asyncio.sleep(0)
            assert task is None or task.done()
    asyncio.run(asyncio.wait_for(run(), 5))
