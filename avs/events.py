"""Single-event-loop chat subscriptions. Never wait for one phone in a provider reader."""
import asyncio
import contextlib
import ctypes as c
import json
import logging
import weakref

from anyio import CancelScope

from . import chat

MAX_EVENTS = 1024
MAX_BYTES = 4 << 20
SEND_TIMEOUT = 30
log = logging.getLogger(__name__)


def _bindings(lib):
    ptr, size = c.c_void_p, c.c_size_t
    for name, args, result in (
        ("new", (size, size), ptr),
        ("free", (ptr,), None),
        ("push", (ptr, c.c_char_p, size), c.c_bool),
        ("front", (ptr, c.POINTER(size)), ptr),
        ("pop", (ptr,), None),
    ):
        fn = getattr(lib, f"avs_events_{name}_v1")
        fn.argtypes, fn.restype = args, result
    return lib


_lib = _bindings(chat._lib)


class Subscription:
    """One consumer with a bounded native FIFO. None signals a gap. Reconnect to obtain a fresh snapshot."""
    def __init__(self, *, budget=None):
        self.ready = asyncio.Event()
        self.closed = asyncio.Event()
        self.handle = _lib.avs_events_new_v1(MAX_EVENTS, MAX_BYTES if budget is None else budget)
        self.release = weakref.finalize(self, _lib.avs_events_free_v1, self.handle)

    def close(self):
        self.release()
        self.closed.set()
        self.ready.set()

    def push(self, frame):
        # Rust copies the frame. It refuses an empty frame or one over the count or byte budget.
        if self.closed.is_set():
            return False
        if not _lib.avs_events_push_v1(self.handle, frame, len(frame)):
            self.close()
            return False
        self.ready.set()
        return True

    def _pop(self):
        size = c.c_size_t()
        ptr = _lib.avs_events_front_v1(self.handle, c.byref(size))
        if ptr:
            # No await or other queue operation until the borrowed bytes are copied.
            frame = c.string_at(ptr, size.value)
            _lib.avs_events_pop_v1(self.handle)
            return frame

    async def get(self):
        while not self.closed.is_set():
            if (frame := self._pop()) is not None:
                return frame
            self.ready.clear()
            await self.ready.wait()
        return None


def encode(event):
    return json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode("utf-8", "backslashreplace")


def broadcast(listeners, event):
    if listeners:
        frame = encode(event)
        for sub in tuple(listeners):
            if not sub.push(frame):
                listeners.discard(sub)


@contextlib.contextmanager
def subscribe(listeners):
    sub = Subscription()
    listeners.add(sub)
    try:
        yield sub
    finally:
        listeners.discard(sub)
        sub.close()


async def socket(websocket, listeners, initial, receive, *, ping=False):
    """Run both halves until either exits. Overflow also wakes a blocked send."""
    with subscribe(listeners) as sub:
        async def publish():
            # Replay is already held by the provider. Avoid an extra queued copy
            # and allow a fresh connection to receive even a large pending ask.
            for event in initial:
                await asyncio.wait_for(websocket.send_json(event), SEND_TIMEOUT)
                del event
            initial.clear()
            while True:
                try:
                    frame = await asyncio.wait_for(sub.get(), 15) if ping else await sub.get()
                except asyncio.TimeoutError:
                    frame = b'{"t":"ping"}'
                if frame is None:
                    return
                await asyncio.wait_for(websocket.send_text(frame.decode()), SEND_TIMEOUT)
                del frame

        tasks = [asyncio.create_task(coro) for coro in (publish(), receive(sub), sub.closed.wait())]
        try:
            done, _ = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            retry = sub.closed.is_set() or (tasks[0] in done and not tasks[0].cancelled()
                                             and isinstance(tasks[0].exception(), asyncio.TimeoutError))
        finally:
            # A disconnect may cancel the ASGI scope at the same time as the
            # receive task exits. Finish reaping the socket tasks together.
            with CancelScope(shield=True):
                for task in tasks:
                    task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
        with contextlib.suppress(Exception):
            await asyncio.wait_for(websocket.close(code=1013 if retry else 1000), 5)
