"""The AVS web app (FastAPI). Both listeners require pairing, including traffic forwarded from the tunnel.

  /                 the app (View, Files)                    needs the access link once (sets a cookie)
  /api/state        what is on screen + both file lists
  /api/files/...    download, upload, delete
  /v/<token>/...    the pages the agent shows. The token is in the path because the page is sandboxed in an iframe
                    (no cookies, no way to call the API) and its own relative links must keep working.
"""
import mimetypes
import re
import time
from pathlib import Path

from fastapi import FastAPI, File, HTTPException, Request, UploadFile, WebSocket
from fastapi.responses import FileResponse, HTMLResponse, JSONResponse, RedirectResponse, Response, StreamingResponse

from . import access, claude, codehost, codex, core, events, view

CORS = {"Access-Control-Allow-Origin": "*"}

STATIC = Path(__file__).parent / "static"
COOKIE = "avs"
OC_PREFIX = "/oc"


def opencode_html(text: str) -> str:
    """Keep the app's root-relative assets on AVS rather than escaping the proxy mount, and load the event-stream shim before the app."""
    text = re.sub(r'(\b(?:src|href|action|poster)=["\'])/(?!/)', lambda m: m.group(1) + OC_PREFIX + "/", text)
    shim = '<script src="/static/oc-stream.js"></script>'
    return re.sub(r'<head[^>]*>', lambda m: m.group(0) + shim, text, count=1) if shim not in text else text


def opencode_javascript(text: str) -> str:
    """OpenCode's production bundle assumes an origin root; adapt its server, router and Vite preload base."""
    text = re.sub(r'(\w+=\(\)=>location\.hostname\.includes\("opencode\.ai"\)\?"http://localhost:4096":location\.origin)',
                  lambda m: m.group(1) + f'+"{OC_PREFIX}"', text)
    text = re.sub(r'f\((\w+),\{get component\(\)\{return (\w+)\.router\?\?(\w+)\}',
                  lambda m: 'f(' + m[1] + ',{base:"' + OC_PREFIX + '",get component(){return ' + m[2] + '.router??' + m[3] + '}', text)
    text = re.sub(r'(\w+)=function\((\w+)\)\{return"/"\+\2\}',
                  lambda m: m[1] + '=function(' + m[2] + '){return"' + OC_PREFIX + '/"+' + m[2] + '}', text)
    # Asset paths written as literals (web workers, the icon sprite) do not go through the patched base above
    return re.sub(r'(["\'`])/assets/', lambda m: m.group(1) + OC_PREFIX + "/assets/", text)


