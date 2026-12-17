"""Exercise the Rust chat host over an inherited, private Unix socket pair."""
import argparse
import json
from pathlib import Path
import socket
import subprocess
import sys

root = Path(__file__).resolve().parent
sys.path.insert(0, str(root.parent))
from avs import claudecode


def check(value):
    if not value:
        raise RuntimeError("Native response mismatch")


def run(local):
    host = root / "target/release/avs-chat-host"
    client, peer = socket.socketpair()
    with subprocess.Popen([host], stdin=peer, stdout=peer, env={}) as child, client, peer:
        peer.close()
        client.settimeout(10)
        with client.makefile("rb") as reader:
            def call(request):
                client.sendall(request + b"\n")
                return json.loads(reader.readline())

            check(call(b'{"op":"reconnect"}'))
            status = Path(f"/proc/{child.pid}/status")

            def memory(field):
                return int(next(line for line in status.read_text().splitlines() if line.startswith(field + ":")).split()[1])

            idle = memory("VmRSS")
            check(call(b'{"op":"cutoff","now":1000000,"newest":90000,"days":7,"hours":20}') == 18000)
            check(call(b'{"op":"codex","record":{"id":1,"method":"unknown"}}'))
            check(not call(b'{"op":"claude","record":{"type":"assistant"}}'))
            check(call(b'{"op":"project","line":3,"record":{"type":"user","message":{"content":"hello"}}}') ==
                  [{"kind": "user", "line": 3, "text": "hello", "i": 0, "ts": ""}])
            for i in range(1025):
                check(call(b'{"op":"push","record":{"n":%d}}' % i) == (i < 1024))
            check(call(b'{"op":"pop"}') is None)
            check(call(b'{"op":"reconnect"}') and call(b'{"op":"push","record":{"n":7}}'))
            check(call(b'{"op":"pop"}') == {"n": 7})
            total = fallback = 0
            if local:
                for path in sorted(claudecode.PROJECTS.glob("*/*.jsonl")):
                    if not claudecode.SID.fullmatch(path.stem):
                        continue
                    with path.open("rb") as source:
                        for i, raw in enumerate(source):
                            if not raw.endswith(b"\n") or len(raw) < 4096:
                                continue
                            request = b'{"op":"project","line":%d,"record":' % i + raw.rstrip() + b'}'
                            value = call(request)
                            total += 1
                            if value == {"fallback": True}:
                                fallback += 1
                                continue
                            check(value == claudecode.items_of(i, json.loads(raw)))
            print("Idle KiB", idle, "peak KiB", memory("VmHWM"), "native matches", total-fallback, "fallback", fallback)
        client.shutdown(socket.SHUT_WR)
        check(child.wait(timeout=5) == 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--local", action="store_true", help="Check large Claude records against Python without printing content")
    run(parser.parse_args().local)
