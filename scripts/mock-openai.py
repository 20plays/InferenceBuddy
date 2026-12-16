#!/usr/bin/env python3
"""Tiny fake OpenAI-compatible server for testing ibd without loading a real model.

Usage: mock-openai.py [port]   (or PORT env). Streams one word every DELAY seconds (default 0.2),
WORDS words in total (default 10), after FIRST_DELAY seconds (default 0, like prefill).
Reports usage at the end when the request asks for it (stream_options.include_usage). Also accepts POST /v1/vram like RustingStrata.
With MOCK_API_KEY set, every request needs `Authorization: Bearer <key>`.
With MOCK_ALLOW_PTRACE=1, any process may attach a debugger (to test ibd's debugger check).
With MOCK_REPLY set, streams that text. Non-streaming replies say which top-level request fields arrived ("fields: ...").
"""
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("PORT", "18080"))
DELAY = float(os.environ.get("DELAY", "0.2"))
WORDS = int(os.environ.get("WORDS", "10"))
FIRST_DELAY = float(os.environ.get("FIRST_DELAY", "0"))
KEY = os.environ.get("MOCK_API_KEY")
# MOCK_REPLY: stream this text instead of "word0 word1 ..." (\n becomes a line break), to try markdown.
REPLY = os.environ.get("MOCK_REPLY", "").replace("\\n", "\n")
PIECES = [p for p in REPLY.replace("\n", " \n ").split(" ") if p] if REPLY else []
if os.environ.get("MOCK_ALLOW_PTRACE") == "1":
    import ctypes
    ctypes.CDLL(None).prctl(0x59616D61, ctypes.c_ulong(-1 & 0xFFFFFFFFFFFFFFFF), 0, 0, 0)  # PR_SET_PTRACER_ANY


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def _json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _authorized(self):
        if KEY and self.headers.get("authorization") != f"Bearer {KEY}":
            self._json(401, {"error": "bad key"})
            return False
        return True

    def do_GET(self):
        if not self._authorized():
            return
        if self.path == "/v1/models":
            return self._json(200, {"object": "list", "data": [{"id": "mock", "object": "model"}]})
        self._json(404, {"error": "not found"})

    def do_POST(self):
        if not self._authorized():
            return
        n = int(self.headers.get("content-length", 0))
        req = json.loads(self.rfile.read(n) or b"{}")
        if self.path == "/v1/vram":
            print("mock: vram hook", req, flush=True)
            return self._json(200, {"ok": True})
        if self.path != "/v1/chat/completions":
            return self._json(404, {"error": "not found"})
        if not req.get("stream"):
            time.sleep(DELAY * WORDS)
            fields = "fields: " + ",".join(sorted(req))
            return self._json(200, {"choices": [{"message": {"role": "assistant", "content": fields}}]})
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        time.sleep(FIRST_DELAY)
        words = len(PIECES) or WORDS
        for i in range(words):
            text = (PIECES[i] + ("" if PIECES[i] == "\n" else " ")) if PIECES else f"word{i} "
            chunk = {"choices": [{"delta": {"content": text}}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
            self.wfile.flush()
            if i < words - 1:
                time.sleep(DELAY)
        stop = {"choices": [{"delta": {}, "finish_reason": "stop"}]}
        self.wfile.write(f"data: {json.dumps(stop)}\n\n".encode())
        if (req.get("stream_options") or {}).get("include_usage"):
            usage = {"choices": [], "usage": {"prompt_tokens": 7, "completion_tokens": words}}
            self.wfile.write(f"data: {json.dumps(usage)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")


print(f"mock: listening on 127.0.0.1:{PORT}", flush=True)
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
