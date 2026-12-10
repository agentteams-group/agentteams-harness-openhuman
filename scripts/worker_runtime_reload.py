"""Project a valid Controller Worker snapshot for the next native Matrix turn."""
import json
import logging
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit

import yaml

from agentteams_skill_warnings import check_skill, report_warnings
from worker_runtime_config import WORKER_CONFIG_REFRESH_SECONDS, project, refresh_worker_snapshot, sync_skill_files


def skill_names(names: list) -> set[str]:
    if not isinstance(names, list) or any(
        not isinstance(name, str) or not name or name.startswith(".")
        or Path(name).name != name or "\\" in name for name in names
    ):
        raise ValueError("invalid OpenHuman Skill assignment")
    return set(names)


def prepare_skill_cache(home: Path, assigned: set[str], storage: str | None = None) -> Path:
    manifest = home / "runtime/openhuman-managed-skills.json"
    previous = skill_names(json.loads(manifest.read_text())["skills"]) if manifest.is_file() else set()
    managed = previous | assigned
    if storage and managed != previous:
        # Persist ownership through Worker replacement so revoked packages left
        # in storage cannot reappear through the legacy startup mirror.
        with tempfile.TemporaryDirectory(dir=manifest.parent) as directory:
            staged = Path(directory) / manifest.name
            publish(staged, {"skills": sorted(managed)})
            subprocess.run(["mc", "cp", str(staged), f"{storage}/runtime/{manifest.name}"],
                           check=True, capture_output=True, timeout=4)
            staged.replace(manifest)
    cache = home / "workspace/.agentteams/assigned-skills"
    if managed:
        cache.mkdir(parents=True, exist_ok=True)
    for name in managed:
        target = cache / name
        for legacy in (home / "skills" / name, home / "workspace/skills" / name):
            if legacy.is_symlink():
                legacy.unlink()
            elif legacy.is_dir():
                if not target.exists() and not target.is_symlink():
                    legacy.replace(target)
                else:
                    shutil.rmtree(legacy)
    return cache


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
    assigned = skill_names(desired.get("skills") or [])
    skill_root = prepare_skill_cache(home, assigned, f"{prefix.rstrip('/')}/agents/{worker}")
    for name in sorted(assigned):
        cache = skill_root / name
        try:
            sync_skill_files(prefix, worker, name, cache)
        except (OSError, ValueError, subprocess.SubprocessError, yaml.YAMLError) as error:
            warnings.append(f"Skill {name}: sync failed ({type(error).__name__})")
        try:
            check_skill(cache)
            for script in cache.rglob("*.sh"):
                if script.is_file() and not script.is_symlink():
                    script.chmod(script.stat().st_mode | 0o111)
            skills.append(f"\nYour assigned Skill instructions: {name}\nSkill directory: {cache}\n" + (cache / "SKILL.md").read_text())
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
    path = Path(os.environ["TEAMHARNESS_RUNTIME_CONFIG"])
    worker = os.environ["AGENTTEAMS_WORKER_NAME"]
    prefix = os.environ["AGENTTEAMS_STORAGE_PREFIX"]
    if sys.argv[1:] == ["--prepare"]:
        record = yaml.safe_load(path.read_text())
        prepare_skill_cache(path.parent.parent, skill_names(record.get("desired", {}).get("skills") or []))
    else:
        watch(path, Path(os.environ["AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW"]), worker, prefix)
