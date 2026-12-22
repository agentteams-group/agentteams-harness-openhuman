//! Save the accepted native Matrix input before model execution.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Locate original business inputs when an opaque Task session cannot be reused.
/// Callers must re-read each source from the authenticated shared input ledger.
pub(crate) fn task_business_sources(
    path: &Path,
    authority: &str,
    scope: &serde_json::Value,
    room: &str,
) -> Vec<String> {
    let saved: Option<serde_json::Value> = std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok());
    let Some(saved) = saved else {
        return Vec::new();
    };
    if saved["format_version"] != 1
        || saved["runtime"] != "openhuman"
        || saved["authority"] != authority
        || saved["scope"] != *scope
    {
        return Vec::new();
    }
    let mut sources = Vec::new();
    for frame in saved["history"].as_array().into_iter().flatten() {
        if frame["role"] != "user" {
            continue;
        }
        let Some(content) = frame["content"].as_str() else {
            continue;
        };
        let Ok(source) = serde_json::from_str::<serde_json::Value>(content) else {
            continue;
        };
        if source["room_id"] != room {
            continue;
        }
        if let Some(id) = source["event_id"].as_str().filter(|id| id.starts_with('$')) {
            if !sources.iter().any(|seen| seen == id) {
                sources.push(id.to_owned());
            }
        }
    }
    sources
}

pub(crate) fn checkpoint(
    workspace: &Path,
    room_id: &str,
    event_id: &str,
    session: &str,
    input: &impl Serialize,
    source_event_ids: &[String],
) -> std::io::Result<()> {
    let directory = workspace.join(".agentteams/matrix-sessions");
    std::fs::create_dir_all(&directory)?;
    let key = format!("{:x}", Sha256::digest(format!("{room_id}\0{event_id}")));
    let path = directory.join(format!("{key}.json"));
    let temporary = directory.join(format!("{key}.tmp"));
    let snapshot = serde_json::json!({
        "session": session,
        "input": input,
        "receipts": source_event_ids.iter().map(|id| serde_json::json!({
            "room_id": room_id, "event_id": id,
        })).collect::<Vec<_>>(),
    });
    std::fs::write(&temporary, serde_json::to_vec(&snapshot)?)?;
    std::fs::File::open(&temporary)?.sync_all()?;
    std::fs::rename(temporary, path)?;
    std::fs::File::open(directory)?.sync_all()
}

// A room can have several independent sender histories. Only retain the
// last native request's occupancy, never its contents or a resumable handle.
pub(crate) fn record_context(room: &str, sample: Option<(u64, u64)>) {
    if let Some(dir) = std::env::var_os("AGENTTEAMS_CONTEXT_DIR") {
        let _ = save_sample(Path::new(&dir), room, sample);
    }
}

pub(crate) fn configured_context_window(model: &str, specification: &str) -> Option<u64> {
    let (configured_model, window) = specification.rsplit_once(' ')?;
    if configured_model != model || model.is_empty() {
        return None;
    }
    window.parse::<u64>().ok().filter(|window| *window > 0)
}

#[test]
fn configured_window_applies_only_to_the_exact_model() {
    assert_eq!(
        configured_context_window("custom/model", "custom/model 260000"),
        Some(260000)
    );
    assert_eq!(
        configured_context_window("other/model", "custom/model 260000"),
        None
    );
    assert_eq!(
        configured_context_window("custom/model", "custom/model 0"),
        None
    );
    assert_eq!(configured_context_window("custom/model", ""), None);
}

fn save_sample(dir: &Path, room: &str, sample: Option<(u64, u64)>) -> std::io::Result<()> {
    let key = format!("{:x}", Sha256::digest(room.as_bytes()));
    let path = dir.join(key);
    let Some((used, window)) = sample.filter(|(_, w)| *w > 0) else {
        return std::fs::remove_file(path);
    };
    let temp = path.with_extension(format!("{:?}", std::thread::current().id()));
    std::fs::write(&temp, format!("[{used},{window}]"))?;
    std::fs::rename(temp, path)
}

