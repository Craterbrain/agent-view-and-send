"""Terminal lifecycle index (native/src/registry.rs). Python keeps the live sessions and their I/O."""
import ctypes as c
import logging
import re
import weakref

from . import chat

log = logging.getLogger(__name__)
NONE = (1 << 64) - 1


def _bindings(lib):
    ptr, key, size, flag, stamp = c.c_void_p, c.c_uint64, c.c_size_t, c.c_bool, c.c_double
    for name, args, result in (
        ("new", (), ptr),
        ("free", (ptr,), None),
        ("update", (ptr, key, flag, flag, stamp, flag, stamp), None),
        ("remove", (ptr, key), None),
        ("running", (ptr,), size),
        ("shared", (ptr,), key),
        ("expired", (ptr, stamp, stamp, stamp, c.POINTER(key), size), size),
    ):
        fn = getattr(lib, f"avs_registry_{name}_v1")
        fn.argtypes, fn.restype = args, result
    return lib


_lib = _bindings(chat._lib)


def expired(session, now, idle, keep):
    if session.clients:
        return False
    if session.exit_code is None:
        return now - session.last_client > idle
    return now - max(session.ended_at, session.last_client) > keep


class Registry:
    """One index per host, keyed by the 12-hex-digit session ID, in insertion order.
    All calls are synchronous on the owning event loop."""

    def __init__(self):
        self.handle = _lib.avs_registry_new_v1()
        self.release = weakref.finalize(self, _lib.avs_registry_free_v1, self.handle)

    @staticmethod
    def _key(s):
        if not re.fullmatch("[0-9a-f]{12}", s.id):
            raise ValueError(f"unsupported terminal session ID {s.id!r}")
        return int(s.id, 16)

    def update(self, s):
        _lib.avs_registry_update_v1(self.handle, self._key(s), s.shared, bool(s.clients),
                                    s.last_client, s.exit_code is not None, s.ended_at)

    def remove(self, s):
        _lib.avs_registry_remove_v1(self.handle, self._key(s))

    def running(self, sessions):
        return _lib.avs_registry_running_v1(self.handle)

    def shared(self, sessions):
        key = _lib.avs_registry_shared_v1(self.handle)
        s = sessions.get(f"{key:012x}") if key != NONE else None
        if key != NONE and not (s and s.shared and s.exit_code is None):
            log.warning("Terminal index named a stale shared session")
            return None
        return s

    def due(self, sessions, now, idle, keep):
        out = (c.c_uint64 * len(sessions))()
        count = _lib.avs_registry_expired_v1(self.handle, now, idle, keep, out, len(out))
        due = [f"{key:012x}" for key in out[:min(count, len(out))]]
        # Expiry ends real processes: close only what the live session confirms.
        safe = [sid for sid in due if sid in sessions and expired(sessions[sid], now, idle, keep)]
        if count > len(out) or len(safe) != len(due):
            log.warning("Terminal index proposed an expiry the live sessions do not confirm")
        return safe
