#!/usr/bin/env python3
"""Tiny fake OpenAI-compatible server for testing ibd without loading a real model.

Usage: mock-openai.py [port]   (or PORT env). Streams one word every DELAY seconds (default 0.2),
WORDS words in total (default 10). Also accepts POST /v1/vram like RustingStrata.
"""
import json, os, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1] if len(sys.argv) > 1 else os.environ.get("PORT", "18080"))
DELAY = float(os.environ.get("DELAY", "0.2"))
WORDS = int(os.environ.get("WORDS", "10"))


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

    def do_GET(self):
        if self.path == "/v1/models":
            return self._json(200, {"object": "list", "data": [{"id": "mock", "object": "model"}]})
        self._json(404, {"error": "not found"})

    def do_POST(self):
        n = int(self.headers.get("content-length", 0))
        req = json.loads(self.rfile.read(n) or b"{}")
        if self.path == "/v1/vram":
            print("mock: vram hook", req, flush=True)
            return self._json(200, {"ok": True})
        if self.path != "/v1/chat/completions":
            return self._json(404, {"error": "not found"})
        if not req.get("stream"):
            time.sleep(DELAY * WORDS)
            return self._json(200, {"choices": [{"message": {"role": "assistant", "content": "hello " * WORDS}}]})
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        for i in range(WORDS):
            chunk = {"choices": [{"delta": {"content": f"word{i} "}}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
            self.wfile.flush()
            time.sleep(DELAY)
        self.wfile.write(b"data: [DONE]\n\n")


print(f"mock: listening on 127.0.0.1:{PORT}", flush=True)
ThreadingHTTPServer(("127.0.0.1", PORT), H).serve_forever()
