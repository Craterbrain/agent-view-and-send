#!/usr/bin/env python3
"""Claude Code hook: send a prompt that would wait on this PC to the AVS app, and answer it from there.

Wired in ~/.claude/settings.json for two events:
  PermissionRequest            a permission prompt is about to show (in bypass mode only the few things that still ask)
  PreToolUse, AskUserQuestion  Claude asks the person a question

It posts the prompt to the local AVS server and waits. The answer from the phone becomes the hook's decision; "Answer on
PC", no answer within AVS_CLAUDE_WAIT seconds (default 900), or AVS not running all end the hook with no output, and
Claude Code then shows its own prompt as usual. Standard library only; never fails Claude Code (exit 0 on any error).
"""
import json
import os
import signal
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

CONFIG = Path.home() / ".config/avs/config.json"
WAIT = float(os.environ.get("AVS_CLAUDE_WAIT", "900"))


def server():
    cfg = json.loads(CONFIG.read_text())
    return f"http://127.0.0.1:{cfg.get('port', 8787)}", cfg["token"]


def call(base, token, method, path, body=None, timeout=10):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + path, data=data, method=method,
                                 headers={"X-AVS-Token": token, "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read() or b"{}")


def describe(tool, inp):
    """A short title and the details a person needs to decide."""
    inp = inp if isinstance(inp, dict) else {}
    if tool == "Bash":
        return "run a command?", "\n".join(x for x in (inp.get("description", ""), inp.get("command", "")) if x)
    if tool in ("Edit", "Write", "NotebookEdit", "Read"):
        return f"{tool.lower()} a file?", str(inp.get("file_path") or inp.get("notebook_path") or "")
    if tool == "WebFetch":
        return "fetch a web page?", str(inp.get("url", ""))
    detail = json.dumps(inp, indent=1, ensure_ascii=False)
    return f"use {tool}?", detail[:3000]


def main():
    if os.environ.get("AVS_CODE") == "1":
        return                                           # a chat AVS Code runs: it answers its own prompts
    ev = json.load(sys.stdin)
    # While the hook waits, Claude Code shows no prompt of its own: only sessions run in bypass mode (the person is away,
    # driving it from the phone) are forwarded, unless AVS_CLAUDE_ALWAYS=1
    if ev.get("permission_mode") != "bypassPermissions" and os.environ.get("AVS_CLAUDE_ALWAYS") != "1":
        return
    event, tool, inp = ev.get("hook_event_name"), ev.get("tool_name", ""), ev.get("tool_input") or {}
    where = Path(ev.get("cwd") or ".").name
    session = str(ev.get("session_id") or "")
    if event == "PermissionRequest":
        title, detail = describe(tool, inp)
        prompt = {"kind": "permission", "title": title, "detail": detail, "where": where, "session": session}
    elif event == "PreToolUse" and tool == "AskUserQuestion":
        if inp.get("answers"):
            return                                       # already answered
        prompt = {"kind": "question", "questions": inp.get("questions") or [], "where": where, "session": session}
    else:
        return

    base, token = server()
    pid = call(base, token, "POST", "/api/claude/ask", prompt)["id"]

    def cancel(*_):
        try:
            call(base, token, "DELETE", f"/api/claude/{pid}", timeout=3)
        finally:
            os._exit(0)
    signal.signal(signal.SIGTERM, cancel)
    signal.signal(signal.SIGINT, cancel)

    end = time.time() + WAIT
    answer = None
    while time.time() < end:
        try:
            r = call(base, token, "GET", f"/api/claude/wait/{pid}?s={min(25, max(1, end - time.time())):.0f}", timeout=40)
        except (urllib.error.URLError, OSError):
            time.sleep(3)                                # AVS restarting: try again until the deadline
            continue
        if r.get("state") == "answered":
            answer = r["answer"]
            break
        if r.get("state") == "gone":
            return
    if answer is None:
        cancel()
    if answer.get("pc"):
        return

    if event == "PermissionRequest":
        if answer.get("allow"):
            decision = {"behavior": "allow"}
        else:
            decision = {"behavior": "deny", "message": "Denied from the phone (AVS)." + (f" {answer['note']}" if answer.get("note") else "")}
        out = {"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}}
    else:
        out = {"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "allow",
                                      "permissionDecisionReason": "Answered from the phone (AVS)",
                                      "updatedInput": {**inp, "answers": answer.get("answers", {})}}}
    print(json.dumps(out))


if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass                                             # never block Claude Code: its own prompt shows instead
    sys.exit(0)
