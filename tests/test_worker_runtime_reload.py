"""Exercise live model, MCP and Skill projection with the pinned Core helpers."""
import os
from pathlib import Path
import subprocess
import sys

import yaml

ROOT = Path(__file__).resolve().parents[1]
AT = Path(os.getenv("AT_SOURCE", "/opt/agentteams"))
sys.path[:0] = [str(ROOT / "scripts"), str(AT / "shared/lib"), "/opt/agentteams/scripts/lib"]

import worker_runtime_reload as reload


def test_projects_next_turn_and_keeps_valid_skill_when_transfer_fails(tmp_path, monkeypatch):
    monkeypatch.setenv("TEST_GATEWAY_KEY", "fixture-key")
    monkeypatch.setenv("TEST_MATRIX_TOKEN", "fixture-token")
    monkeypatch.setattr(reload.subprocess, "run", lambda *_args, **_kwargs: None)
    path = tmp_path / "runtime/runtime.yaml"
    path.parent.mkdir()
    record = {
        "apiVersion": "agentteams.io/v1beta1", "kind": "MemberRuntimeConfig",
        "member": {"runtime": "openhuman", "runtimeName": "worker", "matrixUserId": "@worker:test"},
        "storage": {"memberPrefix": "agents/worker"},
        "matrix": {"transport": {"homeserver": "https://matrix.test"}},
        "credentials": {"gatewayKeyEnv": "TEST_GATEWAY_KEY", "matrixTokenEnv": "TEST_MATRIX_TOKEN"},
        "desired": {"model": {"model": "old", "gatewayUrl": "https://gateway.test"},
                    "mcpServers": [{"name": "inline", "url": "https://gateway.test/mcp"},
                                   {"name": "external", "url": "https://other.test/mcp"}],
                    "skills": ["fixture"]},
    }

    def download(prefix, worker, name, target):
        assert (prefix, worker, name) == ("storage/bucket", "worker", "fixture")
        target.mkdir(parents=True)
        (target / "SKILL.md").write_text("Previous valid Skill")

    monkeypatch.setattr(reload, "sync_skill_files", download)
    path.write_text(yaml.safe_dump(record))
    first = reload.project_turn(path, "worker", "storage/bucket")
    assert first["model"] == "old"
    assert first["endpoint"] == "https://gateway.test/v1"
    assert first["servers"][0]["gatewayAuth"] is True
    assert "gatewayAuth" not in first["servers"][1]
    assert "Previous valid Skill" in first["skills"]
    assert not first["pendingSkills"]
    assert "fixture-key" not in str(first)

    def unavailable(*_args):
        raise subprocess.CalledProcessError(1, "mc")

    monkeypatch.setattr(reload, "sync_skill_files", unavailable)
    record["desired"]["model"]["model"] = "new"
    record["desired"]["mcpServers"].pop(0)
    path.write_text(yaml.safe_dump(record))
    updated = reload.project_turn(path, "worker", "storage/bucket")
    assert updated["model"] == "new"
    assert [server["name"] for server in updated["servers"]] == ["external"]
    assert updated["pendingSkills"]
    assert "Previous valid Skill" in updated["skills"]

    record["desired"]["skills"] = []
    path.write_text(yaml.safe_dump(record))
    removed = reload.project_turn(path, "worker", "storage/bucket")
    assert removed["skills"] == ""
    assert not removed["pendingSkills"]
    published = path.with_name("openhuman-turn.json")
    reload.publish(published, removed)
    assert published.stat().st_mode & 0o777 == 0o600


def test_restart_migrates_only_managed_skills_out_of_native_discovery(tmp_path, monkeypatch):
    (tmp_path / "runtime").mkdir()
    remote = []

    def save_manifest(command, **_kwargs):
        remote.append(Path(command[2]).read_bytes())

    monkeypatch.setattr(reload.subprocess, "run", save_manifest)
    for root in ("skills", "workspace/skills"):
        for name in ("allocated", "local"):
            skill = tmp_path / root / name
            skill.mkdir(parents=True)
            (skill / "SKILL.md").write_text(name)

    cache = reload.prepare_skill_cache(tmp_path, {"allocated"}, "storage/bucket/agents/worker")
    assert (cache / "allocated/SKILL.md").read_text() == "allocated"
    assert len(remote) == 1
    for root in ("skills", "workspace/skills"):
        assert not (tmp_path / root / "allocated").exists()
        assert (tmp_path / root / "local/SKILL.md").is_file()
        # Simulate the initial object-storage mirror on a replacement Worker.
        (tmp_path / root / "allocated").mkdir()
    (tmp_path / "runtime/openhuman-managed-skills.json").write_bytes(remote[0])
    reload.prepare_skill_cache(tmp_path, set())
    for root in ("skills", "workspace/skills"):
        assert not (tmp_path / root / "allocated").exists()
        assert (tmp_path / root / "local/SKILL.md").is_file()
