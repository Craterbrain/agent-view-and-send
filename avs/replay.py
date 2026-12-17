"""Per-terminal byte history in a native circular buffer (native/src/ring.rs)."""
import ctypes as c
import weakref

from . import chat


def _bindings(lib):
    ptr, size = c.c_void_p, c.c_size_t
    for name, args, result in (
        ("new", (), ptr),
        ("free", (ptr,), None),
        ("append", (ptr, c.c_char_p, size, size), size),
        ("read", (ptr, size, ptr, size), c.c_bool),
    ):
        fn = getattr(lib, f"avs_ring_{name}_v1")
        fn.argtypes, fn.restype = args, result
    return lib


_lib = _bindings(chat._lib)


class Ring:
    def __init__(self):
        self.size = 0
        self.handle = _lib.avs_ring_new_v1()
        self.release = weakref.finalize(self, _lib.avs_ring_free_v1, self.handle)

    def append(self, data, limit):
        """Keep at most limit bytes, dropping the oldest. Returns the retained length."""
        self.size = _lib.avs_ring_append_v1(self.handle, data, len(data), limit)
        return self.size

    def read(self, offset, length):
        if offset < 0 or length < 0 or offset + length > self.size:
            raise IndexError("Outside replay buffer")
        buf = c.create_string_buffer(length)
        if not _lib.avs_ring_read_v1(self.handle, offset, buf, length):
            raise RuntimeError("Native terminal read failed")
        return memoryview(buf).cast("B")

    def __bytes__(self):
        return bytes(self.read(0, self.size))