#[test]
fn usage_keeps_only_latest_sample_and_forgets_unknown_models() {
    let root = std::env::temp_dir().join(format!("context-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    save_sample(&root, "!room", Some((53, 200))).unwrap();
    save_sample(&root, "!room", Some((12, 200))).unwrap();
    let path = root.join(format!("{:x}", Sha256::digest(b"!room")));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "[12,200]");
    save_sample(&root, "!room", None).unwrap();
    assert!(!path.exists());
    std::fs::remove_dir(root).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_task_cache_retains_only_ordered_source_identities() {
        use serde_json::json;
        let root = std::env::temp_dir().join(format!("task-source-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("task.json");
        let scope = json!(["team", "T"]);
        let source = |id: &str, room: &str| {
            json!({"role":"user", "content":
            json!({"room_id":room,"event_id":id,"sender":"@human:test","content":{"body":"Use the browser"}}).to_string()})
        };
        let history = json!([
            {"role":"system","content":"old policy"},
            source("$first", "!task:test"),
            {"role":"tool","content":"old tool result"},
            source("$second", "!task:test"),
            source("$first", "!task:test"),
            source("$elsewhere", "!other:test"),
            {"role":"user","content":"rendered old recovery snapshot"}
        ]);
        let saved = json!({"format_version":1,"runtime":"openhuman","authority":"worker",
            "scope":scope,"checkpoint_digest":"obsolete","expires_at":0,"history":history});
        std::fs::write(&path, saved.to_string()).unwrap();
        assert_eq!(
            task_business_sources(&path, "worker", &scope, "!task:test"),
            vec!["$first", "$second"]
        );
        for (key, value) in [
            ("runtime", json!("hermes")),
            ("authority", json!("other")),
            ("scope", json!(["team", "other-task"])),
            ("format_version", json!(2)),
        ] {
            let mut invalid = saved.clone();
            invalid[key] = value;
            std::fs::write(&path, invalid.to_string()).unwrap();
            assert!(
                task_business_sources(&path, "worker", &scope, "!task:test").is_empty(),
                "{key}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn saves_native_input_and_exact_source_without_waiting_for_a_reply() {
        let root = std::env::temp_dir().join(format!("receipt-test-{}", std::process::id()));
        let input = serde_json::json!({"role": "user", "content": "hello"});
        checkpoint(
            &root,
            "!room:hs",
            "$supplement",
            "native-session",
            &input,
            &["$input".into(), "$supplement".into()],
        )
        .unwrap();
        let path = std::fs::read_dir(root.join(".agentteams/matrix-sessions"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved["input"], input);
        assert_eq!(saved["session"], "native-session");
        assert_eq!(saved["receipts"][0]["event_id"], "$input");
        assert_eq!(saved["receipts"][1]["event_id"], "$supplement");
        std::fs::remove_dir_all(root).unwrap();
    }
}

// Only a controller-created room whose creator and metadata author match
// the current assistant can override ordinary mention gating.
pub(crate) fn topic_owner(events: &[serde_json::Value], own: &str, manager: bool) -> Result<Option<String>, &'static str> {
    let state = |kind: &str| events.iter().find(|e| e["type"] == kind && e["state_key"] == "");
    let Some(meta) = state("room.meta") else { return Ok(None) };
    let content = &meta["content"];
    let owner = match content["roomKind"].as_str() {
        Some("assistant_topic") => {
            if content["assistantId"] != own || content["conversationId"].as_str().unwrap_or_default().is_empty() {
                return Err("invalid assistant topic");
            }
            &content["ownerId"]
        }
        Some("direct_room") if manager && content["managerName"].is_string() => {
            if content["manager"]["userId"] != own { return Err("wrong manager") }
            &content["admin"]["userId"]
        }
        _ => return Ok(None),
    };
    if meta["sender"] != own || !state("m.room.create").is_some_and(|e| e["sender"] == own) {
        return Err("untrusted topic creator");
    }
    let owner = owner.as_str().filter(|id| id.starts_with('@') && *id != own).ok_or("missing topic owner")?;
    Ok(Some(owner.to_owned()))
}

pub(crate) fn topic_file(room: &str, ext: &str) -> Option<std::path::PathBuf> {
    let root = std::env::var_os("AGENTTEAMS_CONTEXT_DIR")?;
    Some(Path::new(&root).join(format!("{:x}.{ext}", Sha256::digest(room))))
}

#[test]
fn topic_requires_creator_and_assistant_identity() {
    use serde_json::json;
    let mut events = vec![
        json!({"type":"m.room.create","state_key":"","sender":"@m:s"}),
        json!({"type":"room.meta","state_key":"","sender":"@m:s","content":{
            "roomKind":"assistant_topic","assistantId":"@m:s","conversationId":"q","ownerId":"@a:s"}})
    ];
    assert_eq!(topic_owner(&events, "@m:s", false), Ok(Some("@a:s".to_owned())));
    assert!(topic_owner(&events, "@other:s", true).is_err());
    events[0]["sender"] = json!("@a:s");
    assert!(topic_owner(&events, "@m:s", true).is_err());
    events.remove(1);
    assert_eq!(topic_owner(&events, "@m:s", true), Ok(None));
}
