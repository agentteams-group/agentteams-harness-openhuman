"""Supply a Worker token and live Matrix relay to one native OpenHuman shell."""

from contextlib import nullcontext
import json
import os
from pathlib import Path
import stat
import sys
from tempfile import TemporaryDirectory
from threading import Event, Thread

sys.path.insert(0, "/opt/agentteams/scripts/lib")
from agentteams_prompt_origin import prompt_origin_relay


def run(workspace, uid, source):
    root = Path(os.environ["AGENTTEAMS_WORKER_HOME"]).resolve()
    workspace = Path(workspace).resolve()
    signer = Path(os.environ["AGENTTEAMS_OPENHUMAN_PROMPT_ORIGIN_SIGNER"])
    info = signer.stat()
    if (os.geteuid() != 0 or not stat.S_ISSOCK(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o077
            or root.is_relative_to("/root") or not workspace.is_relative_to(root / "workspace")):
        raise RuntimeError("Protected OpenHuman requires a dedicated workspace and a root-only signer")
    for parent in workspace.parents:
        if not parent.is_relative_to("/opt/agent-data"):
            break
        parent.chmod(0o755)
    for _, directories, files, fd in os.fwalk(workspace, follow_symlinks=False):
        os.fchown(fd, uid, 1000)
        for name in (*directories, *files):
            os.chown(name, uid, 1000, dir_fd=fd, follow_symlinks=False)
    agent = os.getenv("AGENTTEAMS_WORKER_CR_NAME") or os.environ["AGENTTEAMS_WORKER_NAME"]
    revoked = Event()
    closed = Event()

    def watch_control():
        if sys.stdin.buffer.read(1):
            revoked.set()
            sys.stdin.buffer.read(1)
        revoked.set()
        closed.set()

    Thread(target=watch_control, daemon=True).start()
    relay = prompt_origin_relay(signer, agent, source, uid, active=lambda: not revoked.is_set()) if source else nullcontext()
    with TemporaryDirectory(prefix="at-openhuman-shell-", dir="/tmp") as private, relay as socket:
        directory = Path(private)
        directory.chmod(0o711)
        token = directory / "token"
        token.write_bytes(Path(os.getenv("AGENTTEAMS_AUTH_TOKEN_FILE") or "/var/run/secrets/agentteams/token").read_bytes())
        os.chown(token, uid, 1000)
        token.chmod(0o400)
        print(json.dumps([str(token), socket or ""]), flush=True)
        closed.wait()


if __name__ == "__main__":
    run(sys.argv[1], int(sys.argv[2]), sys.argv[3])
