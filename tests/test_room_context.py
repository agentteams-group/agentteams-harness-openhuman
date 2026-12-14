import hashlib
import runpy
from pathlib import Path

request = runpy.run_path(str(Path(__file__).parents[1] / "scripts/room_context.py"))["request"]


def test_native_room_usage_is_read_only(tmp_path, monkeypatch):
    monkeypatch.setenv("AGENTTEAMS_CONTEXT_DIR", str(tmp_path))
    key = tmp_path / hashlib.sha256(b"!matrix:domain").hexdigest()
    key.write_text("[152,200]")
    assert request("!matrix:domain", "get") == dict(status="ready", used_tokens=152, window_tokens=200, read_only=True)
    assert request("!other:domain", "get")["status"] == "unavailable"
    assert request("!matrix:domain", "compact")["status"] == "unsupported"
    assert key.read_text() == "[152,200]"
    key.write_text("[152,0]")
    assert request("!matrix:domain", "get")["status"] == "unavailable"
