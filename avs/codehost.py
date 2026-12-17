"""AVS Code's side of the AVS daemon: Claude Code chats (/api/cc, see claudecode.py), Codex chats for its list
(/api/codex/threads), and terminals (/api/term, /term-ws, see term.py). It runs in the same process as the rest of AVS
(one daemon, one pairing, the same ports) but lives apart from AVS's own app (View, Files, the web tabs): make_app
installs it with install()."""
import json
import re
import time
from pathlib import Path
from types import SimpleNamespace

from fastapi import FastAPI, File, HTTPException, Request, UploadFile, WebSocket, WebSocketDisconnect
from fastapi.responses import FileResponse, Response, StreamingResponse

from . import chat, claudecode, core, events, inject


def install(app: FastAPI, cfg: dict, *, ok, cookie: str, codex_bridge, prompts) -> SimpleNamespace:
    """Adds AVS Code's routes to `app`. `ok` checks the access token, `codex_bridge()` gives the shared codex app-server,
    `prompts` are the AVS hook's Claude Code prompts (they show in AVS Code too). Returns what AVS's own routes call."""
    COOKIE = cookie
    @app.get("/api/codex/threads")
    async def codex_threads():
        """Codex chats for AVS Code's list, kept like Claude's: the last week, or the 20 hours before the newest."""
        b = codex_bridge()
        try:
            data = (await b.call("thread/list", {"limit": 60})).get("data") or []
        except Exception as e:
            raise HTTPException(502, f"Could not reach Codex: {e}")
        data = [t for t in data if not t.get("ephemeral") and not t.get("parentThreadId")]
        if data:
            newest = max(t.get("updatedAt") or 0 for t in data)
            cutoff = chat.cutoff(time.time(), newest, float(cfg.get("chat_keep_days", 7)), float(cfg.get("chat_keep_hours", 20)))
            data = [t for t in data if (t.get("updatedAt") or 0) >= cutoff]
        return {"threads": [{"id": t["id"], "title": t.get("name") or t.get("preview") or "Codex chat", "cwd": t.get("cwd") or "",
                             "updated": t.get("updatedAt") or 0, "busy": (t.get("status") or {}).get("type") == "active"}
                            for t in data]}

    @app.get("/api/codex/usage")
    async def codex_usage():
        """Codex plan usage, shaped like /api/cc/usage: its 5-hour and weekly windows (from the app-server's own
        account/rateLimits/read), plus whether a limit is reached."""
        import datetime
        try:
            r = await codex_bridge().call("account/rateLimits/read", {})
        except Exception as e:
            raise HTTPException(502, f"Could not reach Codex: {e}")
        rl = (r or {}).get("rateLimits") or {}

        def name(mins):
            return "Session (5 hours)" if mins == 300 else "Week" if mins == 10080 else f"{round(mins / 60)} hours" if mins else "Limit"
        limits = []
        for key in ("primary", "secondary"):
            w = rl.get(key)
            if w:
                at = w.get("resetsAt")
                limits.append({"name": name(w.get("windowDurationMins")), "percent": w.get("usedPercent"),
                               "resets": datetime.datetime.fromtimestamp(at, datetime.timezone.utc).isoformat() if at else None})
        credits = (r or {}).get("rateLimitResetCredits") or {}
        free = [c for c in credits.get("credits") or [] if c.get("status") == "available"]
        return {"plan": rl.get("planType") or "", "limits": limits, "reached": bool(rl.get("rateLimitReachedType")),
                "resetCredits": credits.get("availableCount", 0), "resetTitle": free[0].get("title", "") if free else ""}

    @app.post("/api/codex/reset")
    async def codex_reset(request: Request):
        """Uses one of the account's free Codex limit resets (the person tapped "Use free reset" and confirmed). `key`
        is the phone's id for this one attempt, so a retried request never spends a second reset."""
        b = await body(request)
        key = str(b.get("key") or "")
        if not re.fullmatch(r"[0-9a-fA-F-]{16,64}", key):
            raise HTTPException(400, "A reset needs an attempt id")
        try:
            r = await codex_bridge().call("account/rateLimitResetCredit/consume", {"idempotencyKey": key})
        except Exception as e:
            raise HTTPException(502, f"Codex could not use the reset: {e}")
        return {"outcome": (r or {}).get("outcome", "")}

    @app.post("/api/codex/archive")
    async def codex_archive(request: Request):
        """A long press on a Codex chat: archived in Codex (it keeps the rollout; `codex resume` can still open it)."""
        b = await body(request)
        try:
            await codex_bridge().call("thread/archive", {"threadId": str(b.get("id", ""))})
        except Exception as e:
            raise HTTPException(400, str(e))
        return {"ok": True}


    # ---- AVS Code terminals (see term.py) -----------------------------------------------------------------------------------
    terms = {}
    app.state.terms = terms

    def term_host():
        from . import term
        if "h" not in terms:
            terms["h"] = term.Host(cfg)
        return terms["h"]

    started = {"up": False, "down": False}

    @app.on_event("startup")
    async def term_restore():
        """Bring back the terminal sessions saved when AVS last stopped (both servers share this app: once)."""
        if started["up"] or not (cfg.get("terminal") or {}).get("restore", True):
            return
        started["up"] = True
        h = term_host()
        await h.askpass.start()
        h.restore()
        if h.sessions and not h._reaper:
            import asyncio
            h._reaper = asyncio.get_running_loop().create_task(h._reap())

    @app.on_event("shutdown")
    async def term_save():
        if started["down"] or "h" not in terms:
            return
        started["down"] = True
        terms["h"].shutdown()

    @app.get("/api/term")
    async def term_list():
        h = term_host()
        return {"build": h.build(), "kinds": h.allowed_kinds(), "sessions": h.listing(),
                "directory": cfg.get("claude_directory") or str(Path.home())}

    @app.post("/api/term/new")
    async def term_new(request: Request):
        body = await request.json()
        await term_host().askpass.start()
        try:
            s = term_host().create(str(body.get("kind", "claude")), str(body.get("cwd", "")), int(body.get("cols", 80)),
                                   int(body.get("rows", 24)), int(body.get("cw", 0)), int(body.get("ch", 0)))
        except (ValueError, TypeError) as e:
            raise HTTPException(400, str(e))
        return s.info()

    @app.post("/api/term/shared")
    async def term_shared(request: Request):
        """The shared shell (term.Host.shared), started if it is not running."""
        body = await request.json()
        await term_host().askpass.start()
        try:
            s = term_host().shared(int(body.get("cols", 80)), int(body.get("rows", 24)), int(body.get("cw", 0)), int(body.get("ch", 0)))
        except (ValueError, TypeError) as e:
            raise HTTPException(400, str(e))
        return s.info()

    @app.post("/api/term/{sid}/kill")
    async def term_kill(sid: str):
        s = term_host().get(sid)
        if not s:
            raise HTTPException(404)
        s.kill()
        return s.info()

    @app.post("/api/term/{sid}/event")
    async def term_event(sid: str, request: Request):
        """From hooks/term_hook.py inside a terminal session: a tool call finished."""
        s = term_host().get(sid)
        if not s:
            raise HTTPException(404)
        b = await request.json()
        sess_id = str(b.get("session_id") or "")
        if s.kind == "claude" and re.fullmatch(r"[0-9a-f-]{36}", sess_id):
            s.resume_id = sess_id                 # the conversation now (after /clear it is a new one): resumed after a restart
        ins = s.event(str(b.get("tool", "")), b.get("input") if isinstance(b.get("input"), dict) else {}, str(b.get("cwd", "")))
        return {"insert": ins["id"] if ins else None}

    @app.get("/api/term/{sid}/image/{iid}")
    async def term_image(sid: str, iid: str):
        """An image a session's insert shows; only files a hook reported are served."""
        s = term_host().get(sid)
        ins = s.inserts.get(iid) if s else None
        if not ins:
            raise HTTPException(404)
        return FileResponse(ins["path"])

    @app.post("/api/term/{sid}/close")
    async def term_close(sid: str):
        term_host().remove(sid)
        return {"ok": True}

    @app.websocket("/term-ws/{sid}")
    async def term_socket(websocket: WebSocket, sid: str):
        """One phone's view of one terminal: the hello first, then pty bytes out and keys in (term.py has the wire format)."""
        import asyncio
        import contextlib
        from . import term
        if not websocket.client or not core.allowed(websocket.client.host, cfg) or not ok(websocket.cookies.get(COOKIE)):
            await websocket.close(code=4401)
            return
        s = term_host().get(sid)
        if not s:
            await websocket.close(code=4404)
            return
        await websocket.accept()
        c = term.Client()
        channel = None

        async def to_phone():
            try:
                while True:
                    m = await c.queue.get()
                    if m is None:
                        break
                    if isinstance(m, bytes):
                        send = websocket.send_bytes(m)
                    else:
                        if channel and m.get("t") == "sudo":
                            m = channel.prompt(m)
                        send = websocket.send_json(m)
                    await asyncio.wait_for(send, events.SEND_TIMEOUT)
                    del m, send
            except asyncio.TimeoutError:
                c.queue.close()
                c.queue.overflow = True
            with contextlib.suppress(Exception):
                await asyncio.wait_for(websocket.close(code=1013 if c.queue.overflow else 4410), 5)

        sender = None
        try:
            while True:
                # Release the previous paste or control message before waiting
                # for more input on a potentially idle connection.
                msg = j = t = None
                msg = await websocket.receive()
                if msg.get("type") == "websocket.disconnect":
                    break
                if msg.get("bytes") is not None:
                    await s.writer.send(msg["bytes"])
                    continue
                try:
                    j = json.loads(msg.get("text") or "")
                except ValueError:
                    continue
                if not isinstance(j, dict):
                    continue
                t = j.get("t")
                with contextlib.suppress(TypeError, ValueError):
                    if t == "hello" and sender is None:
                        if "cols" in j and "rows" in j:          # resize first, so the replay ends at the phone's size
                            s.resize(int(j["cols"]), int(j["rows"]), int(j.get("cw", 0)), int(j.get("ch", 0)))
                        welcome = {"t": "welcome", "session": s.info(), "build": s.build}
                        if "sudoKey" in j:
                            # A failed handshake must never turn into a plaintext password path.
                            with contextlib.suppress(Exception):
                                from .sudo_channel import Channel
                                channel = Channel(cfg, sid, j["sudoKey"])
                                welcome["sudoChannel"] = channel.welcome
                        await websocket.send_json(welcome)
                        s.attach(c, int(j.get("offset", -1)), str(j.get("build", "")))
                        sender = asyncio.create_task(to_phone())
                    elif t == "resize":
                        s.resize(int(j["cols"]), int(j["rows"]), int(j.get("cw", 0)), int(j.get("ch", 0)))
                    elif t == "input" and isinstance(j.get("text"), str):
                        await s.writer.send(j["text"].encode())
                    elif t == "ping":
                        c.queue.put_nowait({"t": "pong", "at": j.get("at")})
                    elif t == "sudo-reply":
                        rid, pw = str(j.get("id", "")), None
                        if j.get("cancel"):
                            why = term.Host.askpass_answer(s, rid, None)
                        else:
                            if channel and rid in s.sudo:
                                with contextlib.suppress(Exception):
                                    pw = channel.password(rid, j.get("sealed"))
                            elif channel is None and websocket.url.scheme == "wss":
                                pw = j.get("password")  # direct TLS to AVS, including older phones
                            if not isinstance(pw, str):
                                why = "An encrypted connection to the paired PC is required."
                            elif len(pw) > 1024 or any(c in pw for c in "\r\n\0"):
                                why = "That password cannot be sent."
                            else:
                                why = term.Host.askpass_answer(s, rid, pw)
                        pw = j = None
                        c.queue.put_nowait({"t": "sudo-result", "id": rid, "ok": not why, "message": why})
        except Exception:
            pass
        finally:
            s.detach(c)
            if sender:
                sender.cancel()
                await asyncio.gather(sender, return_exceptions=True)
            with contextlib.suppress(RuntimeError, WebSocketDisconnect):
                await websocket.close()


    # ---- the AVS Code app: Claude Code chats (see claudecode.py) -----------------------------------------------------------
    cc = {}

    def hub() -> claudecode.Hub:
        if "h" not in cc:
            import shutil
            binary = shutil.which(cfg.get("claude") or "claude")
            if not binary:
                raise HTTPException(404, "Claude Code (claude) is not installed on the PC")
            cc["h"] = claudecode.Hub(binary, lambda title, text: core.notify(cfg, title, text))
            cc["h"].extra_asks = hook_asks          # prompts of sessions running elsewhere (the AVS hook) show here too
        return cc["h"]

    @app.on_event("shutdown")
    async def stop_claude():
        h = cc.pop("h", None)
        if h:
            await h.close()

    def hook_ask(pid: str, item: dict) -> dict:
        """An AVS-hook prompt as AVS Code shows it (id "h:<pid>"; answered through /api/cc/answer)."""
        question = item["kind"] == "question"
        return {"t": "ask", "id": "h:" + pid, "sid": item.get("session", ""), "tool": "AskUserQuestion" if question else "",
                "title": "" if question else "Claude Code: " + item["title"], "reason": item.get("where", ""),
                "input": {"questions": item["questions"]} if question else {"command": item["detail"]},
                "always": False, "question": question}

    def hook_asks() -> list[dict]:
        return [hook_ask(p["id"], p) for p in prompts.pending()]

    def hook_fan(m: dict):
        if "h" in cc:
            cc["h"].fan(m)

    @app.websocket("/cc-ws")
    async def cc_socket(websocket: WebSocket):
        """One frame per event so a tunnel cannot batch a turn's final status with future output."""
        if not websocket.client or not core.allowed(websocket.client.host, cfg) or not ok(websocket.cookies.get(COOKIE)):
            await websocket.close(code=4401)
            return
        h = hub()
        await websocket.accept()

        async def receive(_sub):
            async for _ in websocket.iter_text():
                pass

        await events.socket(websocket, h.listeners, h.hello(), receive, ping=True)

    @app.get("/api/cc/events")
    async def cc_events(request: Request):
        """One long response: Claude Code's events as JSON lines (data: ...), a comment every 15 s to keep proxies open."""
        import asyncio
        h = hub()

        async def stream():
            with events.subscribe(h.listeners) as sub:
                for event in h.hello():
                    yield b"data: " + events.encode(event) + b"\n\n"
                while not await request.is_disconnected():
                    try:
                        frame = await asyncio.wait_for(sub.get(), 15)
                    except asyncio.TimeoutError:
                        yield b": ping\n\n"
                        continue
                    if frame is None:
                        return
                    yield b"data: " + frame + b"\n\n"
                    del frame
        return StreamingResponse(stream(), media_type="text/event-stream", headers={"X-Accel-Buffering": "no"})

    @app.get("/api/cc/sessions")
    def cc_sessions():
        h = hub()
        running = {c.sid: c.state() for c in h.chats.values()}
        keep = h.transcripts.sessions(keep_days=float(cfg.get("chat_keep_days", 7)), keep_hours=float(cfg.get("chat_keep_hours", 20)))
        return {"sessions": [{**s, "live": running.get(s["id"])} for s in keep], "dirs": h.dirs()}

    usage_cache: dict = {}

    @app.get("/api/cc/usage")
    def cc_usage():
        """Claude plan usage (what /usage shows): the 5-hour session and the week, from the PC's own Claude Code login.
        Asked at most once a minute."""
        import urllib.error
        import urllib.request
        if usage_cache.get("at", 0) > time.time() - 60:
            return usage_cache["v"]
        try:
            cred = json.loads((Path.home() / ".claude" / ".credentials.json").read_text()).get("claudeAiOauth") or {}
            req = urllib.request.Request("https://api.anthropic.com/api/oauth/usage", headers={
                "Authorization": "Bearer " + cred.get("accessToken", ""), "anthropic-beta": "oauth-2025-04-20", "User-Agent": "avs"})
            with urllib.request.urlopen(req, timeout=10) as r:
                d = json.loads(r.read())
        except urllib.error.HTTPError as e:
            raise HTTPException(502, "Claude Code's login on the PC needs a refresh: use Claude Code once on the PC." if e.code == 401
                                else f"Usage is not available now ({e.code}).")
        except (OSError, ValueError):
            raise HTTPException(502, "Usage is not available now.")
        names = {"five_hour": "Session (5 hours)", "seven_day": "Week", "seven_day_opus": "Week, Opus", "seven_day_sonnet": "Week, Sonnet"}
        out = {"plan": cred.get("subscriptionType", ""), "limits": [
            {"name": label, "percent": (d.get(k) or {}).get("utilization_precise", (d.get(k) or {}).get("utilization")),
             "resets": (d.get(k) or {}).get("resets_at")} for k, label in names.items() if d.get(k)]}
        usage_cache.update(at=time.time(), v=out)
        return out

    @app.get("/api/cc/image/{sid}/{line}/{block}")
    def cc_image(sid: str, line: int, block: int, sub: int = -1):
        """A photo from a chat's transcript (one the person attached, or one Claude read), for the chat's thumbnails."""
        got = claudecode.image_of(sid, line, block, sub)
        if not got:
            raise HTTPException(404)
        return Response(got[0], media_type=got[1], headers={"Cache-Control": "private, max-age=86400"})

    @app.get("/api/cc/items/{sid}")
    def cc_items(sid: str, after: int = 0):
        r = hub().transcripts.items(sid, max(0, after))
        if r.get("missing"):
            raise HTTPException(404, "No such chat")
        p = claudecode.transcript(sid)
        r["age"] = round(time.time() - p.stat().st_mtime, 1) if p else None   # seconds since anything wrote to it
        return r

    async def body(request: Request) -> dict:
        try:
            b = await request.json()
        except ValueError:
            raise HTTPException(400, "JSON body expected")
        if not isinstance(b, dict):
            raise HTTPException(400, "JSON object expected")
        return b

    @app.post("/api/cc/send")
    async def cc_send(request: Request):
        b = await body(request)
        text = str(b.get("text") or "").strip()
        if not text:
            raise HTTPException(400, "Nothing to send")
        import asyncio
        h = hub()
        sid = b.get("sid") or None
        if sid and "h" in terms:                 # this chat was opened in Claude Code's own interface (/api/cc/tui): end that
            for t in list(terms["h"].sessions.values()):
                if t.kind == "claude" and t.resume_id == sid and getattr(t, "tui_for", "") == sid:
                    terms["h"].remove(t.id)
        ours = sid in h.chats and h.chats[sid].running()
        if sid and not ours:
            # Running as a background session elsewhere (the Claude app, a terminal, agent view): type the message into
            # that session instead of starting a second Claude Code on the same conversation (see inject.py).
            bid = await asyncio.to_thread(inject.background_id, str(sid), h.binary)
            if bid:
                async with h.inject_lock:
                    p = claudecode.transcript(str(sid))
                    before = p.stat().st_size if p else 0
                    try:
                        await asyncio.to_thread(inject.type_into, bid, text, h.binary)
                    except Exception as e:
                        raise HTTPException(500, f"Could not reach that session: {e}")
                    # Success only when the message shows up in the transcript: attach may have shown something other
                    # than the message box (a menu, a dialog), and then the text went nowhere.
                    probe = inject.clean(text).strip()[:60]
                    for _ in range(40):
                        if p and p.stat().st_size > before:
                            with p.open("rb") as f:
                                f.seek(before)
                                added = f.read()
                            # the transcript stores it JSON-escaped (newlines as \n, non-ASCII maybe as \uXXXX)
                            if any(form.encode() in added for form in (json.dumps(probe)[1:-1], json.dumps(probe, ensure_ascii=False)[1:-1])):
                                return {"sid": sid, "external": True, "busy": True, "running": False}
                        await asyncio.sleep(0.5)
                raise HTTPException(502, "The session did not take the message (it may be showing a dialog on the PC). Nothing was sent.")
        try:
            c = await h.chat(sid, b.get("cwd"), str(b.get("model") or ""), str(b.get("mode") or claudecode.DEFAULT_MODE),
                             str(b.get("effort") or ""))
            await c.send(text)
        except KeyError as e:
            raise HTTPException(404, str(e))
        except Exception as e:
            raise HTTPException(500, f"Could not start Claude Code: {e}")
        return {"sid": c.sid, **c.state()}

    @app.post("/api/cc/upload")
    async def cc_upload(files: list[UploadFile] = File(...)):
        """A photo or file from AVS Code (a chat or a terminal): into AVS Code's own inbox, which cleans itself
        (codeinbox.py), not AVS's. Returns where each was saved, for the message or the terminal."""
        from . import codeinbox
        limit = cfg["max_upload_mb"] * 1024 * 1024
        dest_dir = codeinbox.folder(core.root_of(cfg))
        paths = []
        for f in files:
            dest = core.unique(dest_dir, f.filename or "file")
            size = 0
            try:
                with open(dest, "wb") as out:
                    while chunk := await f.read(1 << 20):
                        size += len(chunk)
                        if size > limit:
                            raise HTTPException(413, f"{f.filename} is over the {cfg['max_upload_mb']} MB limit")
                        out.write(chunk)
            except BaseException:
                dest.unlink(missing_ok=True)
                raise
            paths.append(str(dest))
        return {"saved": [Path(p).name for p in paths], "paths": paths}

    @app.get("/api/cc/file")
    def cc_file(path: str):
        """A photo sent from AVS Code, for a chat's thumbnail (Codex chats name it by path): only from AVS Code's inbox."""
        from . import codeinbox
        box = codeinbox.folder(core.root_of(cfg)).resolve()
        f = Path(path).resolve()
        if f.parent != box or not f.is_file():
            raise HTTPException(404)
        return FileResponse(f)

    @app.on_event("startup")
    async def code_inbox_sweeper():
        """Hourly: AVS Code's inbox drops what no kept chat needs (codeinbox.clean)."""
        import asyncio
        from . import codeinbox
        if getattr(app.state, "code_inbox_sweeper", None):
            return

        async def run():
            while True:
                with __import__("contextlib").suppress(Exception):
                    await asyncio.to_thread(codeinbox.clean, core.root_of(cfg), float(cfg.get("chat_keep_days", 7)),
                                            float(cfg.get("chat_keep_hours", 20)))
                await asyncio.sleep(3600)
        app.state.code_inbox_sweeper = asyncio.get_running_loop().create_task(run())

    @app.post("/api/cc/tui")
    async def cc_tui(request: Request):
        """A slash command the chat's headless Claude Code does not support (/rc, /permissions, ...): the chat moves into
        Claude Code's own interface in a terminal (claude --resume, same conversation), where it is typed and runs. The
        headless process stops first, and the next chat message ends that terminal (cc_send), so there is only ever one
        Claude Code on the conversation."""
        import asyncio
        b = await body(request)
        sid, command = str(b.get("sid") or ""), str(b.get("command") or "").strip()
        if (sid and not re.fullmatch(r"[0-9a-f-]{36}", sid)) or not command.startswith("/") or "\n" in command:
            raise HTTPException(400, "A slash command is needed")
        h = hub()
        c = h.chats.get(sid) if sid else None
        if c and c.busy:
            raise HTTPException(409, "Claude is working in this chat. Try again when it has finished.")
        if c:
            h.chats.pop(sid, None)
            await c.stop()
        th = term_host()
        await th.askpass.start()
        for t in list(th.sessions.values()):                # one interface per chat: reuse it if it is still running
            if sid and getattr(t, "tui_for", "") == sid and t.exit_code is None:
                t.input(command.encode() + b"\r")
                return t.info()
        p = claudecode.transcript(sid) if sid else None
        cwd = str(b.get("cwd") or "") or (claudecode.Transcripts().info(p).get("cwd", "") if p else "")
        try:
            t = th.create("claude", cwd, int(b.get("cols", 80)), int(b.get("rows", 24)), int(b.get("cw", 0)), int(b.get("ch", 0)),
                          restore={"resume_id": sid} if sid else None)
        except (ValueError, TypeError) as e:
            raise HTTPException(400, str(e))
        t.tui_for = sid
        asyncio.get_running_loop().call_later(3.5, t.input, command.encode() + b"\r")   # once the interface is up
        return t.info()

    @app.post("/api/cc/answer")
    async def cc_answer(request: Request):
        b = await body(request)
        rid = str(b.get("id", ""))
        if rid.startswith("h:"):                                    # a prompt the AVS hook holds
            item = prompts.items.get(rid[2:])
            if not item:
                raise HTTPException(404, "Already answered, or Claude Code stopped waiting")
            ans = {"answers": b["answers"]} if isinstance(b.get("answers"), dict) else {"allow": b.get("allow") is True,
                                                                                         "note": str(b.get("message") or "")}
            if not prompts.answer(rid[2:], ans):
                raise HTTPException(404, "Already answered, or Claude Code stopped waiting")
            hook_fan({"t": "resolved", "id": rid})
            return {"ok": True}
        if not await hub().answer(rid, b):
            raise HTTPException(404, "Already answered, or Claude Code stopped waiting")
        return {"ok": True}

    def chat_root(sid: str) -> int:
        from . import procs
        c = hub().chats.get(sid)
        pid = procs.claude_pid(sid, c.proc.pid if c and c.proc else None)
        if not pid:
            raise HTTPException(404, "Claude Code is not running for this chat")
        return pid

    @app.get("/api/cc/procs/{sid}")
    def cc_procs(sid: str):
        """What this chat's Claude Code is running now (the running processes sheet)."""
        from . import procs
        ps = procs.listing(chat_root(sid))
        return {"processes": ps, "count": sum(1 for p in ps if p["depth"] == 1)}

    @app.post("/api/cc/procs/{sid}/stop")
    async def cc_procs_stop(sid: str, request: Request):
        from . import procs
        b = await body(request)
        if not procs.stop(chat_root(sid), int(b.get("pid", 0))):
            raise HTTPException(404, "That process is not running under this chat")
        return {"ok": True}

    @app.post("/api/cc/delete")
    async def cc_delete(request: Request):
        """Deletes a chat from AVS Code's list (a long press): its transcript moves to ~/.local/share/avs/deleted-chats,
        so it can be put back by hand. A chat something on the PC is still writing to is refused."""
        import shutil as _sh
        b = await body(request)
        sid = str(b.get("sid", ""))
        p = claudecode.transcript(sid)
        if not p:
            raise HTTPException(404, "No such chat")
        h = hub()
        c = h.chats.get(sid)
        if c and c.busy:
            raise HTTPException(409, "Claude is working in this chat. Stop it first.")
        if not c and time.time() - p.stat().st_mtime < 120:
            raise HTTPException(409, "This chat is in use on the PC right now.")
        if c:
            h.chats.pop(sid, None)
            await c.stop()
        dest = Path.home() / ".local/share/avs/deleted-chats" / p.parent.name
        dest.mkdir(parents=True, exist_ok=True)
        _sh.move(str(p), str(dest / p.name))
        side = p.with_suffix("")                              # its subagents and tool results, if any
        if side.is_dir():
            _sh.move(str(side), str(dest / side.name))
        return {"ok": True}

    @app.post("/api/cc/control")
    async def cc_control(request: Request):
        """Start, restart, interrupt, stop or configure a daemon-owned chat."""
        b = await body(request)
        h = hub()
        sid = str(b.get("sid") or "")
        c = h.chats.get(sid)
        if b.get("action") in ("start", "restart"):
            import asyncio
            from . import procs
            if not claudecode.SID.fullmatch(sid):
                raise HTTPException(400, "An existing Claude chat is required")
            if not c or not c.running():
                if not claudecode.transcript(sid):
                    raise HTTPException(404, "No such chat")
                # Opening a transcript must never take over an interactive or background session.
                terminal = "h" in terms and any(t.kind == "claude" and t.resume_id == sid and t.exit_code is None
                                                 for t in terms["h"].sessions.values())
                if terminal or await asyncio.to_thread(procs.claude_pid, sid, None) or await asyncio.to_thread(inject.background_id, sid, h.binary):
                    current = h.chats.get(sid)
                    if not current or not current.running():
                        return {"sid": sid, "external": True, "running": False}
                c = await h.chat(sid, None, str(b.get("model") or ""), str(b.get("mode") or claudecode.DEFAULT_MODE),
                                 str(b.get("effort") or ""))
            try:
                await c.ensure(restart=b["action"] == "restart")
            except Exception as e:
                raise HTTPException(409 if c.busy else 502, f"Could not start Claude Code: {e}")
            return {"ok": True, **c.state()}
        if not c:
            if b.get("action") == "set":                        # not running: the next start uses it
                return {"ok": True}
            raise HTTPException(404, "That chat is not running")
        try:
            if b.get("action") == "compact":
                try:
                    changed = await c.compact()
                except (RuntimeError, TimeoutError) as exc:
                    raise HTTPException(409, str(exc) or "Claude compaction timed out.")
                return {"ok": True, "compacted": changed, **c.state()}
            elif b.get("action") == "interrupt":
                await c.interrupt()
            elif b.get("action") == "stop":
                h.chats.pop(c.sid, None)
                await c.stop()
            elif b.get("action") == "set":
                await c.set(b.get("model"), b.get("mode"))
            else:
                raise HTTPException(400, "Unknown action")
        except HTTPException:
            raise
        except Exception as e:
            raise HTTPException(500, str(e))
        return {"ok": True, **c.state()}


    return SimpleNamespace(hook_fan=hook_fan, hook_ask=hook_ask, hub=hub, term_host=term_host)
