#!/usr/bin/env python3
"""Claude Code PostToolUse hook for AVS Code terminals: tells the session host what a tool just did, so the phone can draw it
inline (an image Claude read, for now). Only active in sessions AVS started (AVS_TERM_SESSION is set); silent otherwise and
on any error, so it never gets in Claude's way. AVS passes it to `claude --settings`, never into the user's own settings."""
import json
import os
import sys
import urllib.request
from pathlib import Path


def main():
    sid = os.environ.get("AVS_TERM_SESSION")
    if not sid:
        return
    try:
        ev = json.load(sys.stdin)
        cfg = json.loads((Path(os.environ.get("AVS_CONFIG", Path.home() / ".config/avs/config.json"))).read_text())
        body = {"tool": ev.get("tool_name"), "input": ev.get("tool_input") or {}, "cwd": ev.get("cwd") or "",
                "session_id": ev.get("session_id") or ""}
        req = urllib.request.Request(f"http://127.0.0.1:{cfg.get('port', 8787)}/api/term/{sid}/event", data=json.dumps(body).encode(),
                                     method="POST", headers={"X-AVS-Token": cfg["token"], "Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=3).read()
    except Exception:
        pass


if __name__ == "__main__":
    main()
