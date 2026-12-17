"""Nonblocking terminal I/O. One event loop owns each master descriptor."""
import asyncio
import ctypes as c
import os
import threading

from . import chat

CHUNK = 64 << 10
LIMIT = 256 << 10
_local = threading.local()


def _bindings(lib):
    for name, args in (
        ("read", (c.c_int, c.c_void_p, c.c_size_t)),
        ("write", (c.c_int, c.c_char_p, c.c_size_t)),
        ("size", (c.c_int, c.POINTER(c.c_ushort), c.c_bool)),
    ):
        fn = getattr(lib, f"avs_pty_{name}_v1")
        fn.argtypes, fn.restype = args, c.c_ssize_t
    return lib


_lib = _bindings(chat._lib)


def _check(n):
    if n < 0:
        raise OSError(-n, os.strerror(-n))
    return n


def read(fd):
    if not hasattr(_local, "buf"):
        _local.buf = c.create_string_buffer(CHUNK)
    buf = _local.buf
    return buf[:_check(_lib.avs_pty_read_v1(fd, buf, CHUNK))]


def write(fd, data):
    return _check(_lib.avs_pty_write_v1(fd, data, len(data)))


def resize(fd, size):
    """size is (rows, cols, xpixel, ypixel)."""
    _check(_lib.avs_pty_size_v1(fd, (c.c_ushort * 4)(*size), True))


class Writer:
    """Retain only unwritten bytes. Pause the phone reader during a large paste."""

    def __init__(self, fd):
        self.fd = fd
        self.loop = asyncio.get_running_loop()
        self.pending = bytearray()
        self.lock = asyncio.Lock()
        self.drained = asyncio.Event()
        self.drained.set()

    def close(self):
        if self.fd >= 0:
            if self.pending:
                self.loop.remove_writer(self.fd)
            self.fd = -1
            self.pending.clear()
            self.drained.set()

    def _send(self, data):
        try:
            return write(self.fd, data)
        except BlockingIOError:
            return 0
        except OSError:
            self.close()
            return 0

    def _writable(self):
        if not self.pending:
            return
        n = self._send(bytes(memoryview(self.pending)[:CHUNK]))
        if self.fd < 0:
            return
        del self.pending[:n]
        if not self.pending:
            self.loop.remove_writer(self.fd)
            self.drained.set()

    def submit(self, data):
        if self.fd < 0 or len(self.pending) + len(data) > LIMIT:
            return False
        if self.pending:
            self.pending.extend(data)
            return True
        sent = self._send(data)
        if self.fd < 0:
            return False
        if sent < len(data):
            self.pending.extend(memoryview(data)[sent:])
            self.drained.clear()
            self.loop.add_writer(self.fd, self._writable)
        return True

    async def send(self, data):
        # Preserve a paste as one operation even with multiple phones attached.
        async with self.lock:
            for offset in range(0, len(data), CHUNK):
                if not self.drained.is_set():
                    await asyncio.wait_for(self.drained.wait(), 30)
                if not self.submit(data[offset:offset + CHUNK]):
                    raise BrokenPipeError("Terminal input closed")
