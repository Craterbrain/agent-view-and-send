"""Offline chunked TLS upload and verified download through the Rust test server."""
import hashlib
import http.client
import json
import os
from pathlib import Path
import secrets
import ssl
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from avs import core
from native.listener_replay import launch


def run(root):
    core.CONFIG = root / "config.json"
    cfg = dict(root=str(root), token=secrets.token_urlsafe(24))
    core.root_of(cfg)
    cert, _ = core.tls_files(cfg)
    cfg["tls_dir"] = str(cert.parent)
    context = ssl.create_default_context(cafile=str(cert))
    context.check_hostname = False
    headers = {"Cookie": "avs=" + cfg["token"]}
    block = os.urandom(65536)
    size = 32 << 20
    expected = hashlib.sha256()

    def body():
        yield b'--test\r\nContent-Disposition: form-data; name="files"; filename="sample.bin"\r\nContent-Type: application/octet-stream\r\n\r\n'
        for _ in range(size // len(block)):
            expected.update(block)
            yield block
        yield b"\r\n--test--\r\n"

    with launch("rust", cfg) as (port, pid):
        def memory(field):
            for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith(field + ":"):
                    return round(int(line.split()[1]) / 1024, 2)

        def connect():
            return http.client.HTTPSConnection("127.0.0.1", port, context=context, timeout=15)

        client = connect()
        client.request("GET", "/api/ping", headers=headers)
        with client.getresponse() as res:
            if res.status != 200:
                raise RuntimeError("Pairing failed")
            res.read()
        client.close()
        start = time.monotonic()
        warm = memory("VmRSS")
        client = connect()
        client.request("POST", "/api/upload", body(), dict(headers, **{"Content-Type": "multipart/form-data; boundary=test"}),
                       encode_chunked=True)
        with client.getresponse() as res:
            if res.status != 200 or json.load(res)["saved"] != ["sample.bin"]:
                raise RuntimeError(f"Upload failed ({res.status})")
        client.close()
        uploaded = time.monotonic()
        received = hashlib.sha256()
        client = connect()
        client.request("GET", "/api/files/inbox/sample.bin", headers=headers)
        with client.getresponse() as res:
            if res.status != 200:
                raise RuntimeError("Download failed")
            while data := res.read(65536):
                received.update(data)
        client.close()
        if received.digest() != expected.digest():
            raise RuntimeError("Transfer mismatch")
        print("32 MiB verified, warm MiB", warm, "peak MiB", memory("VmHWM"),
              "upload seconds", round(uploaded-start, 3), "download seconds", round(time.monotonic()-uploaded, 3))


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        run(Path(folder))
