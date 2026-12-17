import json
import shutil
import subprocess
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock
from contextlib import nullcontext

import pytest
from fastapi.testclient import TestClient

from avs import core, restart, server


@pytest.fixture
def setup(monkeypatch):
    # Run from a Claude chat under AVS, the caller would otherwise be that chat rather than the test's Codex thread
    monkeypatch.delenv("AVS_CLAUDE_SESSION_ID", raising=False)
    monkeypatch.setattr(restart, "background_jobs", lambda *_: [])
    monkeypatch.setattr(restart, "service_pid", lambda: "42")
    local = Mock()
    local.other_work.return_value = []
    codex = Mock()
    codex.loaded.return_value = {"mine": {"type": "idle"}}
    codex.already_compacted.return_value = False
    return local, codex


def test_wait_for_own_turn_compact_only_own_and_recheck(setup):
    local, codex = setup
    codex.loaded.side_effect = [{"mine": {"type": status}, "other": {"type": "idle"}}
                                for status in ("active", "idle", "idle")]
    codex.status.return_value = {"type": "idle"}
    restart.prepare(local, codex, "mine", "42", True)
    codex.compact.assert_called_once_with("mine")
    assert local.other_work.call_count == 3


def test_unchanged_chat_skips_compaction_but_still_checks_for_new_work(setup):
    local, codex = setup
    codex.already_compacted.return_value = True
    local.other_work.side_effect = [[], ["Claude started work"]]
    with pytest.raises(restart.Blocked, match="Claude started work"):
        restart.prepare(local, codex, "mine", "42", True)
    codex.already_compacted.assert_called_once_with("mine")
    codex.compact.assert_not_called()


@pytest.mark.parametrize("status,view,items,skip", [
    ("completed", "full", ["contextCompaction"], True),
    ("completed", "full", ["agentMessage", "contextCompaction"], True),
    ("completed", "full", ["contextCompaction", "commandExecution"], False),
    ("completed", "full", ["userMessage", "agentMessage"], False),
    ("completed", "full", [], False),
    ("interrupted", "full", ["contextCompaction"], False),
    ("failed", "full", ["contextCompaction"], False),
    ("completed", "summary", ["contextCompaction"], False),
])
def test_only_skip_when_last_recorded_activity_is_successful_compaction(status, view, items, skip):
    codex = restart.Codex(None)
    codex.rpc = Mock(return_value={"data": [{"status": status, "itemsView": view,
                                             "items": [{"type": t} for t in items]}]})
    assert codex.already_compacted("mine") is skip
    codex.rpc.assert_called_once_with("thread/turns/list", {"threadId": "mine", "limit": 1,
                                                          "sortDirection": "desc", "itemsView": "full"})


def test_never_interrupt_other_work_or_waiting_question(setup):
    local, codex = setup
    codex.loaded.return_value = {"mine": {"type": "active"}, "elsewhere": {"type": "active"}}
    with pytest.raises(restart.Blocked, match="elsewhere"):
        restart.prepare(local, codex, "mine", "42", True)
    codex.loaded.return_value = {"mine": {"type": "active", "activeFlags": ["waitingOnUserInput"]}}
    with pytest.raises(restart.Blocked, match="waitingOnUserInput"):
        restart.prepare(local, codex, "mine", "42", True)
    codex.compact.assert_not_called()


def test_skip_compaction_keeps_checks_and_late_blocker(setup):
    local, codex = setup
    local.other_work.side_effect = [[], ["Claude busy"]]
    with pytest.raises(restart.Blocked, match="Claude busy"):
        restart.prepare(local, codex, "mine", "42", False)
    codex.compact.assert_not_called()
    codex.already_compacted.assert_not_called()


