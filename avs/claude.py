"""Claude Code's prompts, answered from the phone.

Claude Code on this PC runs hooks (~/.claude/hooks/avs-claude.py) when it would stop and wait for the person: a permission
prompt (the PermissionRequest hook, which also fires in bypass mode for the few things that still ask) or a question
(AskUserQuestion). The hook posts the prompt here and long-polls for the answer; the app shows it as a card and sends the
answer back. Nothing is kept on disk: a prompt lives only while its hook is waiting, and one whose hook stopped polling
(Claude Code went on, or was closed) disappears by itself.
"""
import asyncio
import secrets
import time

STALE = 60          # seconds without a poll from the hook: it is gone, so is the prompt
MAX_PENDING = 20    # a runaway hook cannot fill memory


class Prompts:
    def __init__(self, on_drop=None):
        self.items: dict[str, dict] = {}
        self.on_drop = on_drop                            # told when a prompt goes away unanswered (its hook stopped)

    def _prune(self):
        now = time.time()
        for k in [k for k, v in self.items.items() if now - v["polled"] > STALE]:
            item = self.items.pop(k, None)
            if item:
                item["event"].set()
                if self.on_drop:
                    self.on_drop(k)

    def add(self, prompt: dict) -> str:
        self._prune()
        if len(self.items) >= MAX_PENDING:
            raise OverflowError("too many prompts waiting")
        pid = secrets.token_urlsafe(9)
        kind = prompt.get("kind")
        if kind not in ("permission", "question"):
            raise ValueError("kind must be permission or question")
        self.items[pid] = {
            "id": pid, "kind": kind, "created": time.time(), "polled": time.time(),
            "title": str(prompt.get("title", ""))[:200], "detail": str(prompt.get("detail", ""))[:4000],
            "where": str(prompt.get("where", ""))[:200], "questions": _questions(prompt.get("questions")),
            "session": str(prompt.get("session", ""))[:64],
            "answer": None, "event": asyncio.Event(),
        }
        return pid

    def pending(self) -> list[dict]:
        self._prune()
        keep = ("id", "kind", "created", "title", "detail", "where", "questions", "session")
        return [{k: v[k] for k in keep} for v in sorted(self.items.values(), key=lambda v: v["created"]) if v["answer"] is None]

    def answer(self, pid: str, value) -> bool:
        item = self.items.get(pid)
        if not item or item["answer"] is not None:
            return False
        item["answer"] = _answer(item, value)
        item["event"].set()
        return True

    async def wait(self, pid: str, seconds: float) -> dict:
        item = self.items.get(pid)
        if not item:
            return {"state": "gone"}
        item["polled"] = time.time()
        if item["answer"] is None:
            try:
                await asyncio.wait_for(item["event"].wait(), timeout=seconds)
            except asyncio.TimeoutError:
                pass
        item["polled"] = time.time()
        if item["answer"] is None:
            return {"state": "gone"} if pid not in self.items else {"state": "pending"}
        self.items.pop(pid, None)
        return {"state": "answered", "answer": item["answer"]}

    def cancel(self, pid: str):
        item = self.items.pop(pid, None)
        if item:
            item["event"].set()


def _questions(qs) -> list[dict]:
    out = []
    for q in (qs or [])[:4]:
        if not isinstance(q, dict):
            continue
        out.append({
            "question": str(q.get("question", ""))[:1000], "header": str(q.get("header", ""))[:40],
            "multiSelect": bool(q.get("multiSelect")),
            "options": [{"label": str(o.get("label", ""))[:200], "description": str(o.get("description", ""))[:500]}
                        for o in (q.get("options") or [])[:6] if isinstance(o, dict)],
        })
    return out


def _answer(item: dict, value) -> dict:
    """What the phone sent, checked against the prompt: {"pc": true} hands it back to the PC's own prompt."""
    if not isinstance(value, dict):
        return {"pc": True}
    if value.get("pc"):
        return {"pc": True}
    if item["kind"] == "permission":
        return {"allow": value.get("allow") is True, "note": str(value.get("note", ""))[:500]}
    answers = value.get("answers")
    if not isinstance(answers, dict):
        return {"pc": True}
    known = {q["question"] for q in item["questions"]}
    return {"answers": {str(k): str(v)[:1000] for k, v in answers.items() if k in known}}
