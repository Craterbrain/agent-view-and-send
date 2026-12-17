"""AVS Code's own inbox (~/AVS/code-inbox): photos and files sent from AVS Code's chats and terminals, apart from AVS's
inbox. It cleans itself: a file stays while a chat AVS Code still keeps refers to it (the same week, or 20 hours before
the newest chat, as the list), or while it is newer than that; anything else is removed."""
from __future__ import annotations

import contextlib
import json
import time
from pathlib import Path

from . import claudecode

NAME = "code-inbox"


def folder(root: Path) -> Path:
    d = root / NAME
    d.mkdir(parents=True, exist_ok=True)
    return d


def clean(root: Path, keep_days: float = 7, keep_hours: float = 20) -> list[str]:
    """Removes what no kept chat needs any more; returns the names removed."""
    d = root / NAME
    if not d.is_dir():
        return []
    kept = claudecode.Transcripts().sessions(keep_days=keep_days, keep_hours=keep_hours)
    now = time.time()
    newest = max((s["updated"] for s in kept), default=now)
    cutoff = min(now - keep_days * 86400, newest - keep_hours * 3600)
    old = [f for f in d.iterdir() if f.is_file() and f.stat().st_mtime < cutoff]
    if not old:
        return []
    # Each old file is looked for by its full name in the kept chats' transcripts (names can have spaces, "photo (2).png",
    # so no pattern guesses where a name ends); the transcripts are JSON, so the escaped spelling counts too.
    wanted = {f.name: (f"{NAME}/{f.name}".encode(), json.dumps(f"{NAME}/{f.name}")[1:-1].encode()) for f in old}
    used: set[str] = set()
    for s in kept:
        p = claudecode.transcript(s["id"])
        if not p or len(used) == len(wanted):
            continue
        with contextlib.suppress(OSError):
            data = p.read_bytes()
            used.update(n for n, forms in wanted.items() if n not in used and any(x in data for x in forms))
    gone = []
    for f in old:
        if f.name not in used:
            with contextlib.suppress(OSError):
                f.unlink()
                gone.append(f.name)
    return gone