def test_completion_must_match_compaction_turn():
    ws = Mock()
    events = [{"id": 1, "result": {}},
              {"method": "turn/completed", "params": {"threadId": "a", "turn": {"id": "old", "status": "completed"}}},
              {"method": "item/completed", "params": {"threadId": "a", "turnId": "new", "item": {"type": "contextCompaction"}}},
              {"method": "turn/completed", "params": {"threadId": "b", "turn": {"id": "new", "status": "completed"}}},
              {"method": "turn/completed", "params": {"threadId": "a", "turn": {"id": "new", "status": "completed"}}}]
    ws.recv.side_effect = list(map(json.dumps, events))
    restart.Codex(ws).compact("a")
    assert ws.recv.call_count == len(events)
    ws.recv.side_effect = [json.dumps(events[0]), TimeoutError()]
    with pytest.raises(TimeoutError):
        restart.Codex(ws).compact("a")


def test_force_skips_probe_and_check_never_schedules(setup, monkeypatch, capsys):
    local, codex = setup
    monkeypatch.setenv("CODEX_THREAD_ID", "mine")
    run = Mock()
    monkeypatch.setattr(restart.subprocess, "run", run)
    monkeypatch.setattr(restart, "Local", Mock(side_effect=AssertionError("unexpected probe")))
    restart.request({}, SimpleNamespace(force=True, check=False, no_compact=False))
    assert run.call_args.args[0][-2] == "force"
    run.reset_mock()
    monkeypatch.setattr(restart, "Local", lambda cfg: local)
    codex.already_compacted.return_value = True
    local.codex.return_value = nullcontext(codex)
    restart.request({}, SimpleNamespace(force=False, check=True, no_compact=False))
    assert "Would skip compaction" in capsys.readouterr().out
    codex.compact.assert_not_called()
    run.assert_not_called()


def test_handoff_blocks_new_work_but_allows_status(tmp_path, monkeypatch):
    monkeypatch.setattr(core, "CONFIG", tmp_path / "cfg.json")
    cfg = core.load_config()
    cfg["root"] = str(tmp_path / "AVS")
    c = TestClient(server.make_app(cfg), client=("127.0.0.1", 1))
    c.cookies.set("avs", cfg["token"])
    with core.restart_lock(exclusive=True) as acquired:
        assert acquired
        assert c.post("/api/cc/send", json={}).status_code == 503
        assert c.get("/api/ping").status_code == 200
    assert c.post("/api/cc/send", json={}).status_code == 400


def test_codex_send_button(tmp_path):
    if not shutil.which("javac"):
        pytest.skip("needs the JDK")
    root = Path(__file__).resolve().parents[1]
    subprocess.run(["javac", "--release", "17", "-d", tmp_path, root / "code-app/src/app/avs/code/CodexTurn.java",
                    root / "tests/CodexTurnTest.java"], check=True)
    subprocess.run(["java", "-ea", "-cp", tmp_path, "app.avs.code.CodexTurnTest"], check=True)


@pytest.fixture
def claude_log(tmp_path, monkeypatch):
    from avs import claudecode
    monkeypatch.setattr(claudecode, "PROJECTS", tmp_path)
    folder = tmp_path / "project"
    folder.mkdir()
    path = folder / "12345678-1234-1234-1234-123456789abc.jsonl"
    path.touch()
    return path


def append_records(path, *records):
    with path.open("a") as log:
        for record in records:
            print(json.dumps(record), file=log)


BOUNDARY = {"type": "system", "subtype": "compact_boundary", "uuid": "boundary", "isMeta": True}
SUMMARY = {"type": "user", "isCompactSummary": True, "message": {"content": "summary"}}


