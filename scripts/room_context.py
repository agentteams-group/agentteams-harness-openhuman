"""Serve the last OpenHuman Matrix model request, never a cumulative bill."""
import fcntl
import hashlib
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def purge(room):
    root = Path(os.environ["AGENTTEAMS_WORKER_HOME"])
    key = hashlib.sha256(room.encode()).hexdigest()
    context = Path(os.environ["AGENTTEAMS_CONTEXT_DIR"]) / key
    with context.with_suffix(".lock").open("a") as guard:
        try:
            fcntl.flock(guard, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return {"purged": False}
        # Keep the fence until restart, including across retries after a partial
        # deletion. The Controller validates the room before invoking us.
        context.with_suffix(".retired").touch()
        context.unlink(missing_ok=True)
        for ext in ("json", "tmp"):
            (root / "runtime/openhuman-topic-sessions" / f"{key}.{ext}").unlink(missing_ok=True)
        for path in (root / "runtime/openhuman-message-sessions").glob("*.json"):
            scope = json.loads(path.read_bytes()).get("scope")
            if isinstance(scope, list) and len(scope) == 2 and scope[0] == room:
                encoded = json.dumps(scope, ensure_ascii=False, separators=(",", ":")).encode()
                if path.stem != hashlib.sha256(encoded).hexdigest():
                    raise ValueError("Mismatched message session identity")
                path.unlink(missing_ok=True)
        for path in (root / ".agentteams/matrix-sessions").glob("*.json"):
            receipts = json.loads(path.read_bytes()).get("receipts", [])
            if not receipts or any(r.get("room_id") != room for r in receipts):
                continue
            if not any(path.stem == hashlib.sha256((room + "\0" + r["event_id"]).encode()).hexdigest()
                       for r in receipts):
                raise ValueError("Mismatched native session identity")
            path.unlink(missing_ok=True)
        return {"purged": True}


def request(room, action):
    if action == "purge":
        return purge(room)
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
        handler = context_handler(Base, lambda: os.getenv("AGENTTEAMS_WORKER_MATRIX_TOKEN"), request, allow_topic_purge=True)
        server = ThreadingHTTPServer(("0.0.0.0", int(os.getenv("AGENTTEAMS_CONSOLE_PORT", "8088"))), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
    except (ImportError, OSError):
        print("Room context service unavailable", flush=True)
    serve(Receipts(Path(os.environ["AGENTTEAMS_WORKER_HOME"])), "openhuman")