def make_app(cfg: dict | None = None) -> FastAPI:
    cfg = cfg or core.load_config()
    root = core.root_of(cfg)
    app = FastAPI(title="AVS", docs_url=None, redoc_url=None, openapi_url=None)
    token = cfg["token"]

    def ok(given: str | None) -> bool:
        return access.matches(given, token)

    @app.middleware("http")
    async def guard(request: Request, call_next):
        path = request.scope["path"]
        status = access.authorize(request, cfg)
        if status == 303:
            r = RedirectResponse("/", status_code=303)
            r.set_cookie(COOKIE, token, max_age=60 * 60 * 24 * 365, httponly=True, samesite="lax")
            return r
        if status:
            return Response(status_code=status)
        if request.method == "POST" and path in {"/api/cc/send", "/api/cc/tui", "/api/cc/control",
                                                "/api/term/new", "/api/term/shared", "/api/claude/ask"}:
            with core.restart_lock() as acquired:
                if not acquired:
                    return Response("AVS is restarting. Try again after reconnecting.", status_code=503)
                resp = await call_next(request)
        else:
            resp = await call_next(request)
        resp.headers["Cache-Control"] = "no-store"
        resp.headers["X-Content-Type-Options"] = "nosniff"
        return resp

    @app.get("/")
    def index():
        return HTMLResponse((STATIC / "index.html").read_text())

    @app.get("/api/ping")
    def ping(request: Request, response: Response):
        if pong := getattr(request.state, "pong", None):
            response.headers["X-AVS-Pong"] = pong
        return {"avs": 1}

    @app.get("/manifest.webmanifest")
    def manifest():
        return JSONResponse({"name": "Agent View and Send", "short_name": "AVS", "start_url": "/", "display": "standalone",
                             "background_color": "#15171a", "theme_color": "#15171a",
                             "icons": [{"src": "/static/icon.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any"}]},
                            media_type="application/manifest+json")

    @app.get("/static/{name}")
    def static(name: str):
        p = core.inside(STATIC, name)
        if not p or not p.is_file():
            raise HTTPException(404)
        return FileResponse(p)

    def opencode_target():
        from urllib.parse import unquote, urlsplit, urlunsplit
        raw = cfg.get("opencode_url", "")
        if not raw:
            return None
        u = urlsplit(raw)
        if u.scheme not in ("http", "https") or not u.hostname:
            return None
        base = urlunsplit((u.scheme, u.netloc.rsplit("@", 1)[-1], "", "", ""))
        auth = (unquote(u.username or "opencode"), unquote(u.password or "")) if u.password else None
        return base, auth, u.path

    bridge = {}

    def codex_directory() -> str:
        return cfg.get("codex_directory") or str(Path.home())

    def codex_bridge():
        binary = codex.find(cfg)
        if not binary:
            raise HTTPException(404, "Codex is not installed on the PC")
        if "b" not in bridge:
            bridge["b"] = codex.Bridge(binary, codex_directory())
        return bridge["b"]

    @app.on_event("shutdown")
    async def stop_codex():
        # Both listeners share this app and one app-server.
        b = bridge.pop("b", None)
        if b:
            await b.close()

    @app.websocket("/codex-ws")
    async def codex_socket(websocket: WebSocket):
        """The Codex tab's one connection: JSON requests in (answered by id), Codex's notifications and questions out."""
        import asyncio
        if not websocket.client or not core.allowed(websocket.client.host, cfg) or not ok(websocket.cookies.get(COOKIE)):
            await websocket.close(code=4401)
            return
        binary = codex.find(cfg)
        if not binary:
            await websocket.close(code=4404)
            return
        if "b" not in bridge:
            bridge["b"] = codex.Bridge(binary, codex_directory())
        b = bridge["b"]
        await websocket.accept()
        initial = [{"method": "avs/status", "params": {"running": b.running()}}, *b.pending()]

        async def send_reply(sub, reply):
            try:
                await asyncio.wait_for(websocket.send_json(reply), events.SEND_TIMEOUT)
            except Exception:
                # A lost reply leaves the client waiting until it reconnects.
                sub.close()

        async def run(msg, sub):
            try:
                params = msg.get("params") or {}
                if msg["method"] == "thread/start":
                    params.setdefault("cwd", codex_directory())
                    params.setdefault("serviceName", "avs")
                if msg["method"] in {"thread/start", "turn/start", "turn/steer", "review/start", "thread/compact/start"}:
                    with core.restart_lock() as acquired:
                        if not acquired:
                            raise codex.RpcError("AVS is restarting. Try again after reconnecting.")
                        result = await b.call(msg["method"], params)
                else:
                    result = await b.call(msg["method"], params)
                reply = {"id": msg["id"], "result": result}
            except codex.RpcError as e:
                reply = {"id": msg["id"], "error": {"message": str(e)}}
            except Exception as e:
                reply = {"id": msg["id"], "error": {"message": f"Could not reach Codex: {e}"}}
            await send_reply(sub, reply)

        async def control(msg, sub):
            # Start or stop the codex app-server on the PC. close() fans avs/stopped; ensure() fans avs/started, so every phone keeps up.
            try:
                if msg.get("control") == "stop":
                    await b.close()
                elif msg.get("control") == "start":
                    await b.ensure()
                reply = {"id": msg.get("id"), "result": {"running": b.running()}}
            except Exception as e:
                reply = {"id": msg.get("id"), "error": {"message": str(e)}}
            await send_reply(sub, reply)

        jobs: set = set()

        async def receive(sub):
            while True:
                # RPC replies (including large thread histories) bypass the
                # broadcast queue. Backpressure their producers separately.
                if len(jobs) >= 16:
                    await asyncio.wait(jobs, return_when=asyncio.FIRST_COMPLETED)
                msg = await websocket.receive_json()
                if not isinstance(msg, dict):
                    continue
                if "answer" in msg and isinstance(msg.get("result"), dict):
                    await b.answer(msg["answer"], msg["result"])
                elif msg.get("control") in ("start", "stop"):
                    job = asyncio.create_task(control(msg, sub))
                    jobs.add(job)
                    job.add_done_callback(jobs.discard)
                elif isinstance(msg.get("method"), str) and "id" in msg:
                    job = asyncio.create_task(run(msg, sub))
                    jobs.add(job)
                    job.add_done_callback(jobs.discard)

        try:
            await events.socket(websocket, b.listeners, initial, receive)
        finally:
            pending = list(jobs)
            for task in pending:
                task.cancel()
            await asyncio.gather(*pending, return_exceptions=True)

    @app.get("/api/state")
    async def state():                                   # async: prompts.pending() touches events of the server's loop
        st = core.get_state(root)
        view = dict(st)
        if st.get("kind") == "file":
            view["src"] = f"/v/{token}/{st['path']}"
        elif st.get("kind") == "proxy":
            view["src"] = f"/p/{token}/{st['port']}/{st.get('rest', '')}"
        target = opencode_target()
        return {"view": view, "outbox": core.listing(root, "outbox"), "inbox": core.listing(root, "inbox"),
                "opencode_url": OC_PREFIX + target[2] if target else "", "opencode_directory": cfg.get("opencode_directory", "") if target else "",
                "codex": bool(codex.find(cfg)), "codex_directory": codex_directory(), "claude": prompts.pending()}

    # ---- AVS Code (codehost.py): its chats and terminals, in this same daemon ------------------------------------------
    fan = {}
    prompts = claude.Prompts(on_drop=lambda pid: fan["f"]({"t": "resolved", "id": "h:" + pid}))
    host = codehost.install(app, cfg, ok=ok, cookie=COOKIE, codex_bridge=codex_bridge, prompts=prompts)
    fan["f"] = host.hook_fan

    # ---- Claude Code's prompts (see claude.py) ----------------------------------------------------------------------------

    @app.post("/api/claude/ask")
    async def claude_ask(request: Request):
        try:
            pid = prompts.add(await request.json())
        except (ValueError, OverflowError) as e:
            raise HTTPException(400, str(e))
        import asyncio
        item = prompts.items[pid]
        host.hook_fan(host.hook_ask(pid, item))
        # the push may be slow: never on the server's loop
        asyncio.get_running_loop().run_in_executor(None, core.notify, cfg, "Claude Code is waiting",
                                                   item["title"] + (f" · {item['where']}" if item["where"] else ""))
        return {"id": pid}

    @app.get("/api/claude/wait/{pid}")
    async def claude_wait(pid: str, s: float = 25):
        return await prompts.wait(pid, max(0.0, min(s, 50.0)))

    @app.delete("/api/claude/{pid}")
    async def claude_cancel(pid: str):                         # async: Prompts' events belong to the server's loop
        prompts.cancel(pid)
        host.hook_fan({"t": "resolved", "id": "h:" + pid})
        return {"ok": True}

    @app.post("/api/claude/answer/{pid}")
    async def claude_answer(pid: str, request: Request):
        if not prompts.answer(pid, await request.json()):
            raise HTTPException(404, "Already answered, or Claude Code stopped waiting")
        host.hook_fan({"t": "resolved", "id": "h:" + pid})
        return {"ok": True}

    def box_file(box: str, name: str) -> Path:
        if box not in core.BOXES:
            raise HTTPException(404)
        p = core.inside(root / box, core.safe_name(name))
        if not p or not p.is_file():
            raise HTTPException(404, "No such file")
        return p

    @app.get("/api/files/{box}/{name}")
    def download(box: str, name: str):
        p = box_file(box, name)
        return FileResponse(p, filename=p.name, media_type=mimetypes.guess_type(p.name)[0] or "application/octet-stream")

    @app.delete("/api/files/{box}/{name}")
    def remove(box: str, name: str):
        box_file(box, name).unlink()
        return {"ok": True}

    @app.api_route(OC_PREFIX, methods=["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"], include_in_schema=False)
    @app.api_route(OC_PREFIX + "/{path:path}", methods=["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"], include_in_schema=False)
    async def opencode_proxy(request: Request, path: str = ""):
        """The whole OpenCode app, not just its session API, travels through AVS's pairing cookie and tunnel."""
        import base64
        import httpx
        target = opencode_target()
        if not target:
            raise HTTPException(503, "OpenCode is not configured")
        base, auth, _ = target
        hop = {"host", "connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade", "cookie", "authorization", "origin", "referer"}
        headers = {k: v for k, v in request.headers.items() if k.lower() not in hop}
        headers["Origin"] = base
        if auth:
            headers["Authorization"] = "Basic " + base64.b64encode((auth[0] + ":" + auth[1]).encode()).decode()
        params = [(k, v) for k, v in request.query_params.multi_items() if k != "t"]
        client = httpx.AsyncClient(timeout=httpx.Timeout(30, read=None))
        try:
            up = await client.send(client.build_request(request.method, base + "/" + path, params=params, headers=headers,
                                                        content=request.stream()), stream=True)
        except httpx.HTTPError as e:
            await client.aclose()
            raise HTTPException(502, f"Could not reach OpenCode: {e}")

        content_type = up.headers.get("content-type", "")
        rewrite = "html" in content_type or "javascript" in content_type or "css" in content_type or path.endswith((".html", ".js", ".css"))
        drop = {"connection", "keep-alive", "proxy-authenticate", "proxy-authorization", "te", "trailer", "transfer-encoding", "upgrade"}
        if rewrite:
            drop |= {"content-length", "content-encoding", "etag", "content-md5"}
        out_headers = {k: v for k, v in up.headers.items() if k.lower() not in drop}
        location = up.headers.get("location", "")
        if location.startswith("/") and not location.startswith("//"):
            out_headers["location"] = OC_PREFIX + location
        if rewrite:
            raw = await up.aread()
            await up.aclose(); await client.aclose()
            text = raw.decode("utf-8", "replace")
            if "html" in content_type or path.endswith(".html"):
                text = opencode_html(text)
            elif "css" in content_type or path.endswith(".css"):
                text = re.sub(r'(url\(["\']?)/(?!/)', lambda m: m.group(1) + OC_PREFIX + "/", text)
            else:
                text = opencode_javascript(text)
            return Response(text.encode(), status_code=up.status_code, headers=out_headers)

        async def body():
            try:
                async for chunk in up.aiter_raw():
                    yield chunk
            finally:
                await up.aclose()
                await client.aclose()
        return StreamingResponse(body(), status_code=up.status_code, headers=out_headers)

    @app.websocket("/oc-stream/{path:path}")
    async def opencode_stream(websocket: WebSocket, path: str):
        """One of OpenCode's event streams (/event, /global/event, ...) carried over a WebSocket. Cloudflare's quick tunnel holds a streamed
        HTTP response back until tens of KB have built up, so OpenCode's small live events never reached the phone away from home;
        WebSocket frames pass through at once. Each message is a piece of the upstream text/event-stream, unchanged."""
        import asyncio
        import contextlib
        import httpx
        if not websocket.client or not core.allowed(websocket.client.host, cfg) or not ok(websocket.cookies.get(COOKIE)):
            await websocket.close(code=4401)
            return
        target = opencode_target()
        if not target or not path.endswith("event"):                    # event streams only; everything else uses the HTTP proxy
            await websocket.close(code=4404)
            return
        base, auth, _ = target
        params = [(k, v) for k, v in websocket.query_params.multi_items() if k != "t"]
        headers = {"Accept": "text/event-stream", "Accept-Encoding": "identity"}
        directory = websocket.query_params.get("directory") or cfg.get("opencode_directory")
        if directory:
            headers["x-opencode-directory"] = directory
        await websocket.accept()
        try:
            async with httpx.AsyncClient(timeout=httpx.Timeout(30, read=None), auth=auth) as client:
                async with client.stream("GET", base + "/" + path, params=params, headers=headers) as up:
                    if up.status_code != 200:
                        await websocket.close(code=4502, reason=f"OpenCode answered {up.status_code}")
                        return

                    async def pump():
                        async for chunk in up.aiter_text():
                            await websocket.send_text(chunk)

                    async def watch():
                        while (await websocket.receive())["type"] != "websocket.disconnect":
                            pass

                    tasks = [asyncio.create_task(pump()), asyncio.create_task(watch())]
                    try:
                        await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                    finally:
                        for task in tasks:
                            task.cancel()
                        await asyncio.gather(*tasks, return_exceptions=True)
        except httpx.HTTPError:
            with contextlib.suppress(RuntimeError):
                await websocket.close(code=1011, reason="Could not reach OpenCode")
            return
        with contextlib.suppress(RuntimeError):
            await websocket.close()

    @app.websocket(OC_PREFIX + "/{path:path}")
    async def opencode_websocket(websocket: WebSocket, path: str):
        """HTTP middleware does not guard upgrades, so check the same AVS cookie and peer network here."""
        import asyncio
        import base64
        import contextlib
        from urllib.parse import urlencode
        import websockets
        if not websocket.client or not core.allowed(websocket.client.host, cfg) or not ok(websocket.cookies.get(COOKIE)):
            await websocket.close(code=4401)
            return
        target = opencode_target()
        if not target:
            await websocket.close(code=4503)
            return
        base, auth, _ = target
        query = urlencode([(k, v) for k, v in websocket.query_params.multi_items() if k != "t"])
        uri = ("wss:" if base.startswith("https:") else "ws:") + base.split(":", 1)[1] + "/" + path + (("?" + query) if query else "")
        headers = {"Authorization": "Basic " + base64.b64encode((auth[0] + ":" + auth[1]).encode()).decode()} if auth else {}
        await websocket.accept()
        try:
            async with websockets.connect(uri, origin=base, additional_headers=headers, proxy=None, max_size=None) as upstream:
                async def downstream():
                    async for message in upstream:
                        if isinstance(message, bytes):
                            await websocket.send_bytes(message)
                        else:
                            await websocket.send_text(message)

                async def upstream_messages():
                    while True:
                        message = await websocket.receive()
                        if message["type"] == "websocket.disconnect":
                            return
                        if message.get("text") is not None:
                            await upstream.send(message["text"])
                        elif message.get("bytes") is not None:
                            await upstream.send(message["bytes"])

                tasks = [asyncio.create_task(downstream()), asyncio.create_task(upstream_messages())]
                try:
                    await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                finally:
                    for task in tasks:
                        task.cancel()
                    await asyncio.gather(*tasks, return_exceptions=True)
        except Exception:
            with contextlib.suppress(RuntimeError):
                await websocket.close(code=1011)
            raise
        with contextlib.suppress(RuntimeError):
            await websocket.close()

    @app.post("/api/push")
    async def push(request: Request):
        """The phone says where its push distributor wants alerts ("" = back to the ntfy topic)."""
        try:
            url = str((await request.json()).get("endpoint", ""))
        except ValueError:
            raise HTTPException(400, "Expected JSON")
        if url and (not re.match(r"^https?://[^\s]+$", url) or len(url) > 1000):
            raise HTTPException(400, "Not a web address")
        core.set_push_endpoint(url)
        return {"ok": True}

    @app.post("/api/upload")
    async def upload(files: list[UploadFile] = File(...)):
        limit = cfg["max_upload_mb"] * 1024 * 1024
        saved, paths = [], []
        for f in files:
            dest = core.unique(root / "inbox", f.filename or "file")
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
            saved.append(dest.name)
            paths.append(str(dest))
        import shutil, subprocess
        if shutil.which("notify-send"):                              # a desktop note on the PC too
            subprocess.Popen(["notify-send", "-a", "AVS", "File from your phone", ", ".join(saved)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return {"saved": saved, "paths": paths}

    @app.get("/api/comments")
    def comments_get(page: str = ""):
        return core.comments_for(root, page)

    @app.put("/api/comments")
    async def comments_put(request: Request):
        try:
            b = await request.json()
            page, item, text = b["page"], b.get("item", ""), b.get("text", "")
            title, src = str(b.get("title", ""))[:300], str(b.get("src", ""))[:1000]
        except (ValueError, KeyError, TypeError):
            raise HTTPException(400, "A comment needs a page and text.")
        if not all(isinstance(x, str) for x in (page, item, text)) or not 0 < len(page) <= 1000 or len(item) > 400 or len(text) > 20000:
            raise HTTPException(400, "That comment is too long or malformed.")
        core.comment_set(root, page, item, text, title, src)
        import shutil, subprocess
        if text.strip() and shutil.which("notify-send"):                    # a desktop note on the PC too
            subprocess.Popen(["notify-send", "-a", "AVS", "Comment from your phone", f"{title or page}: {text[:120]}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        return {"ok": True}

    @app.get("/v/{tok}/{path:path}")
    def view_file(tok: str, path: str):
        p = core.inside(root / "view", path)
        if not p or not p.is_file():
            raise HTTPException(404)
        if p.suffix == ".html":                          # opening a page counts as using it, so a Markdown build stays while it is read
            view.touch(root, path.partition("/")[0])
        return FileResponse(p, headers=CORS)            # a framed page has no origin of its own: its module scripts and fetches need this

    @app.get("/p/{tok}/{port}/{path:path}")
    async def passthrough(tok: str, port: int, path: str, request: Request):
        """A page or dashboard running on this PC (e.g. http://localhost:8090), fetched here and handed on. Pages should use relative links."""
        import httpx
        from fastapi.responses import StreamingResponse
        if port == cfg["port"] or not 1 <= port <= 65535:
            raise HTTPException(400, "That port cannot be shown.")
        client = httpx.AsyncClient(timeout=httpx.Timeout(30, read=None))
        fwd = {k: v for k, v in request.headers.items() if k.lower() in ("range", "if-range", "accept", "accept-language")}
        try:
            up = await client.send(client.build_request("GET", f"http://127.0.0.1:{port}/{path}", params=dict(request.query_params), headers=fwd), stream=True)
        except httpx.HTTPError:
            await client.aclose()
            raise HTTPException(502, f"Nothing is answering on port {port} of the PC.")
        keep = {k: v for k, v in up.headers.items() if k.lower() in ("content-type", "content-length", "content-range", "accept-ranges", "last-modified")}
        st = core.get_state(root)                        # a page may read (GET) only the port it was given with `avs view --api`, or its own server
        if port in (st.get("api") or []) or (st.get("kind") == "proxy" and st.get("port") == port):
            keep.update(CORS)

        if up.headers.get("content-type", "").startswith("text/html") and up.status_code == 200:      # make "/a/x" links point back through here
            import re
            raw = await up.aread()
            await up.aclose(); await client.aclose()
            pre = f"/p/{tok}/{port}/"
            text = re.sub(r'(\b(?:src|href|action|poster)=["\'])/(?!/)', lambda m: m.group(1) + pre, raw.decode("utf-8", "replace"))
            return Response(text.encode(), media_type="text/html; charset=utf-8", headers={k: v for k, v in keep.items() if k in CORS})

        async def body():
            try:
                async for chunk in up.aiter_raw():
                    yield chunk
            finally:
                await up.aclose()
                await client.aclose()
        return StreamingResponse(body(), status_code=up.status_code, headers=keep)

    return app


def main():
    import threading

    import uvicorn
    from . import relay
    cfg = core.load_config()
    if cfg.get("tunnel_only") and not cfg["relay"]:
        raise SystemExit('avs: "tunnel_only" needs "relay": true, or nothing could reach this PC.')

    def sweep():                                    # the config is re-read each time so a change applies at once
        n = 0
        while True:
            now = core.load_config(create=False)
            try:
                view.scrap_idle(core.root_of(cfg), now["view_keep_hours"])          # every 5 minutes: Markdown builds idle past view_keep_hours
                if n % 12 == 0:                                                     # hourly, opt-in: outbox files older than outbox_keep_days
                    core.clean_outbox(core.root_of(cfg), now["outbox_keep_days"])
            except OSError:
                pass
            n += 1
            time.sleep(300)
    threading.Thread(target=sweep, daemon=True).start()
    if cfg["relay"]:
        threading.Thread(target=relay.run_forever, args=(cfg, threading.Event()), daemon=True).start()
    host = "127.0.0.1" if cfg.get("tunnel_only") else "0.0.0.0"
    app = make_app(cfg)
    protocol = access.guarded_protocol(cfg)
    servers = [uvicorn.Server(uvicorn.Config(app, http=protocol, host=host, port=cfg["port"], log_level="warning", proxy_headers=False,
                                                    timeout_graceful_shutdown=3))]
    if cfg.get("tls_port") and not cfg.get("tunnel_only"):
        # the same app over TLS on the home network, for AVS Code (§6b of code-app/docs/TERMINAL-DESIGN.md)
        cert, key = core.tls_files(cfg)
        servers.append(uvicorn.Server(uvicorn.Config(app, http=protocol, host=host, port=cfg["tls_port"], log_level="warning", proxy_headers=False,
                                                     ssl_certfile=str(cert), ssl_keyfile=str(key), timeout_graceful_shutdown=3)))

    import asyncio
    import contextlib
    import signal

    for sv in servers:                              # one handler for both: each Server's own would stop only itself
        sv.capture_signals = contextlib.nullcontext

    async def serve():
        loop = asyncio.get_running_loop()

        def stop():
            h = app.state.terms.get("h")
            if h and not getattr(h, "_saved_on_stop", False):
                h._saved_on_stop = True
                with contextlib.suppress(Exception):
                    h.save_all(force=True, stopping=True)   # first, while the sessions still run: they come back on start
            for sv in servers:
                if sv.should_exit:
                    sv.force_exit = True            # a second signal: do not wait for open connections
                sv.should_exit = True
        for sig in (signal.SIGINT, signal.SIGTERM):
            loop.add_signal_handler(sig, stop)
        await asyncio.gather(*(sv.serve() for sv in servers))
    try:                                            # the loop uvicorn.run would pick (uvloop when installed)
        import uvloop
        factory = uvloop.new_event_loop
    except ImportError:
        factory = None
    with asyncio.Runner(loop_factory=factory) as runner:
        runner.run(serve())


if __name__ == "__main__":
    main()
