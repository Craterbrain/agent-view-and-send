"""Local restart coordinator. Run outside avs.service so the requesting turn can finish."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from urllib.request import build_opener, ProxyHandler, Request

from websockets.sync.client import connect

from . import claudecode, core


class Blocked(ValueError):
    pass


def service_pid():
    pid = subprocess.check_output(["systemctl", "--user", "show", "avs.service", "-p", "MainPID", "--value"],
                                  text=True, timeout=10).strip()
    if not pid.isdigit() or int(pid) < 1:
        raise Blocked("AVS is not running.")
    return pid


def background_jobs(pid, own):
    """Include detached commands still in AVS's systemd group, even after a turn ended."""
    group = Path(f"/proc/{pid}/cgroup").read_text().split("0::", 1)[1].splitlines()[0]
    if not group.endswith("/avs.service"):
        raise Blocked("Cannot identify the AVS service group.")
    jobs = set()
    for proc in (Path("/sys/fs/cgroup") / group.lstrip("/") / "cgroup.procs").read_text().split():
        try:
            for entry in Path(f"/proc/{proc}/environ").read_bytes().split(b"\0"):
                if entry.startswith(b"CODEX_THREAD_ID="):
                    thread = entry.split(b"=", 1)[1].decode()
                    if thread and thread != own:
                        jobs.add(f"Codex {thread[:12]} has a running command")
        except (FileNotFoundError, ProcessLookupError):
            continue
    return sorted(jobs)


class Local:
    def __init__(self, cfg):
        self.cfg = cfg
        self.base = f"127.0.0.1:{cfg['port']}"
        self.headers = {"Cookie": "avs=" + cfg["token"]}
        self.http = build_opener(ProxyHandler({}))

    def get(self, path):
        with self.http.open(Request("http://" + self.base + path, headers=self.headers), timeout=10) as response:
            return json.load(response)

    def socket(self, path):
        return connect("ws://" + self.base + path, additional_headers=self.headers, proxy=None,
                       open_timeout=8, close_timeout=2, max_size=32 << 20)

    @contextmanager
    def codex(self):
        if not self.get("/api/state")["codex"]:
            yield None
            return
        with self.socket("/codex-ws") as ws:
            yield Codex(ws)

    def claude_snapshot(self):
        with self.socket("/cc-ws") as ws:
            return json.loads(ws.recv(timeout=10))

    def claude_status(self, sid):
        snapshot = self.claude_snapshot()
        chat = next((c for c in snapshot["chats"] if c["sid"] == sid), None)
        if not chat or not chat["running"]:
            raise Blocked("The requesting Claude chat is no longer running in AVS.")
        if sid in snapshot.get("waiting", []):
            raise Blocked("Claude is waiting for a response.")
        return chat["busy"]

    def compact_claude(self, sid):
        data = json.dumps({"sid": sid, "action": "compact"}).encode()
        request = Request("http://" + self.base + "/api/cc/control", data=data,
                          headers={**self.headers, "Content-Type": "application/json"})
        with self.http.open(request, timeout=320) as response:
            result = json.load(response)
        if not result.get("ok") or result.get("sid") != sid or not claudecode.compacted_boundary(sid):
            raise Blocked("Could not confirm a saved Claude summary.")

    def other_work(self, exclude_claude=""):
        reasons = []
        if self.get("/api/state")["claude"]:
            reasons.append("Claude is waiting for a response")
        for term in self.get("/api/term")["sessions"]:
            if term["running"]:
                # Terminal restoration replays the display, but cannot resume an arbitrary program.
                state = "waiting for sudo" if term.get("sudo") else "running, interruption safety unknown"
                reasons.append(f"{term['kind']} terminal {term['id']} is {state}")
        if not shutil.which(self.cfg.get("claude") or "claude"):
            return reasons
        snapshot = self.claude_snapshot()
        for chat in snapshot["chats"]:
            sid = chat["sid"]
            if sid in snapshot.get("waiting", []):
                reasons.append(f"Claude {sid[:12]} is waiting for a response")
            elif chat["busy"]:
                if sid != exclude_claude:
                    reasons.append(f"Claude {sid[:12]} is busy")
            elif chat["running"] and self.get("/api/cc/procs/" + sid)["count"]:
                reasons.append(f"Claude {sid[:12]} has a running command")
        return reasons


