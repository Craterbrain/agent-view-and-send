"""Exercise terminal components independently of the optional Ghostty mirror."""
import asyncio
import json
import os
from pathlib import Path
import random
import sys

import pytest

from avs import replay, stdio, term


@pytest.fixture
def terminal_mode():
    return "rust"


def test_ring(terminal_mode, caplog):
    ring = replay.Ring()
    assert bytes(ring) == b""
    expected = b""
    rng = random.Random(451)
    for i in range(500):
        limit = (0, 127, 4096, 8001)[(i // 50) % 4]
        data = rng.randbytes(rng.randrange(2048))
        expected = (expected + data)[-limit:] if limit else b""
        assert ring.append(data, limit) == len(expected)
        start = rng.randrange(len(expected) + 1)
        stop = rng.randrange(start, len(expected) + 1)
        assert bytes(ring.read(start, stop - start)) == expected[start:stop]
        assert bytes(ring) == expected
    with pytest.raises(IndexError):
        ring.read(-1, 1)
    with pytest.raises(IndexError):
        ring.read(ring.size, 1)
    assert "replay mismatch" not in caplog.text


@pytest.mark.parametrize("loop", ["asyncio", "uvloop"])
def test_controlling_terminal(terminal_mode, tmp_path, monkeypatch, loop):
    monkeypatch.setenv("AVS_TOKEN", "never-pass-to-terminal")
    script = """
import json, os, signal, sys
def interrupt(sig, frame):
    sys.exit(17)
signal.signal(signal.SIGINT, interrupt)
with open("starts", "a") as f:
    f.write("1")
print(json.dumps([os.getpid(), os.getsid(0), os.tcgetpgrp(0), os.getcwd(), sys.argv[1:],
                  list(os.get_terminal_size()), all(os.isatty(n) for n in range(3)),
                  os.getenv("AVS_TERM_SESSION"), "AVS_TOKEN" in os.environ]), flush=True)
signal.pause()
"""
    async def run():
        s = term.Session("test", "shell", [sys.executable, "-c", script, "", "a b"], str(tmp_path),
                         None, cols=91, rows=22, base=12345)
        try:
            assert isinstance(s.proc, stdio.Child)
            while b"\n" not in bytes(s.ring):
                await asyncio.sleep(0.005)
            pid = s.proc.pid
            assert json.loads(bytes(s.ring)) == [pid, pid, pid, str(tmp_path), ["", "a b"], [91, 22],
                                                 True, "test", False]
            assert s.end == s.start + s.ring.size and s.start == 12345
            s.input(b"\x03")
            while s.exit_code is None:
                await asyncio.sleep(0.005)
            assert s.exit_code == 17 and s.proc.poll() == 17
            assert not Path(f"/proc/{pid}").exists()
            assert (tmp_path / "starts").read_text() == "1"
        finally:
            s.close()
            s.close()
    factory = pytest.importorskip("uvloop").new_event_loop if loop == "uvloop" else None
    with asyncio.Runner(loop_factory=factory) as runner:
        runner.run(asyncio.wait_for(run(), 5))


def test_launch_failure_closes_descriptors(terminal_mode, tmp_path):
    async def run():
        before = set(os.listdir("/proc/self/fd"))
        for _ in range(4):
            with pytest.raises(FileNotFoundError):
                term.Session("test", "shell", [sys.executable, "-c", "pass"], str(tmp_path / "missing"), None)
        assert set(os.listdir("/proc/self/fd")) == before
    asyncio.run(run())


def test_native_exec_failure_no_retry(terminal_mode, tmp_path, monkeypatch):
    async def run():
        before = set(os.listdir("/proc/self/fd"))
        with pytest.raises(FileNotFoundError):
            term.Session("test", "shell", [str(tmp_path / "missing")], str(tmp_path), None)
        assert set(os.listdir("/proc/self/fd")) == before
    asyncio.run(run())
