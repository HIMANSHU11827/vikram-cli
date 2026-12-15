#!/usr/bin/env python3
"""Minimal OpenAI-compatible SSE server to exercise vikram-os end to end.

Turn 1: model asks for fs.read on main.rs
Turn 2: model answers with the file contents summarised
"""
import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CALLS = {"n": 0}
LOCK = threading.Lock()


def sse(obj):
    return f"data: {json.dumps(obj)}\n\n".encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        self.rfile.read(length)
        with LOCK:
            CALLS["n"] += 1
            n = CALLS["n"]

        chunks = []
        if n == 1:
            chunks.append(sse({"choices": [{"index": 0, "delta": {"tool_calls": [{
                "index": 0, "id": "call_a", "type": "function",
                "function": {"name": "fs.read", "arguments": '{"path":"src/main.rs"}'}}]}}]}))
            chunks.append(sse({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}))
        else:
            chunks.append(sse({"choices": [{"index": 0, "delta": {"content": "src/main.rs defines an empty main function."}}]}))
            chunks.append(sse({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}))

        chunks.append(sse({"choices": [], "usage": {"prompt_tokens": 40, "completion_tokens": 12}}))
        chunks.append(b"data: [DONE]\n\n")
        body = b"".join(chunks)

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)
        self.wfile.flush()


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8931
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
