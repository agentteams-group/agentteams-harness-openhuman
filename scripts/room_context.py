"""Serve the last OpenHuman Matrix model request, never a cumulative bill."""
import hashlib
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def request(room, action):
    # History is per sender and may be task-bound. The overflow fallback
    # truncates history, so it must never be exposed as a summary operation.
    if action != "get":
        return {"status": "unsupported", "read_only": True}
    path = Path(os.environ["AGENTTEAMS_CONTEXT_DIR"]) / hashlib.sha256(room.encode()).hexdigest()
    try:
        with path.open("rb") as source:
            used, window = json.loads(source.read(128))
        if type(used) is int and used >= 0 and type(window) is int and window > 0:
            return {"status": "ready", "read_only": True, "used_tokens": used, "window_tokens": window}
    except (OSError, ValueError, TypeError):
        pass
    return {"status": "unavailable", "read_only": True}


class Base(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_error(404)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    from agentteams_receipts import Receipts, serve
    try:
        from chat_context_http import context_handler
        handler = context_handler(Base, lambda: os.getenv("AGENTTEAMS_WORKER_MATRIX_TOKEN"), request)
        server = ThreadingHTTPServer(("0.0.0.0", int(os.getenv("AGENTTEAMS_CONSOLE_PORT", "8088"))), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
    except (ImportError, OSError):
        print("Room context service unavailable", flush=True)
    serve(Receipts(Path(os.environ["AGENTTEAMS_WORKER_HOME"])), "openhuman")
