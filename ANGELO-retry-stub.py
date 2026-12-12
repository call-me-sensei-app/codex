#!/usr/bin/env python3
"""Local stand-in for a Responses endpoint, for the retry-notice smoke (no network, no keys).

The first POST to /v1/responses gets 429 with `Retry-After: <seconds>`; every later one gets a
minimal streamed response. Each request is logged to stderr with a monotonic timestamp.
Usage: ANGELO-retry-stub.py PORT [RETRY_AFTER_SECONDS]
"""

import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = int(sys.argv[1])
RETRY_AFTER = sys.argv[2] if len(sys.argv) > 2 else "2"
lock = threading.Lock()
responses_posts = 0


def sse(events):
    out = []
    for event in events:
        out.append(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n")
    return "".join(out).encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        sys.stderr.write(f"{time.monotonic():.3f} GET {self.path}\n")
        body = b'{"models": []}' if "models" in self.path else b"{}"
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        global responses_posts
        length = int(self.headers.get("Content-Length") or 0)
        self.rfile.read(length)
        if not self.path.endswith("/responses"):
            sys.stderr.write(f"{time.monotonic():.3f} POST {self.path} -> 404\n")
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        with lock:
            responses_posts += 1
            n = responses_posts
        if n == 1:
            sys.stderr.write(f"{time.monotonic():.3f} POST {self.path} #{n} -> 429 Retry-After {RETRY_AFTER}\n")
            body = json.dumps({"error": {"code": "rate_limit_exceeded", "message": "stub rate limit"}}).encode()
            self.send_response(429)
            self.send_header("Retry-After", RETRY_AFTER)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        sys.stderr.write(f"{time.monotonic():.3f} POST {self.path} #{n} -> 200 stream\n")
        rid = f"resp_{n}"
        body = sse([
            {"type": "response.created", "response": {"id": rid}},
            {"type": "response.output_item.done", "item": {"type": "message", "role": "assistant", "id": f"msg_{n}", "content": [{"type": "output_text", "text": "ok"}]}},
            {"type": "response.completed", "response": {"id": rid, "usage": {"input_tokens": 0, "input_tokens_details": None, "output_tokens": 0, "output_tokens_details": None, "total_tokens": 0}}},
        ])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
