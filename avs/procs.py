"""The processes a chat's Claude Code has started (its Bash commands, background tasks, servers), for AVS Code's running
processes sheet: what each is, how long it has run, CPU and memory, and a way to stop one. Read from /proc; only
descendants of that chat's own `claude` process are ever listed or signalled."""
from __future__ import annotations

import os
import signal
import time
from pathlib import Path

_HZ = os.sysconf("SC_CLK_TCK")
_PAGE = os.sysconf("SC_PAGE_SIZE")


def _stat(pid: int) -> tuple[int, int, int, int] | None:
    """(ppid, utime+stime ticks, start ticks, rss pages) of a process, or None."""
    try:
        raw = Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return None
    f = raw[raw.rindex(")") + 2:].split()                 # after "pid (comm) "
    return int(f[1]), int(f[11]) + int(f[12]), int(f[19]), int(f[21])


def _cmd(pid: int) -> str:
    try:
        parts = [a.decode(errors="replace") for a in Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0") if a]
    except OSError:
        return ""
    return " ".join(parts)


def _children() -> dict[int, list[int]]:
    kids: dict[int, list[int]] = {}
    for d in os.listdir("/proc"):
        if d.isdigit():
            st = _stat(int(d))
            if st:
                kids.setdefault(st[0], []).append(int(d))
    return kids


def descendants(root: int) -> list[tuple[int, int]]:
    """(pid, depth) of every process under root, parents before their children."""
    kids, out, stack = _children(), [], [(root, 0)]
    while stack:
        pid, depth = stack.pop()
        for k in sorted(kids.get(pid, []), reverse=True):
            out.append((k, depth + 1))
            stack.append((k, depth + 1))
    return out


def claude_pid(sid: str, known: int | None) -> int | None:
    """The chat's `claude` process: the one AVS runs, else one started with this session id on the PC."""
    if known and Path(f"/proc/{known}").exists():
        return known
    for d in os.listdir("/proc"):
        if d.isdigit() and sid in _cmd(int(d)) and "claude" in _cmd(int(d)).split(" ")[0]:
            return int(d)
    return None


def is_command(cmd: str) -> bool:
    """A shell Claude Code started for a Bash command (foreground or background), not one of its own helpers (an MCP
    server, say): it runs from Claude Code's shell snapshot."""
    return "/shell-snapshots/" in cmd


def shown(cmd: str) -> str:
    """What to show for a command: Claude Code wraps each one as `zsh -c source <snapshot> ... && eval '<command>' &&
    pwd -P >| ...`; this gives back <command> (its quotes undone), or cmd as it is."""
    import re
    if "/shell-snapshots/" not in cmd:
        return cmd
    m = re.search(r"&& eval '(.*)'(?: < /dev/null)? && pwd -P", cmd, re.S)
    return m.group(1).replace("'\"'\"'", "'").strip() if m else cmd


def listing(root: int) -> list[dict]:
    """Every command this chat's Claude Code is running and what each started; helpers it keeps (MCP servers) are left
    out. A command's own shell is listed as the command, at depth 1."""
    uptime = float(Path("/proc/uptime").read_text().split()[0])
    out = []
    inside = 0                                            # depth of the command subtree being walked (0: none)
    for pid, depth in descendants(root):
        if depth == 1:
            inside = 1 if is_command(_cmd(pid)) else 0
        if not inside:
            continue
        st = _stat(pid)
        cmd = _cmd(pid)
        if not st or not cmd:
            continue
        age = max(0.0, uptime - st[2] / _HZ)
        out.append({"pid": pid, "depth": depth, "command": shown(cmd)[:400], "seconds": int(age),
                    "cpu": round(100 * (st[1] / _HZ) / age, 1) if age > 0 else 0.0, "mb": round(st[3] * _PAGE / 1048576, 1)})
    return out


def stop(root: int, pid: int) -> bool:
    """SIGTERM to pid and everything under it, only when pid is under root."""
    tree = dict(descendants(root))
    if pid not in tree:
        return False
    for p in [pid] + [q for q, _ in descendants(pid)]:
        try:
            os.kill(p, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass
    return True
