"""Project a valid Controller Worker snapshot for the next native Matrix turn."""
import json
import logging
import os
from pathlib import Path
import subprocess
import tempfile
import time
from urllib.parse import urlsplit

import yaml

from agentteams_skill_warnings import check_skill, report_warnings
from worker_runtime_config import WORKER_CONFIG_REFRESH_SECONDS, project, refresh_worker_snapshot, sync_skill_files


def project_turn(candidate: Path, worker: str, prefix: str) -> dict:
    record = yaml.safe_load(candidate.read_text())
    home = candidate.parent.parent
    compatibility = home / "openclaw.json"
    legacy = None
    if not record.get("desired", {}).get("model") and compatibility.is_file():
        legacy = json.loads(compatibility.read_text())
    native = project(record, "openhuman", worker, legacy)
    desired = record.get("desired", {})
    provider, model = native["agents"]["defaults"]["model"]["primary"].split("/", 1)
    settings = native["models"]["providers"][provider]
    gateway = urlsplit(settings["baseUrl"])
    servers = []
    names = {"teamharness"}
    for server in desired.get("mcpServers") or []:
        name, endpoint = server["name"], server["url"]
        address = urlsplit(endpoint)
        if (not name or name in names or address.scheme not in {"http", "https"}
                or not address.hostname or address.username is not None):
            raise ValueError("invalid OpenHuman MCP assignment")
        names.add(name)
        entry = {"name": name, "endpoint": endpoint}
        if (address.scheme, address.netloc) == (gateway.scheme, gateway.netloc):
            entry["gatewayAuth"] = True
        servers.append(entry)
    skills = []
    warnings = []
    for name in dict.fromkeys(desired.get("skills") or []):
        if not name or name in {".", ".."} or Path(name).name != name or "\\" in name:
            raise ValueError("invalid OpenHuman Skill assignment")
        cache = home / "skills" / name
        try:
            sync_skill_files(prefix, worker, name, cache)
        except (OSError, ValueError, subprocess.SubprocessError, yaml.YAMLError) as error:
            warnings.append(f"Skill {name}: sync failed ({type(error).__name__})")
        try:
            check_skill(cache)
            skills.append(f"\nYour assigned Skill instructions: {name}\n" + (cache / "SKILL.md").read_text())
        except (OSError, ValueError, yaml.YAMLError) as error:
            warnings.append(f"Skill {name}: load failed ({type(error).__name__})")
    report_warnings(warnings)
    return {"model": model, "endpoint": settings["baseUrl"], "keyEnv": record.get("credentials", {}).get("gatewayKeyEnv", "AGENTTEAMS_WORKER_GATEWAY_KEY"),
            "servers": servers, "skills": "\n".join(skills), "pendingSkills": bool(warnings)}


def publish(target: Path, projected: dict) -> None:
    with tempfile.NamedTemporaryFile(dir=target.parent, prefix=".openhuman-runtime-", mode="w", delete=False) as file:
        pending = Path(file.name)
    try:
        pending.write_text(json.dumps(projected))
        pending.replace(target)
    finally:
        pending.unlink(missing_ok=True)


def watch(path: Path, target: Path, worker: str, prefix: str) -> None:
    pending = True
    while True:
        try:
            updated = refresh_worker_snapshot(path, prefix, worker, lambda candidate: project_turn(candidate, worker, prefix))
            if updated is None and pending:
                updated = project_turn(path, worker, prefix)
            if updated is not None:
                pending = True
                publish(target, updated)
                pending = updated["pendingSkills"]
        except (OSError, ValueError, TypeError, KeyError, subprocess.SubprocessError, yaml.YAMLError) as error:
            logging.warning("OpenHuman Worker configuration refresh failed: %s", type(error).__name__)
        time.sleep(WORKER_CONFIG_REFRESH_SECONDS)


if __name__ == "__main__":
    watch(Path(os.environ["TEAMHARNESS_RUNTIME_CONFIG"]),
          Path(os.environ["AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW"]), os.environ["AGENTTEAMS_WORKER_NAME"],
          os.environ["AGENTTEAMS_STORAGE_PREFIX"])