class Codex:
    def __init__(self, ws):
        self.ws = ws
        self.number = 0

    def rpc(self, method, params, event=None):
        self.number += 1
        self.ws.send(json.dumps({"id": self.number, "method": method, "params": params}))
        deadline = time.monotonic() + 60
        while True:
            m = json.loads(self.ws.recv(timeout=max(0, deadline - time.monotonic())))
            if m.get("id") == self.number:
                if "error" in m:
                    raise Blocked(m["error"]["message"])
                return m["result"]
            if event:
                event(m)

    def status(self, sid):
        return self.rpc("thread/read", {"threadId": sid, "includeTurns": False})["thread"]["status"]

    def pages(self, method, **params):
        cursor = None
        while True:
            page = self.rpc(method, dict(params, cursor=cursor, limit=100))
            yield from page["data"]
            cursor = page.get("nextCursor")
            if not cursor:
                return

    def loaded(self):
        try:
            ids = list(self.pages("thread/loaded/list"))
        except Blocked as exc:
            if str(exc) != "thread/loaded/list is not available":
                raise
            # Upgrade from the previous bridge. Include children and all pages, not just recent chats.
            sources = ["cli", "vscode", "exec", "appServer", "subAgent", "subAgentReview", "subAgentCompact",
                       "subAgentThreadSpawn", "subAgentOther", "unknown"]
            return {t["id"]: t["status"] for archived in (False, True)
                    for t in self.pages("thread/list", sourceKinds=sources, archived=archived)
                    if t["status"]["type"] != "notLoaded"}
        return {sid: self.status(sid) for sid in ids}

    def already_compacted(self, sid):
        # Summary views omit tool calls and may hide activity after an automatic compaction.
        turns = self.rpc("thread/turns/list", {"threadId": sid, "sortDirection": "desc",
                                              "limit": 1, "itemsView": "full"})["data"]
        if not turns:
            return False
        latest = turns[0]
        items = latest.get("items") or []
        return (latest.get("status") == "completed" and latest.get("itemsView") == "full"
                and bool(items) and items[-1].get("type") == "contextCompaction")

    def compact(self, sid):
        # The RPC only acknowledges submission. Require a compaction item AND its successful turn end.
        marked = set()
        finished = set()

        def event(m):
            p = m.get("params") or {}
            if p.get("threadId") != sid:
                return
            method = m.get("method")
            if method == "thread/compacted" or (method == "item/completed" and
                                                 (p.get("item") or {}).get("type") == "contextCompaction"):
                marked.add(p["turnId"])
            if method == "turn/completed":
                if p["turn"]["status"] != "completed":
                    raise Blocked("Compaction did not complete successfully.")
                finished.add(p["turn"]["id"])

        self.rpc("thread/compact/start", {"threadId": sid}, event)
        deadline = time.monotonic() + 300
        while not marked.intersection(finished):
            event(json.loads(self.ws.recv(timeout=max(0, deadline - time.monotonic()))))


def claude_id(own):
    return own.removeprefix("claude:") if own.startswith("claude:") else ""


def already_compacted(codex, own):
    sid = claude_id(own)
    return bool(claudecode.compacted_boundary(sid)) if sid else codex.already_compacted(own)


def check(local, codex, own, pid, *, final=False):
    claude = claude_id(own)
    reasons = local.other_work(claude if not final else "") + background_jobs(pid, own)
    active = local.claude_status(claude) if claude else False
    if active and final:
        reasons.append("The requesting Claude chat is still active")
    states = codex.loaded() if codex is not None else {}
    for sid, state in states.items():
        if state["type"] == "idle":
            continue
        if sid == own and not final and state["type"] == "active" and not state.get("activeFlags"):
            continue
        reasons.append(f"Codex {sid[:12]} is {state['type']} {' '.join(state.get('activeFlags', []))}".strip())
    if own and not claude and own not in states:
        reasons.append("The requesting Codex thread is not loaded in AVS")
    if reasons:
        raise Blocked("Restart blocked. " + ". ".join(reasons) + ".")
    return active or states.get(own, {}).get("type") == "active"


