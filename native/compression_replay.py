"""Offline queue round-trip cost for local Claude items. Only print aggregate metrics."""
from collections import deque
from compression import zstd
from pathlib import Path
import statistics
import sys
import time
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from avs import claudecode, events


def workload():
    frames = []
    for p in sorted(claudecode.PROJECTS.glob("*/*.jsonl")):
        if not claudecode.SID.fullmatch(p.stem):
            continue
        with p.open("rb") as f:
            for line, raw in enumerate(f):
                if not raw.endswith(b"\n"):
                    break
                items = claudecode.chat.transcript_items(raw, line, claudecode.items_of)
                if items:
                    frames.append(events.encode({"t": "items", "sid": p.stem, "from": line, "last": line + 1,
                                                 "file": str(p.stat().st_ino), "items": items}))
    return frames


def trial(frames, pack, unpack, threshold):
    backlog = deque()
    total = 0
    start = time.perf_counter()
    for i, frame in enumerate(frames):
        data = pack(frame) if len(frame) >= threshold else frame
        if len(data) >= len(frame):
            data = frame
        total += len(data)
        backlog.append(data)
        if len(backlog) == 128:
            original = frames[i - 127]
            encoded = backlog.popleft()
            if (unpack(encoded) if len(encoded) < len(original) else encoded) != original:
                raise ValueError("frame mismatch")
    for original, encoded in zip(frames[-len(backlog):], backlog, strict=True):
        if (unpack(encoded) if len(encoded) < len(original) else encoded) != original:
            raise ValueError("frame mismatch")
    return total, (time.perf_counter() - start) * 1000


if __name__ == "__main__":
    samples = workload()
    if not samples:
        raise SystemExit("No local transcript items")
    print(len(samples), "one-record events")
    for name, pack, unpack, threshold in [
        ("plain", None, None, sys.maxsize),
        ("zstd-1", lambda b: zstd.compress(b, level=1), zstd.decompress, 0),
        ("zstd-1 >= 1 KiB", lambda b: zstd.compress(b, level=1), zstd.decompress, 1024),
        ("zlib-1 >= 1 KiB", lambda b: zlib.compress(b, level=1), zlib.decompress, 1024),
    ]:
        runs = [trial(samples, pack, unpack, threshold) for _ in range(3)]
        print(name, round(runs[0][0] / 2**20, 2), "MiB cumulative payload",
              round(statistics.median(run[1] for run in runs), 2), "ms median")
