"""Pairing checks shared by the socket listener and the HTTP app."""
import base64
import ctypes
import hmac
import json
import time
from urllib.parse import unquote

import httptools
from starlette.requests import Request
from uvicorn.protocols.http.httptools_impl import HttpToolsProtocol

from . import chat, core



def _binding(lib):
    fn = lib.avs_authorize_v1
    fn.argtypes = (ctypes.c_char_p, ctypes.c_size_t, ctypes.c_void_p)
    fn.restype = ctypes.c_uint16
    return fn


# The credential policy lives in native/src/access.rs. AVS does not start without it.
_verify = _binding(chat._lib)


def matches(given, token):
    return bool(given) and hmac.compare_digest(given.encode(), token.encode())


def proof(token, message):
    """Client side of the discovery handshake: sign "ping/<host>/<nonce>", check "pong/<host>/<nonce>"."""
    return base64.urlsafe_b64encode(hmac.digest(token.encode(), message.encode(), "sha256")).rstrip(b"=").decode()


def authorize(request, cfg, upgrade=False):
    """0 allows, 303 pairs (sets the cookie), anything else is the HTTP status to refuse with.
    A verified discovery ping also sets request.state.pong."""
    if not request.client or not core.allowed(request.client.host, cfg):
        return 403
    fields = dict(method=request.method, path=request.scope["path"], upgrade=upgrade,
                  host=request.headers.get("host", ""), cookie=request.cookies.get("avs", ""),
                  hook=request.headers.get("x-avs-token", ""), query_token=request.query_params.get("t", ""),
                  ping=request.headers.get("x-avs-ping", ""))
    raw = json.dumps(dict(token=cfg["token"], request=fields, now=time.time())).encode()
    pong = ctypes.create_string_buffer(44)
    status = _verify(raw, len(raw), pong)
    if status == 0 and pong.value:
        request.state.pong = pong.value.decode()
    return 403 if status == 500 else status


def guarded_protocol(cfg):
    """Drop the origin socket before Uvicorn schedules an app task or upgrades to WebSocket."""
    # Both listeners share one event loop. Only authenticated probes can fill this cache.
    seen = {}

    def fresh(pong):
        now = time.monotonic()
        while seen and next(iter(seen.values())) <= now:
            del seen[next(iter(seen))]
        if pong in seen or len(seen) >= 16384:
            return False
        seen[pong] = now + 241
        return True

    class PairedHTTP(HttpToolsProtocol):
        denied = False

        def on_headers_complete(self):
            if self.denied:
                return
            try:
                url = httptools.parse_url(self.url)
                scope = dict(self.scope, method=self.parser.get_method().decode("ascii"),
                             path=unquote(url.path.decode("ascii")), query_string=url.query or b"")
                request = Request(scope)
                status = authorize(request, cfg, self.parser.should_upgrade())
                if status == 0 and (pong := getattr(request.state, "pong", None)) and not fresh(pong):
                    status = 401
            except (ValueError, AttributeError, httptools.HttpParserError):
                status = 403
            if status in (0, 303):
                return super().on_headers_complete()
            self.denied = True
            self.transport.abort()

        # The parser can still have body bytes or an upgrade in the same input buffer.
        def on_body(self, body):
            if not self.denied:
                super().on_body(body)

        def on_message_complete(self):
            if not self.denied:
                super().on_message_complete()

        def handle_websocket_upgrade(self):
            if not self.denied:
                super().handle_websocket_upgrade()

        def send_400_response(self, msg):
            self.transport.abort()

    return PairedHTTP
