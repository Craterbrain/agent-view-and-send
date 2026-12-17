"""Bounded terminal checkpoint I/O, compatible with existing .vt.gz and .json pairs."""
import contextlib
import gzip
import json
from pathlib import Path
import tempfile

CHUNK = 64 << 10
NOTE = "\r\n\x1b[2m── AVS restarted · this session was resumed ──\x1b[0m\r\n".encode()


@contextlib.contextmanager
def _stage(directory):
    # Private from creation. Keep the previous checkpoint on formatting or disk errors.
    file = tempfile.NamedTemporaryFile(dir=directory, delete=False)
    try:
        with file:
            yield file
    finally:
        Path(file.name).unlink(missing_ok=True)


def save(directory, metadata, write_history):
    sid = metadata["id"]
    with _stage(directory) as vt, _stage(directory) as info:
        with gzip.GzipFile(filename="", fileobj=vt, mode="wb", compresslevel=6, mtime=0) as out:
            write_history(out)
        info.write(json.dumps(metadata).encode())
        vt.close()
        info.close()
        Path(vt.name).replace(directory / f"{sid}.vt.gz")
        Path(info.name).replace(directory / f"{sid}.json")


def history(path):
    """Validate the gzip stream before replay and match the original rstrip exactly."""
    with gzip.open(path, "rb") as src:
        # A suffix of CR/LF bytes can span arbitrarily many chunks. Record its
        # start instead of buffering it. Rewind the same file to replay.
        end = pos = 0
        while block := src.read(CHUNK):
            trimmed = block.rstrip(b"\r\n")
            if trimmed:
                end = pos + len(trimmed)
            pos += len(block)
        src.rewind()
        while end:
            block = src.read(min(CHUNK, end))
            if not block:
                raise EOFError("Short terminal checkpoint")
            end -= len(block)
            yield block
    yield NOTE
