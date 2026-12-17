"""Measure checkpoint memory in fresh processes with synthetic VT data only."""
import ctypes
import gzip
import hashlib
import json
from pathlib import Path
import resource
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from avs import termstate

BLOCK = (b"\x1b[32mterminal output\x1b[0m\r\n" * 3000)[:65536]
COUNT = 512
META = {"id": "sample", "end": len(BLOCK) * COUNT}


def worker(directory, stage, mode):
    path = directory / "sample.vt.gz"
    digest = hashlib.sha256()
    if stage == "save":
        # Model the contiguous buffer returned by Ghostty's VT formatter.
        buf = ctypes.create_string_buffer(META["end"])
        base = ctypes.addressof(buf)
        for i in range(COUNT):
            ctypes.memmove(base + i * len(BLOCK), BLOCK, len(BLOCK))

        def write_history(out):
            for offset in range(0, len(buf), termstate.CHUNK):
                out.write(ctypes.string_at(base + offset, min(len(buf) - offset, termstate.CHUNK)))
    started = time.perf_counter()
    if stage == "save":
        if mode == "legacy":
            hist = ctypes.string_at(base, len(buf))
            path.write_bytes(gzip.compress(hist, 6))
            (directory / "sample.json").write_text(json.dumps(META))
        else:
            termstate.save(directory, META, write_history)
    elif mode == "legacy":
        hist = gzip.decompress(path.read_bytes())
        digest.update(hist.rstrip(b"\r\n") + termstate.NOTE)
    else:
        for part in termstate.history(path):
            digest.update(part)
    print(json.dumps(dict(mode=mode, stage=stage, peak_mib=round(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024, 2),
                          seconds=round(time.perf_counter() - started, 3), digest=digest.hexdigest())))


def compare(root):
    expected = hashlib.sha256()
    for _ in range(COUNT):
        expected.update(BLOCK)
    for stage in ("save", "restore"):
        for mode in ("legacy", "stream"):
            result = json.loads(subprocess.check_output([sys.executable, __file__, root, stage, mode]))
            value = result.pop("digest")
            if stage == "save":
                with gzip.open(root / "sample.vt.gz", "rb") as src:
                    if hashlib.file_digest(src, "sha256").digest() != expected.digest():
                        raise RuntimeError("Checkpoint contents differ")
            elif value != expected.hexdigest():
                raise RuntimeError("Restore contents differ")
            print(result)
        expected.update(termstate.NOTE)


if __name__ == "__main__":
    if len(sys.argv) > 1:
        worker(Path(sys.argv[1]), *sys.argv[2:])
    else:
        with tempfile.TemporaryDirectory() as directory:
            compare(Path(directory))