def prepare(local, codex, own, pid, compact):
    claude = claude_id(own)
    active = check(local, codex, own, pid)
    if active:
        print("Waiting for the requesting turn to finish.", flush=True)
        deadline = time.monotonic() + 600
        while (local.claude_status(claude) if claude else codex.status(own)["type"] == "active"):
            if time.monotonic() >= deadline:
                raise Blocked("Requesting turn is still active. Restart cancelled.")
            time.sleep(2)
        check(local, codex, own, pid, final=True)
    if compact and own:
        if already_compacted(codex, own):
            print("Skipping compaction. The chat has not changed since its last compaction.", flush=True)
        elif claude:
            print("Compacting the requesting Claude chat.", flush=True)
            local.compact_claude(claude)
        else:
            print("Compacting the requesting Codex chat.", flush=True)
            codex.compact(own)
    check(local, codex, own, pid, final=True)
    if service_pid() != pid:
        raise Blocked("AVS already changed during the check.")


def worker(own, mode, pid):
    local = Local(core.load_config(create=False))
    def restart():
        print("Restarting AVS.", flush=True)
        subprocess.run(["systemctl", "--user", "restart", "avs.service"], check=True, timeout=90)

    if mode == "force":
        restart()
    else:
        with local.codex() as codex:
            prepare(local, codex, own, pid, mode == "compact")
        # While doing the last scan, prevent a phone from starting another turn in a chat already checked.
        with core.restart_lock(exclusive=True) as acquired:
            if not acquired:
                raise Blocked("A request is starting work. Try again when it finishes.")
            with local.codex() as codex:
                check(local, codex, own, pid, final=True)
            if service_pid() != pid:
                raise Blocked("AVS has already restarted.")
            restart()
    for _ in range(45):
        try:
            if service_pid() != pid and local.get("/api/ping").get("avs") == 1:
                print("AVS restarted and ready.", flush=True)
                return
        except (OSError, Blocked):
            pass
        time.sleep(1)
    raise Blocked("AVS did not become ready after restart.")


def request(cfg, args):
    sid = os.environ.get("AVS_CLAUDE_SESSION_ID", "")
    own = "claude:" + sid if sid else os.environ.get("CODEX_THREAD_ID", "")
    mode = "force" if args.force else "skip" if args.no_compact else "compact"
    pid = "0" if args.force else service_pid()
    if args.force:
        print("Forced restart will interrupt running work without compacting.")
        # An explicit override can supersede a job still waiting for the caller or compaction.
        subprocess.run(["systemctl", "--user", "stop", "avs-guarded-restart.service"],
                       stderr=subprocess.DEVNULL, timeout=15)
    else:
        local = Local(cfg)
        with local.codex() as codex:
            active = check(local, codex, own, pid)
            if active:
                print("The requesting turn will finish first.")
            if not own or args.no_compact:
                print("No compaction scheduled.")
            elif active:
                print("Will check whether compaction is needed after this turn.")
            elif already_compacted(codex, own):
                print("No changes since the last compaction. Would skip compaction.")
            else:
                print("Will compact the requesting Claude chat." if sid else "Will compact the requesting Codex chat.")
        if args.check:
            print("Checks passed. No restart requested.")
            return
    # Waiting here for our own turn to complete would deadlock. A separate unit also survives AVS stopping.
    subprocess.run(["systemd-run", "--user", "--collect", "--unit=avs-guarded-restart",
                    "--working-directory=" + str(Path(__file__).resolve().parent.parent),
                    sys.executable, "-m", "avs.restart", own, mode, pid], check=True)
    print("Restart queued. Follow with journalctl --user -u avs-guarded-restart -f")


if __name__ == "__main__":
    try:
        worker(*sys.argv[1:])
    except Exception as exc:
        sys.exit(f"AVS restart failed: {exc}")
