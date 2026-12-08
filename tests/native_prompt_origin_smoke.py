"""Exercise the native OpenHuman shell and agt shim with an isolated relay."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread

from native_headless_gateway_smoke import KEY, configure, run


class Model(BaseHTTPRequestHandler):
    command = ""
    sent_tool = False
    tool_results = []
    requests = []

    def do_POST(self):
        assert self.headers["Authorization"] == f"Bearer {KEY}"
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        type(self).requests.append(request)
        type(self).tool_results.extend(msg for msg in request["messages"] if msg.get("role") == "tool" or
                                       str(msg.get("content", "")).startswith("[Tool results]"))
        result = {"role": "assistant", "content": "PROMPT_SMOKE_DONE"}
        if not type(self).sent_tool:
            type(self).sent_tool = True
            args = {"command": type(self).command}
            if any(tool.get("function", {}).get("name") == "shell" for tool in request.get("tools", [])):
                result = {"role": "assistant", "content": None, "tool_calls": [
                    {"id": "fixture-call", "type": "function", "function": {"name": "shell", "arguments": json.dumps(args)}},
                ]}
            else:
                result["content"] = "<tool_call>" + json.dumps({"name": "shell", "arguments": args}) + "</tool_call>"
        data = json.dumps({"id": "fixture", "object": "chat.completion", "created": 1, "model": "fixture-model",
                           "choices": [{"index": 0, "message": result, "finish_reason": "tool_calls" if result.get("tool_calls") else "stop"}],
                           "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


def smoke(_cli, target, source_file, etag):
    with TemporaryDirectory(prefix="openhuman-prompt-origin-") as directory, ThreadingHTTPServer(("127.0.0.1", 0), Model) as model:
        root = Path(directory)
        Thread(target=model.serve_forever, daemon=True).start()
        try:
            env, _, actions = configure(root, f"http://127.0.0.1:{model.server_port}")
            run(env, "config", "update_autonomy_settings", "--level", "supervised",
                "--allowed_commands", '["agt"]', "--auto_approve", '["shell"]')
            prompt = actions / "AGENTS.md"
            shutil.copyfile(source_file, prompt)
            token_file = root / "cli.token"
            token_file.write_text(os.environ["AGENTTEAMS_AUTH_TOKEN"])
            cli_env = root / ".agentteams-cli.env"
            cli_env.write_text("\n".join([
                "export AGENTTEAMS_CONTROLLER_URL=" + shlex.quote(os.environ["AGENTTEAMS_CONTROLLER_URL"]),
                "export AGENTTEAMS_AUTH_TOKEN_FILE=" + shlex.quote(str(token_file)),
                "export AGENTTEAMS_PROMPT_ORIGIN_SOCKET=" + shlex.quote(os.environ["AGENTTEAMS_PROMPT_ORIGIN_SOCKET"]),
            ]) + "\n")
            for name in ("AGENTTEAMS_AUTH_TOKEN", "AGENTTEAMS_PROMPT_ORIGIN_SOCKET"):
                env.pop(name, None)
            for path in (root, *root.rglob("*")):
                os.chown(path, 1000, 1000, follow_symlinks=False)
            Model.command = shlex.join(["agt", "prompt", "set", "--worker", target, "--file", str(prompt), "--etag", etag])
            response = subprocess.run(
                ["setpriv", "--reuid", "1000", "--regid", "1000", "--clear-groups", "--no-new-privs", "openhuman-core",
                 "call", "--method", "openhuman.agent_chat", "--params", json.dumps({"message": "Run the fixture shell command."})],
                env=env, capture_output=True, text=True, timeout=35,
            )
            assert response.returncode == 0 and "PROMPT_SMOKE_DONE" in response.stdout, (response.stdout, response.stderr)
            assert Model.tool_results and not any(
                'status="error"' in str(item.get("content")) for item in Model.tool_results
            ), ([request["messages"][-1] for request in Model.requests], response.stdout[-1200:])
        finally:
            model.shutdown()
    print("PASS: OpenHuman native shell used the protected prompt relay")


if __name__ == "__main__":
    smoke(*sys.argv[1:])
