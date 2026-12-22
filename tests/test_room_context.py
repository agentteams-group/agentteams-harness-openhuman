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


def test_busy_and_retry_purge_only_one_assistant_room(tmp_path, monkeypatch):
    import fcntl
    import json
    monkeypatch.setenv("AGENTTEAMS_WORKER_HOME", str(tmp_path))
    monkeypatch.setenv("AGENTTEAMS_CONTEXT_DIR", str(tmp_path))
    def digest(text):
        return hashlib.sha256(text.encode()).hexdigest()

    def seed(room):
        key = digest(room)
        paths = [tmp_path / key, tmp_path / "runtime/openhuman-topic-sessions" / (key + ".json"),
                 tmp_path / ".agentteams/matrix-sessions" / (digest(room + "\0$e") + ".json"),
                 tmp_path / "runtime/openhuman-message-sessions" / (digest(json.dumps([room, "$e"], separators=(",", ":"))) + ".json")]
        for path in paths:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(json.dumps(dict(scope=[room, "$e"], receipts=[dict(room_id=room, event_id="$e")])))
        return paths

    topic = seed("!t:s")
    primary = seed("!m:s")
    with topic[0].with_suffix(".lock").open("a") as busy:
        fcntl.flock(busy, fcntl.LOCK_SH)
        assert request("!t:s", "purge") == {"purged": False}
        assert all(path.exists() for path in topic)
    for _ in range(2):
        assert request("!t:s", "purge") == {"purged": True}
        assert not any(path.exists() for path in topic)
        assert all(path.exists() for path in primary)
