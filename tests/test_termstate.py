import asyncio
import gzip
import json
import os
import stat

import pytest

from avs import ptyio, termstate


@pytest.mark.parametrize("suffix", [b"", b"\n", b"\r\n" * 100000])
def test_stream_round_trip(tmp_path, suffix):
    payload = (bytes(range(256)) * 256 + b"\n" * 140000 + b"last") + suffix
    meta = {"id": "abcd", "end": len(payload)}
    termstate.save(tmp_path, meta, lambda f: f.write(payload))
    path = tmp_path / "abcd.vt.gz"
    assert gzip.decompress(path.read_bytes()) == payload
    assert json.loads((tmp_path / "abcd.json").read_bytes()) == meta
    assert all(stat.S_IMODE(p.stat().st_mode) == 0o600 for p in tmp_path.iterdir())
    parts = list(termstate.history(path))
    assert max(map(len, parts)) <= termstate.CHUNK
    assert b"".join(parts) == payload.rstrip(b"\r\n") + termstate.NOTE


def test_bad_checkpoint_and_failed_save(tmp_path):
    data = gzip.compress(b"old" * 100000)
    path = tmp_path / "test.vt.gz"
    path.write_bytes(data)
    meta = tmp_path / "test.json"
    meta.write_bytes(b"old")
    def broken(out):
        out.write(b"new")
        raise OSError("simulated formatter failure")
    with pytest.raises(OSError):
        termstate.save(tmp_path, {"id": "test"}, broken)
    assert set(tmp_path.iterdir()) == {path, meta}
    assert path.read_bytes() == data and meta.read_bytes() == b"old"
    path.write_bytes(data[:-5])
    with pytest.raises(EOFError):
        next(termstate.history(path))


def test_writer_close_and_backpressure():
    async def run():
        r, w = os.pipe2(os.O_NONBLOCK)
        writer = ptyio.Writer(w)
        try:
            with pytest.raises(BlockingIOError):
                ptyio.read(r)
            assert writer.submit(b"\x00abc")
            assert ptyio.read(r) == b"\x00abc"
            while True:
                try:
                    os.write(w, b"x" * 4096)
                except BlockingIOError:
                    break
            task = asyncio.create_task(writer.send(b"y" * (ptyio.LIMIT * 2)))
            await asyncio.sleep(.01)
            assert not task.done() and 0 < len(writer.pending) <= ptyio.CHUNK
            assert not writer.submit(b"x" * ptyio.LIMIT)
            writer.close()
            with pytest.raises(BrokenPipeError):
                await asyncio.wait_for(task, 1)
            assert not writer.pending and not writer.submit(b"late")
        finally:
            writer.close()
            os.close(r)
            os.close(w)
    asyncio.run(run())


def test_overlapping_pastes_are_serialized(monkeypatch):
    import socket
    # Force multiple writable callbacks per chunk independently of kernel pipe size.
    original = ptyio.write
    calls = 0

    def short_write(fd, data):
        nonlocal calls
        calls += 1
        if calls % 4 == 1:
            raise BlockingIOError()
        return original(fd, data[:1801])

    monkeypatch.setattr(ptyio, "write", short_write)

    async def run():
        loop = asyncio.get_running_loop()
        rx, tx = socket.socketpair()
        rx.setblocking(False)
        tx.setblocking(False)
        writer = ptyio.Writer(tx.fileno())
        a = b"first\0" * 30000
        b = b"second\xff" * 30000

        async def consume():
            result = bytearray()
            while len(result) < len(a) + len(b):
                result.extend(await loop.sock_recv(rx, 8192))
            return result

        try:
            _, _, result = await asyncio.gather(writer.send(a), writer.send(b), consume())
            assert result == a + b
            assert not writer.pending
        finally:
            writer.close()
            rx.close()
            tx.close()
    asyncio.run(asyncio.wait_for(run(), 5))


def test_corrupt_history_never_launches(tmp_path, monkeypatch):
    from avs import term
    path = tmp_path / "t.vt.gz"
    path.write_bytes(gzip.compress(b"ignore" * 50000)[:-6])
    monkeypatch.setattr(term.stdio, "terminal", lambda *args: pytest.fail("launched before verification"))

    async def run():
        with pytest.raises(EOFError):
            term.Session("t", "shell", ["unused"], str(tmp_path), None, history=path)
    asyncio.run(run())
