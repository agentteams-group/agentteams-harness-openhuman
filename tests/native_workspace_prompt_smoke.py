"""Exercise native Matrix session reuse with an isolated Tuwunel and model endpoint."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
from threading import Thread
import time
from urllib.parse import quote
from urllib.request import Request, urlopen
from uuid import uuid4

import yaml

from native_headless_gateway_smoke import KEY, configure


class Endpoint(BaseHTTPRequestHandler):
    content = ""
    requests = []

    def log_message(self, *_):
        pass

    def reply(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path != "/api/v1/workers/worker/prompt":
            self.send_error(404)
            return
        assert self.path == "/api/v1/workers/worker/prompt"
        assert self.headers["Authorization"] == "Bearer fixture-controller-token"
        self.reply({"content": type(self).content, "etag": '"fixture"'})

    def do_POST(self):
        assert self.headers["Authorization"] == f"Bearer {KEY}"
        type(self).requests.append(json.loads(self.rfile.read(int(self.headers["Content-Length"]))))
        self.reply({"id": "fixture", "object": "chat.completion", "created": 1, "model": "fixture-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "workspace smoke done"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}})


def matrix(endpoint, method, path, *, token=None, body=None):
    headers = {"Content-Type": "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    request = Request(endpoint + "/_matrix/client/v3/" + path, method=method, headers=headers,
                      data=json.dumps(body).encode() if body is not None else None)
    with urlopen(request, timeout=10) as result:
        return json.load(result)


def run(root, endpoint, homeserver):
    def register(role):
        return matrix(homeserver, "POST", "register", body={"username": role + uuid4().hex[:12],
            "password": "workspace-fixture-password", "auth": {"type": "m.login.registration_token",
                "token": os.environ["AGENTTEAMS_TEST_MATRIX_REGISTRATION_TOKEN"]}})

    worker, human = register("worker"), register("human")
    room = matrix(homeserver, "POST", "createRoom", token=human["access_token"],
                  body={"is_direct": True, "invite": [worker["user_id"]]})["room_id"]
    matrix(homeserver, "POST", "join/" + quote(room, safe=""), token=worker["access_token"], body={})

    environment, workspace, _ = configure(root, endpoint, managed=True,
                                          matrix={**worker, "homeserver": homeserver, "room_id": room,
                                                  "dm": {"policy": "allowlist", "allowFrom": [human["user_id"]]}})
    environment.pop("AGENTTEAMS_PROCESS_ID", None)
    runtime = root / "runtime/runtime.yaml"
    record = yaml.safe_load(runtime.read_text())
    record["desired"]["promptSource"] = "workspace-v1"
    runtime.write_text(yaml.safe_dump(record))
    # Seed collaboration context as the Worker entrypoint does in workspace mode.
    (workspace / "SOUL.md").write_text("Pinned workspace collaboration fixture")

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    environment.update(AGENTTEAMS_CONTROLLER_URL=endpoint, AGENTTEAMS_WORKER_CR_NAME="worker",
        AGENTTEAMS_AUTH_TOKEN="fixture-controller-token", AGENTTEAMS_WORKSPACE_PROMPT="true",
        TEAMHARNESS_RUNTIME_CONFIG=str(runtime), AGENTTEAMS_WORKER_MATRIX_TOKEN=worker["access_token"],
        AGENTTEAMS_MATRIX_URL=homeserver, OPENHUMAN_CORE_HOST="127.0.0.1", OPENHUMAN_CORE_PORT=str(port),
        RUST_LOG="info")

    log_path = root / "core.log"
    with log_path.open("w+") as log:
        agent = subprocess.Popen(["openhuman-core", "serve"], cwd=root, env=environment, stdout=log, stderr=log)
        try:
            for _ in range(120):
                assert agent.poll() is None, "OpenHuman exited before accepting Matrix messages"
                if "Matrix channel listening on room" in log_path.read_text():
                    break
                time.sleep(0.25)
            else:
                raise RuntimeError("OpenHuman service failed to start")
            for index, revision in enumerate(("first-private-revision", "second-private-revision", "")):
                Endpoint.content = revision
                marker = "Reply normally " + str(index)
                body = worker["user_id"] + " " + marker
                matrix(homeserver, "PUT", "rooms/" + quote(room, safe="") + "/send/m.room.message/" + uuid4().hex,
                       token=human["access_token"], body={"msgtype": "m.text", "body": body,
                            "m.mentions": {"user_ids": [worker["user_id"]]}})
                for _ in range(120):
                    matching = [request for request in Endpoint.requests if marker in json.dumps(request)]
                    if matching:
                        break
                    time.sleep(0.25)
                else:
                    raise RuntimeError(f"Matrix message did not reach the OpenHuman model ({len(Endpoint.requests)} requests)")
                sent = json.dumps(matching[-1], ensure_ascii=False)
                assert sent.count("-private-revision") == int(bool(revision))
                assert not revision or revision in sent
                assert sent.count("Pinned workspace collaboration fixture") == 1
                if index:
                    assert "workspace smoke done" in sent, "Conversation history was not resumed"
                replies_path = "rooms/" + quote(room, safe="") + "/messages?dir=b&limit=20"
                for _ in range(120):
                    timeline = matrix(homeserver, "GET", replies_path, token=human["access_token"])["chunk"]
                    replies = [event for event in timeline if event.get("sender") == worker["user_id"]
                               and "workspace smoke done" in event.get("content", {}).get("body", "")]
                    if len(replies) == index + 1:
                        break
                    time.sleep(0.25)
                else:
                    raise RuntimeError("Native reply was not delivered to the Matrix room")
            for path in root.rglob("*.jsonl"):
                assert b"-private-revision" not in path.read_bytes(), "Native log stored the private prompt"
        except BaseException:
            log.seek(0)
            print(log.read()[-4000:])
            raise
        finally:
            agent.terminate()
            try:
                agent.wait(timeout=10)
            except subprocess.TimeoutExpired:
                agent.kill()
                agent.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory, ThreadingHTTPServer(("127.0.0.1", 0), Endpoint) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            run(Path(directory), f"http://127.0.0.1:{server.server_port}", os.environ["AGENTTEAMS_TEST_MATRIX_URL"])
        finally:
            server.shutdown()
    print("PASS: real OpenHuman Matrix session uses each committed workspace prompt once")
