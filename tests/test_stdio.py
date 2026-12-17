import asyncio
import json
import os
import signal
import sys
from pathlib import Path

import pytest

from avs import codex, stdio


@pytest.fixture
def mode():
    return "rust"


@pytest.mark.parametrize("loop", ["asyncio", "uvloop"])
def test_launch(mode, loop, tmp_path):
    async def run():
        program = """
import json, os, sys
try:
    target = os.readlink('/proc/self/fd/' + os.environ['LEAK'])
    leaked = target == os.path.abspath('fd')
except OSError:
    leaked = False
print(json.dumps([os.getpid(), os.getppid(), os.getcwd(), sys.argv[1:], os.environ['X'], leaked]), flush=True)
print(input(), flush=True)
sys.exit(13)
"""
        with open(tmp_path / "fd", "w") as fd:
            # AVS normally opens non-inheritable descriptors. The native
            # close_range guard must also block an explicitly inherited fd.
            os.set_inheritable(fd.fileno(), True)
            proc = await stdio.launch(sys.executable, "-c", program, "", "a b", "a=b", "🌎", cwd=str(tmp_path),
                                      env={"X": "val=ue", "LEAK": str(fd.fileno())})
            assert isinstance(proc, stdio._Process)
            assert json.loads(await proc.stdout.readline()) == [
                proc.pid, os.getpid(), str(tmp_path), ["", "a b", "a=b", "🌎"], "val=ue", False]
            proc.stdin.write(b"x" * 300000 + b"\n")
            await proc.stdin.drain()
            assert await proc.stdout.readline() == b"x" * 300000 + b"\n"
            assert await proc.wait() == 13
            assert await proc.wait() == proc.returncode == 13
            assert not Path(f"/proc/{proc.pid}").exists()
            await stdio.stop(proc)
    factory = pytest.importorskip("uvloop").new_event_loop if loop == "uvloop" else None
    with asyncio.Runner(loop_factory=factory) as runner:
        runner.run(asyncio.wait_for(run(), 5))


def test_stop_ignoring_term(mode):
    async def run():
        proc = await stdio.launch(sys.executable, "-c",
                                  "import signal,time;signal.signal(signal.SIGTERM, signal.SIG_IGN);print(1,flush=True);time.sleep(20)",
                                  cwd=None)
        assert await proc.stdout.readline() == b"1\n"
        await stdio.stop(proc, grace=0.05)
        assert proc.returncode == -signal.SIGKILL
        with pytest.raises(ChildProcessError):
            os.waitpid(proc.pid, os.WNOHANG)
    asyncio.run(run())


def test_errors_and_short_children(mode, tmp_path):
    async def run():
        with pytest.raises(FileNotFoundError):
            await stdio.launch(str(tmp_path / "missing"), cwd=None)
        with pytest.raises(ValueError):
            await stdio.launch("/bin/true", "embedded\0null", cwd=None)
        for _ in range(10):
            proc = await stdio.launch("/bin/true", cwd=None)
            assert await proc.wait() == 0
            assert await proc.stdout.read() == b""
    asyncio.run(asyncio.wait_for(run(), 5))


def test_failed_and_cancelled_handshake(mode, tmp_path):
    fake = tmp_path / "codex"
    fake.write_text("""#!/usr/bin/env python3
import json,sys,time
m=json.loads(input())
if not __import__('os').path.exists('hang'):
    print(json.dumps({'id':m['id'],'error':{'message':'failed'}}),flush=True)
time.sleep(20)
""")
    fake.chmod(0o700)

    async def run():
        bridge = codex.Bridge(str(fake), str(tmp_path))
        with pytest.raises(codex.RpcError, match="failed"):
            await bridge.ensure()
        assert not bridge.running() and not bridge.requests.pending
        first = bridge.proc.pid
        (tmp_path / "hang").touch()
        start = asyncio.create_task(bridge.ensure())
        while not bridge.requests.pending:
            await asyncio.sleep(0.001)
        assert first != bridge.proc.pid
        start.cancel()
        with pytest.raises(asyncio.CancelledError):
            await start
        assert not bridge.running() and not bridge.requests.pending
        assert not Path(f"/proc/{bridge.proc.pid}").exists()
    asyncio.run(asyncio.wait_for(run(), 5))


def test_recovery_after_provider_exit(mode, tmp_path):
    fake = tmp_path / "codex"
    fake.write_text("""#!/usr/bin/env python3
import json,sys
for raw in sys.stdin:
    msg = json.loads(raw)
    if msg['method'] == 'thread/list':
        sys.exit(17)
    if 'id' in msg:
        print(json.dumps({'id':msg['id'], 'result':{'ok':True}}), flush=True)
""")
    fake.chmod(0o700)

    async def run():
        bridge = codex.Bridge(str(fake), str(tmp_path))
        await asyncio.gather(bridge.ensure(), bridge.ensure())
        first = bridge.proc
        with pytest.raises(codex.RpcError, match="stopped"):
            await bridge.call("thread/list")
        assert await first.wait() == 17
        assert await bridge.call("model/list") == {"ok": True}
        assert bridge.proc.pid != first.pid
        await bridge.close()
        assert not bridge.running()
    asyncio.run(asyncio.wait_for(run(), 5))


def test_cancel_during_native_attachment(mode, monkeypatch):
    async def run():
        started = asyncio.Event()
        loop = asyncio.get_running_loop()
        seen = []

        async def stall(factory, pipe):
            started.set()
            await asyncio.Future()

        original = stdio._Process.attach

        async def capture(self, *fds):
            seen.append(self)
            return await original(self, *fds)

        monkeypatch.setattr(loop, "connect_write_pipe", stall)
        monkeypatch.setattr(stdio._Process, "attach", capture)
        task = asyncio.create_task(stdio.launch("/bin/sleep", "20", cwd=None))
        await started.wait()
        task.cancel()
        with pytest.raises(asyncio.CancelledError):
            await task
        assert seen[0].pidfd is None and seen[0].returncode == -signal.SIGKILL
    asyncio.run(asyncio.wait_for(run(), 5))
