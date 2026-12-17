"""Shared Linux process supervision for chat providers and interactive terminals."""
import asyncio
import contextlib
import ctypes as c
import errno
import logging
import os

from . import chat

log = logging.getLogger(__name__)
READ_AHEAD = 512 << 10  # Independent of the maximum JSON record size.


def _bindings(lib):
    lib.avs_launch_v1.argtypes = (c.c_char_p, c.c_size_t, c.POINTER(c.c_int))
    lib.avs_launch_v1.restype = c.c_int
    lib.avs_stop_v1.argtypes = (c.c_int, c.c_bool)
    lib.avs_stop_v1.restype = c.c_int
    lib.avs_reap_v1.argtypes = (c.c_int, c.POINTER(c.c_int))
    lib.avs_reap_v1.restype = c.c_int
    lib.avs_terminal_v1.argtypes = (c.c_char_p, c.c_size_t, c.POINTER(c.c_ushort), c.POINTER(c.c_int))
    lib.avs_terminal_v1.restype = c.c_int
    return lib


_lib = _bindings(chat._lib)


def _spec(argv, cwd, env):
    fields = [os.fsencode(cwd) if cwd is not None else b"", str(len(argv)).encode()]
    fields.extend(os.fsencode(arg) for arg in argv)
    for key, value in (os.environ if env is None else env).items():
        name = os.fsencode(key)
        if not name or b"=" in name:
            raise ValueError("illegal environment variable name")
        fields.append(name + b"=" + os.fsencode(value))
    if any(b"\0" in field for field in fields):
        raise ValueError("embedded null byte")
    return b"\0".join(fields)


class Child:
    """The event loop watches the Linux pidfd. Rust signals and reaps that same child."""
    returncode = None
    stdin = None

    def __init__(self, lib, pid, pidfd):
        self.lib = lib
        self.pid = pid
        self.pidfd = pidfd
        self.loop = asyncio.get_running_loop()
        self.exited = self.loop.create_future()

    def poll(self):
        return self.returncode

    def _reap(self):
        if self.pidfd is None:
            return
        status = c.c_int()
        err = self.lib.avs_reap_v1(self.pidfd, c.byref(status))
        if err == errno.EAGAIN:
            return
        self.loop.remove_reader(self.pidfd)
        os.close(self.pidfd)
        self.pidfd = None
        if self.stdin:
            self.stdin.close()
        if err:
            log.error("Child exit status unavailable: %s", os.strerror(err))
        self.returncode = 255 if err else status.value
        self.exited.set_result(self.returncode)

    def _signal(self, force):
        if self.pidfd is not None:
            err = self.lib.avs_stop_v1(self.pidfd, force)
            if err and err != errno.ESRCH:
                raise OSError(err, os.strerror(err))

    def terminate(self):
        self._signal(False)

    def kill(self):
        self._signal(True)

    async def wait(self):
        return await asyncio.shield(self.exited)


class _Process(Child):
    async def attach(self, write_fd, read_fd):
        self.stdout = asyncio.StreamReader(limit=READ_AHEAD)
        # No await between spawn and registration. Never retry a launch that
        # might have executed, even when attaching a pipe fails.
        try:
            self.loop.add_reader(self.pidfd, self._reap)
        except BaseException:
            self.kill()
            os.close(write_fd)
            os.close(read_fd)
            os.close(self.pidfd)
            os.waitpid(self.pid, 0)
            raise
        reader = writer = transport = None
        try:
            reader = os.fdopen(read_fd, "rb", buffering=0)
            writer = os.fdopen(write_fd, "wb", buffering=0)
            transport, _ = await self.loop.connect_read_pipe(lambda: asyncio.StreamReaderProtocol(self.stdout), reader)
            pipe, protocol = await self.loop.connect_write_pipe(asyncio.streams.FlowControlMixin, writer)
            self.stdin = asyncio.StreamWriter(pipe, protocol, None, self.loop)
            if self.returncode is not None:
                self.stdin.close()
            return self
        except BaseException:
            self.kill()
            if transport:
                transport.close()
            elif reader:
                reader.close()
            else:
                os.close(read_fd)
            if writer:
                writer.close()
            else:
                os.close(write_fd)
            await self.wait()
            raise


async def launch(*argv: str, cwd: str | None, env: dict | None = None):
    """Spawn a provider CLI with stdin and stdout pipes. A failure is never retried: it may have executed."""
    spec = _spec(argv, cwd, env)
    handles = (c.c_int * 4)()
    err = _lib.avs_launch_v1(spec, len(spec), handles)
    if err:
        raise OSError(err, os.strerror(err), argv[0])
    pid, write_fd, read_fd, pidfd = handles
    return await _Process(_lib, pid, pidfd).attach(write_fd, read_fd)


async def stop(proc, grace=5):
    if not proc or proc.returncode is not None:
        return
    with contextlib.suppress(BrokenPipeError, ConnectionResetError):
        proc.stdin.close()
    with contextlib.suppress(ProcessLookupError):
        proc.terminate()
    try:
        await asyncio.wait_for(proc.wait(), grace)
    except asyncio.TimeoutError:
        with contextlib.suppress(ProcessLookupError):
            proc.kill()
        await asyncio.wait_for(proc.wait(), 5)


def terminal(argv, cwd, env, size):
    """Start argv on a new PTY as its session leader. Returns (nonblocking master fd, Child)."""
    loop = asyncio.get_running_loop()
    spec = _spec(argv, cwd, env)
    handles = (c.c_int * 3)()
    win = (c.c_ushort * 4)(*size)
    err = _lib.avs_terminal_v1(spec, len(spec), win, handles)
    if err:
        raise OSError(err, os.strerror(err), argv[0] if argv else None)
    pid, master, pidfd = handles
    child = Child(_lib, pid, pidfd)
    try:
        loop.add_reader(pidfd, child._reap)
    except BaseException:
        child.kill()
        os.close(master)
        os.close(pidfd)
        os.waitpid(pid, 0)
        raise
    return master, child