@pytest.mark.parametrize("activity", [
    {"type": "user", "message": {"content": "continue"}},
    {"type": "assistant", "message": {"content": [{"type": "tool_use"}]}},
    {"type": "user", "message": {"content": [{"type": "tool_result"}]}},
    {"type": "attachment", "attachment": {"type": "queued_command"}},
    {"type": "system", "subtype": "compact_boundary", "uuid": "unfinished"},
])
def test_claude_compaction_echoes_and_later_activity(claude_log, activity):
    from avs.claudecode import compacted_boundary
    sid = claude_log.stem
    append_records(claude_log, BOUNDARY, {"type": "data-flow-records"})
    assert not compacted_boundary(sid)
    append_records(claude_log, SUMMARY, {"type": "user", "isMeta": True},
                   {"type": "user", "message": {"content": "<command-name>/compact</command-name>"}},
                   {"type": "user", "message": {"content": "<local-command-stdout>Compacted </local-command-stdout>"}},
                   {"type": "attachment", "attachment": {"type": "file", "content": "x" * 140000}},
                   {"type": "assistant", "isSidechain": True}, {"type": "cost-state"})
    assert compacted_boundary(sid) == "boundary"
    append_records(claude_log, activity)
    assert not compacted_boundary(sid)


def test_claude_request_waits_and_skips_duplicate(setup, claude_log):
    local, codex = setup
    sid = claude_log.stem
    local.claude_status.side_effect = [True, False, False, False]
    restart.prepare(local, codex, "claude:" + sid, "42", True)
    local.compact_claude.assert_called_once_with(sid)
    codex.compact.assert_not_called()
    append_records(claude_log, BOUNDARY, SUMMARY)
    local.claude_status.side_effect = None
    local.claude_status.return_value = False
    restart.prepare(local, None, "claude:" + sid, "42", True)
    local.compact_claude.assert_called_once_with(sid)
    append_records(claude_log, {"type": "assistant"})
    restart.prepare(local, codex, "claude:" + sid, "42", False)
    local.compact_claude.assert_called_once_with(sid)


def test_claude_restart_identifies_owner_and_blocks_other_chats(setup, monkeypatch, claude_log):
    local, codex = setup
    local.codex.return_value = nullcontext(codex)
    local.claude_status.return_value = True
    monkeypatch.setenv("AVS_CLAUDE_SESSION_ID", claude_log.stem)
    monkeypatch.setattr(restart, "Local", lambda cfg: local)
    run = Mock()
    monkeypatch.setattr(restart.subprocess, "run", run)
    args = SimpleNamespace(force=False, check=False, no_compact=False)
    restart.request({}, args)
    assert run.call_args.args[0][-3] == "claude:" + claude_log.stem
    codex.loaded.return_value = {"other": {"type": "active"}}
    with pytest.raises(restart.Blocked, match="other"):
        restart.request({}, args)
    run.assert_called_once()


def test_claude_control_compact_active_process_only(claude_log, monkeypatch):
    from avs import claudecode
    tmp = claude_log.parent.parent
    monkeypatch.setattr(core, "CONFIG", tmp / "config.json")
    monkeypatch.setattr(claudecode, "COMMANDS_FILE", tmp / "commands.json")
    fake = tmp / "claude"
    fake.write_text("""#!/usr/bin/env python3
import json, sys, os
sid = os.environ["AVS_CLAUDE_SESSION_ID"]
for line in sys.stdin:
    msg = json.loads(line)
    if msg["type"] == "control_request":
        print(json.dumps({"type":"control_response","response":{"request_id":msg["request_id"],"response":{}}}),flush=True)
    else:
        assert msg["message"]["content"] == "/compact" and msg["session_id"] == sid
        with open(os.path.join(os.path.dirname(__file__),"project",sid+".jsonl"),"a") as log:
            print(json.dumps({"type":"system","subtype":"compact_boundary","uuid":"b"}), file=log)
            print(json.dumps({"type":"user","isCompactSummary":True,"message":{"content":"summary"}}), file=log)
        print(json.dumps({"type":"result","subtype":"success","is_error":False}),flush=True)
""")
    fake.chmod(0o755)
    cfg = dict(core.load_config(), root=str(tmp / "AVS"), claude=str(fake), relay=False, terminal={"restore": False})
    with TestClient(server.make_app(cfg), client=("127.0.0.1", 1)) as client:
        client.cookies.set("avs", cfg["token"])
        def compact():
            return client.post("/api/cc/control", json={"sid": claude_log.stem, "action": "compact"})
        assert compact().status_code == 404
        from avs import inject, procs
        monkeypatch.setattr(inject, "background_id", lambda *_: None)
        monkeypatch.setattr(procs, "claude_pid", lambda *_: None)
        assert client.post("/api/cc/control", json={"sid": claude_log.stem, "action": "start"}).json()["running"]
        assert compact().json()["compacted"]
        assert not compact().json()["compacted"]
        assert len(claude_log.read_text().splitlines()) == 2


