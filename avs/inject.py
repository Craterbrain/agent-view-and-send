"""Typing a message into a Claude Code session that is already running elsewhere on this PC (a background session, which
the Claude app or a terminal may also be attached to).

Claude Code has no command for "send this text to session X", but `claude attach <id>` opens a background session's own
terminal UI. We run it in a pseudo-terminal, paste the text (bracketed paste, so line breaks stay inside one message),
press Enter, and close our client again; the session keeps running and takes the text exactly as if it had been typed at
the PC. The reply reaches the phone through the transcript, as for any other chat.
"""
import json
import os
import re
import pty
import select
import shutil
import signal
import subprocess
import time


def running_sessions(binary: str = "claude") -> list[dict]:
    """Interactive and background sessions Claude Code knows are running (claude agents --json)."""
    try:
        out = subprocess.run([binary, "agents", "--json"], capture_output=True, text=True, timeout=20).stdout
        return json.loads(out or "[]")
    except (OSError, ValueError, subprocess.TimeoutExpired):
        return []


def background_id(session_id: str, binary: str = "claude") -> str | None:
    """The short id `claude attach` takes, for a running background session with this transcript id."""
    for s in running_sessions(binary):
        if s.get("sessionId") == session_id and s.get("kind") == "background" and s.get("id"):
            return s["id"]
    return None


def _drain(fd: int, seconds: float) -> bytes:
    """Reads what the terminal UI draws for a while (it must be read, or the UI blocks on a full pty)."""
    out, end = b"", time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if r:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            out += chunk
    return out


# Control characters other than newline and tab never reach the terminal: a pasted Ctrl-C, ESC (which could end the
# bracketed paste early), DEL or a C1 control (U+0080-U+009F, e.g. CSI) would act on the UI instead of being text.
CONTROL = re.compile("[\x00-\x08\x0b-\x1f\x7f\x80-\x9f]")


def clean(text: str) -> str:
    return CONTROL.sub("", text.replace("\r\n", "\n").replace("\r", "\n"))


def _write_all(fd: int, data: bytes, timeout: float = 20.0):
    """Writes to the terminal in pieces while reading what it draws, so neither side can block the other."""
    end = time.time() + timeout
    while data:
        if time.time() > end:
            raise TimeoutError("the session did not take the text")
        _, w, _ = select.select([], [fd], [], 0.1)
        if w:
            n = os.write(fd, data[:4096])
            data = data[n:]
        _drain(fd, 0.02)


def type_into(short_id: str, text: str, binary: str = "claude", settle: float = 4.0) -> None:
    """Blocking: attaches, pastes text, presses Enter, detaches. Raises if attaching fails. The caller confirms the
    message arrived (it shows up in the session's transcript); this cannot see the UI's state well enough to know."""
    binary = shutil.which(binary) or binary
    pid, fd = pty.fork()
    if pid == 0:                                          # the child: the attach client, in a terminal of its own
        os.environ["TERM"] = "xterm-256color"
        os.environ.setdefault("COLUMNS", "120")
        os.environ.setdefault("LINES", "40")
        try:
            os.execvp(binary, [binary, "attach", short_id])
        finally:
            os._exit(127)
    try:
        import fcntl
        import struct
        import termios
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        seen = _drain(fd, settle)                         # the UI draws itself
        done, status = os.waitpid(pid, os.WNOHANG)
        if done:
            raise RuntimeError("could not open the session: " + seen.decode(errors="replace")[-300:])
        _write_all(fd, b"\x1b[200~" + clean(text).encode() + b"\x1b[201~")
        _drain(fd, 0.6)
        _write_all(fd, b"\r")
        _drain(fd, 1.5)
    finally:
        try:
            with_timeout_kill(pid)
        finally:
            os.close(fd)


def with_timeout_kill(pid: int):
    """Closes our attach client (SIGHUP, as when a terminal closes); the session itself keeps running."""
    for sig, wait in ((signal.SIGHUP, 2.0), (signal.SIGTERM, 2.0), (signal.SIGKILL, 1.0)):
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            break
        end = time.time() + wait
        while time.time() < end:
            done, _ = os.waitpid(pid, os.WNOHANG)
            if done:
                return
            time.sleep(0.1)
    with_deadline = time.time() + 5                       # never wait forever on a client stuck in the kernel
    while time.time() < with_deadline:
        try:
            if os.waitpid(pid, os.WNOHANG)[0]:
                return
        except ChildProcessError:
            return
        time.sleep(0.1)