def test_claude_failed_or_missing_summary_prevents_restart(claude_log, monkeypatch):
    import asyncio
    from unittest.mock import AsyncMock
    from avs import claudecode

    async def check():
        hub = claudecode.Hub("unused")
        chat = claudecode.Chat(hub, claude_log.stem, str(claude_log.parent), True, "", "default", "")
        chat.proc = SimpleNamespace(returncode=None)
        chat.busy = True
        with pytest.raises(RuntimeError, match="idle"):
            await chat.compact()
        chat.busy = False

        async def fail(message):
            await chat._message({"type": "result", "subtype": "error", "is_error": True})
        chat.write = fail
        with pytest.raises(RuntimeError, match="did not finish"):
            await chat.compact()

        async def missing(message):
            append_records(claude_log, BOUNDARY)
            await chat._message({"type": "result", "subtype": "success", "is_error": False})
        chat.write = missing
        monkeypatch.setattr(asyncio, "sleep", AsyncMock())
        with pytest.raises(RuntimeError, match="did not save"):
            await chat.compact()
        assert chat.compaction is None and not chat.busy

    asyncio.run(check())


def test_claude_waiting_and_foreign_session_are_blockers(monkeypatch):
    local = restart.Local({"port": 0, "token": "test", "claude": "/bin/true"})
    monkeypatch.setattr(local, "get", lambda path: {"claude": [], "sessions": []})
    monkeypatch.setattr(local, "claude_snapshot", lambda: {
        "waiting": ["mine"], "chats": [{"sid": s, "busy": True, "running": True} for s in ["mine", "other"]]})
    assert local.other_work("mine") == ["Claude mine is waiting for a response", "Claude other is busy"]
    with pytest.raises(restart.Blocked, match="waiting"):
        local.claude_status("mine")
    with pytest.raises(restart.Blocked, match="no longer running"):
        local.claude_status("gone")


def test_reverse_scan_across_blocks(claude_log):
    from avs.claudecode import _recent_records
    lines = [b"x" * n for n in (65536, 1, 0, 65535, 65537, 0, 200000, 7)]
    for ending in (b"", b"\n", b"\n \n"):
        claude_log.write_bytes(b"\n".join(lines) + ending)
        assert list(_recent_records(claude_log)) == [line for line in reversed(lines) if line]


def test_session_scanner_fallback(claude_log, caplog):
    from avs.claudecode import compacted_boundary
    append_records(claude_log, BOUNDARY, dict(SUMMARY, message={"content": [{"text": "ok"}]}))
    with claude_log.open("ab") as log:
        log.write(br'{"type":"user","message":{"content":"\u003ccommand-name>/compact</command-name>"}}')
    assert compacted_boundary(claude_log.stem) == "boundary"
    with claude_log.open("ab") as log:
        log.write(b'\n{"type":"assistant","type":"user","message":{"content":"new"}}')
    assert compacted_boundary(claude_log.stem) is None
    assert "session activity mismatch" not in caplog.text
    with claude_log.open("ab") as log:
        log.write(b'\n{"type":')
    with pytest.raises(json.JSONDecodeError):
        compacted_boundary(claude_log.stem)
