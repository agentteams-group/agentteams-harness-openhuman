//! Commit the SDK-decrypted Worker batch and its same-device cursor before dispatch.
use super::*;
use crate::openhuman::channels::task_recovery::{admit_message, gap_incomplete, rpc, wait_ready};
use matrix_sdk::config::SyncToken;
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::sync::SyncResponse;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::time::Duration;
use tokio::sync::Mutex;

pub(super) fn event_key(room: &str, event: &str) -> String {
    format!("{:x}", Sha256::digest(json!([room, event]).to_string()))
}

pub(super) async fn retire_control(key: &str) {
    if let Ok(entry) = rpc(json!({"action":"matrix.message.claim","event_key":key})).await {
        if entry["recovery"] == "resume" {
            let _ =
                rpc(json!({"action":"matrix.message.cancel","identity":entry["identity"]})).await;
        }
    }
}

pub(super) async fn admit(
    client: &MatrixSdkClient,
    tx: &mpsc::Sender<ChannelMessage>,
    key: &str,
    room: &Room,
    sender: &str,
    body: &str,
    direct: bool,
    inputs: Vec<String>,
    source_events: Vec<String>,
) -> Result<(), &'static str> {
    let record = rpc(json!({"action":"matrix.input","event_key":key})).await?;
    if record["input"]["sender"] != sender || record["room_id"] != room.room_id().as_str() {
        return Err("source changed");
    }
    let leader_intake = record["work"]["leader_intake"] == true;
    if !leader_intake && record["promoted_for"].is_null()
        && crate::openhuman::channels::task_recovery::route_task_message(&record).await?
    {
        return Ok(());
    }
    // The shared group transport checks the room and the authorized controllers.
    let result = admit_message(client, &record, key, tx, body, || {
        if leader_intake {
            return;
        }
        let event_id = record["event_id"].as_str().unwrap_or_default();
        crate::openhuman::channels::matrix_direct::register(
            room.clone(), event_id.to_owned(), sender.to_owned(), inputs, source_events,
        );
        if let Some(run) = crate::openhuman::channels::matrix_direct::get(event_id) {
            run.set_transport(tx.clone());
            run.group.enabled.store(!direct, std::sync::atomic::Ordering::Release);
        }
    })
    .await;
    if result.is_err() {
        let _ = rpc(json!({"action":"matrix.message.recovery_failed","event_key":key})).await;
    }
    result
}

fn classify(
    channel: &MatrixChannel,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    room: &OwnedRoomId,
    raw: &Value,
) -> Result<Option<Value>, &'static str> {
    if raw["type"] == "m.room.encrypted" {
        return Err("Matrix event has not been decrypted");
    }
    let control = raw["type"] == "org.agentteams.coordination"
        && raw["content"]["org.agentteams.coordination"].is_object();
    // GroupRun retains group controls through its own Matrix cursor. The SDK
    // timeline may attach different unsigned fields to the same event.
    if raw["type"] != "m.room.message" && !control {
        return Ok(None);
    }
    let event = raw["event_id"].as_str().ok_or("missing Matrix event ID")?;
    let sender = raw["sender"].as_str().ok_or("missing Matrix sender")?;
    let c = &raw["content"];
    let text = matches!(c["msgtype"].as_str(), Some("m.text" | "m.notice"))
        && c["body"]
            .as_str()
            .is_some_and(MatrixChannel::has_non_empty_body);
    let media = matches!(c["msgtype"].as_str(), Some("m.image" | "m.file"))
        && c["url"].as_str().is_some_and(|url| <&matrix_sdk::ruma::MxcUri>::from(url).is_valid())
        && raw["unsigned"]["redacted_because"].is_null();
    let allowed = sender != account.as_str()
        && (text || media)
        && c["org.agentteams.progress_only"] != true
        && MatrixChannel::agentteams_sender_allowed(&channel.allowed_users, sender, room == target);
    let mentioned = c["m.mentions"]["user_ids"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == account.as_str()));
    let approval = !crate::openhuman::approval::hitl::requires_history(c, account.as_str());
    let intent = if allowed && (room == target || mentioned || approval) {
        Some("message")
    } else {
        None
    };
    Ok(Some(
        json!({"event_id":event,"intent":intent,
            "leader_candidate":allowed && room != target && intent.is_none() && raw["unsigned"]["redacted_because"].is_null(),
            "input":{"sender":sender,"type":raw["type"],"origin_server_ts":raw["origin_server_ts"],"content":c}}),
    ))
}

async fn inputs<'a>(
    channel: &MatrixChannel,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    room: &OwnedRoomId,
    raw_events: impl Iterator<Item = &'a str>,
    until: Option<&str>,
) -> Result<Value, &'static str> {
    let mut events = Vec::new();
    let mut owner = None;
    let mut checked = false;
    for raw in raw_events {
        let event: Value = serde_json::from_str(raw).map_err(|_| "invalid native event")?;
        if !checked && room != target && event["type"] == "m.room.message" && event["sender"] != account.as_str() {
            owner = channel.topic_owner(room.as_str(), account.as_str()).await?;
            checked = true;
        }
        let private_target = if let Some(id) = owner.as_ref() {
            if event["sender"] != id.as_str() { continue; }
            room
        } else { target };
        if let Some(item) = classify(channel, private_target, account, room, &event)? {
            events.push(item);
        }
        if until.is_some() && event["event_id"].as_str() == until {
            break;
        }
    }
    if events.is_empty() {
        return Ok(json!([]));
    }
    rpc(json!({"action":"matrix.prepare","room_id":room.as_str(),"account":account.as_str(),"events":events})).await
}

async fn advance_gap(
    channel: &MatrixChannel,
    client: &MatrixSdkClient,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    room: &OwnedRoomId,
    gap_id: &str,
    inbox_commit: &Mutex<()>,
) -> Result<(), &'static str> {
    let snapshot = rpc(json!({"action":"matrix.load"})).await?;
    let gap = &snapshot["state"]["rooms"][room.as_str()]["backfill"][gap_id];
    if gap.is_null() || gap_incomplete(gap) {
        return Ok(());
    }
    let from = gap["from_token"].as_str().ok_or("missing history bound")?;
    let remaining = 50u64.saturating_sub(gap["scanned"].as_u64().unwrap_or_default());
    let expired = gap["deadline"].as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .is_some_and(|value| value.timestamp_millis() <= chrono::Utc::now().timestamp_millis());
    if expired {
        return commit_gap_page(inbox_commit, room, gap_id, from, json!({
            "room_id":room.as_str(),"gap_id":gap_id,"from_token":from,"next_token":"",
            "inputs":[],"scanned":0,"degraded":"timeout"
        })).await;
    }
    if remaining == 0 {
        return Err("exhausted history gap was not marked incomplete");
    }
    let mut options = MessagesOptions::backward();
    options.from = Some(from.to_owned());
    options.filter.not_types.push("com.agentteams.session_receipt".into());
    options.limit = (remaining as u32).into();
    let native = client.get_room(room).filter(|r| r.state() == RoomState::Joined)
        .ok_or("joined room unavailable")?;
    let page = tokio::time::timeout(Duration::from_secs(8), native.messages(options))
        .await
        .map_err(|_| "native Matrix history request timed out")?
        .map_err(|_| "native Matrix history unavailable")?;
    let scanned = page.chunk.len();
    if scanned as u64 > remaining || page.start != from
        || page.end.as_deref().is_some_and(|end| end == from || end == gap_id)
    {
        return Err("invalid history pagination");
    }
    let batch = inputs(
        channel, target, account, room,
        page.chunk.iter().map(|e| e.raw().json().get()),
        gap["until"].as_str(),
    ).await?;
    commit_gap_page(inbox_commit, room, gap_id, from, json!({
        "room_id":room.as_str(),"gap_id":gap_id,"from_token":from,
        "next_token":page.end.unwrap_or_default(),"inputs":batch,"scanned":scanned
    })).await
}

async fn commit_gap_page(
    inbox_commit: &Mutex<()>,
    room: &OwnedRoomId,
    gap_id: &str,
    from: &str,
    page: Value,
) -> Result<(), &'static str> {
    // Fetch and classify history outside the gate. A live sync may have
    // advanced the inbox while the history request was in flight.
    let _commit = inbox_commit.lock().await;
    let snapshot = rpc(json!({"action":"matrix.load"})).await?;
    let gap = &snapshot["state"]["rooms"][room.as_str()]["backfill"][gap_id];
    if gap["from_token"].as_str() != Some(from) || gap_incomplete(gap) {
        return Ok(());
    }
    rpc(json!({"action":"matrix.backfill","snapshot":snapshot,"page":page})).await?;
    Ok(())
}

fn history_blocking(room: &Value, record: &Value) -> bool {
    let checkpoint = &record["execution"]["checkpoint"];
    let operation = &checkpoint["operation"];
    let saved_delivery = record["intent"] == "message"
        && checkpoint["delivery"] == "pending"
        && checkpoint["result"].is_object()
        && !checkpoint["remaining_steps"].as_array().is_some_and(|steps| !steps.is_empty())
        && (operation.is_null() || operation["state"] == "verified");
    !saved_delivery && room["gaps"].as_array().is_some_and(|gaps| {
        gaps.iter().any(|id| id.as_str().is_none_or(|key| !gap_incomplete(&room["backfill"][key])))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_active_gaps_need_a_fresh_snapshot() {
        let room = json!({"gaps":["spent","edge","absent","active","timed"],
            "backfill":{"spent":{"from_token":"a","degraded":"budget"},
                        "edge":{"from_token":"b","boundary":true},
                        "active":{"from_token":"c"},
                        "timed":{"from_token":"d","degraded":"timeout"}}});
        assert_eq!(active_gaps(&room).collect::<Vec<_>>(), vec!["active"]);
    }

    #[tokio::test]
    async fn blocked_dispatch_does_not_backpressure_the_next_inbox_batch() {
        let (wake, notifications) = mpsc::channel(1);
        let started = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let recovered = std::cell::Cell::new(0);
        let recovery = recovery_loop(notifications, || async {
            recovered.set(recovered.get() + 1);
            if recovered.get() == 1 {
                started.notify_one();
                release.notified().await;
            }
            Ok(())
        });

        let sync = async {
            wake.try_send(()).unwrap();
            started.notified().await;
            wake.try_send(()).unwrap();
            assert!(matches!(wake.try_send(()), Err(mpsc::error::TrySendError::Full(()))));
            assert_eq!(recovered.get(), 1);
            release.notify_one();
            drop(wake);
        };
        tokio::time::timeout(Duration::from_secs(1), async { tokio::join!(sync, recovery) })
            .await.unwrap();
        assert_eq!(recovered.get(), 2);
    }

    #[test]
    fn only_active_history_gaps_hold_new_inference_or_blocked_delivery() {
        let gap = |backfill: Value| json!({"gaps":["g"],"backfill":{"g":backfill}});
        let ordinary = json!({"intent":"message"});
        let mut saved = json!({"intent":"message","execution":{"checkpoint":{
            "delivery":"pending","result":{"sha256":"known"}
        }}});
        let active = gap(json!({"from_token":"t"}));
        assert!(history_blocking(&active, &ordinary));
        assert!(!history_blocking(&gap(json!({"from_token":"t","boundary":true})), &ordinary));
        assert!(!history_blocking(&gap(json!({"from_token":"t","degraded":"budget"})), &ordinary));
        assert!(!history_blocking(&gap(json!({})), &ordinary));
        assert!(!history_blocking(&active, &saved));
        saved["execution"]["checkpoint"]["operation"] = json!({"state":"unknown"});
        assert!(history_blocking(&active, &saved));
    }

    #[test]
    fn group_controls_stay_out_of_the_native_sync_batch() {
        let channel = MatrixChannel::new("http://localhost".into(), "test-token".into(),
            "!team:test".into(), vec!["@human:test".into()]);
        let room: OwnedRoomId = "!team:test".try_into().unwrap();
        let account: OwnedUserId = "@worker:test".try_into().unwrap();
        let raw = json!({"type":"com.agentteams.group_control","event_id":"$supplement",
            "sender":"@human:test","content":{"action":"steer"},"unsigned":{"age":5}});
        assert!(classify(&channel, &room, &account, &room, &raw).unwrap().is_none());
    }

    #[test]
    fn media_obeys_sender_and_room_policy() {
        let channel = MatrixChannel::new("http://localhost".into(), "test-token".into(),
            "!dm:test".into(), vec!["@human:test".into()]);
        let room: OwnedRoomId = "!dm:test".try_into().unwrap();
        let group: OwnedRoomId = "!group:test".try_into().unwrap();
        let account: OwnedUserId = "@worker:test".try_into().unwrap();
        for kind in ["m.image", "m.file"] {
            let mut raw = json!({"type":"m.room.message","event_id":"$media","sender":"@human:test",
                "content":{"msgtype":kind,"body":"caption","url":"mxc://test/id"}});
            let intent = |r: &OwnedRoomId, event: &Value| classify(&channel, &room, &account, r, event).unwrap().unwrap()["intent"].clone();
            assert_eq!(intent(&room, &raw), "message");
            assert!(intent(&group, &raw).is_null());
            raw["content"]["url"] = json!("https://example.com/id");
            assert!(intent(&room, &raw).is_null());
            raw["content"]["url"] = json!("mxc://test/id");
            raw["sender"] = json!("@worker:test");
            assert!(intent(&room, &raw).is_null());
        }
    }

    #[tokio::test]
    async fn restart_hydrates_a_quiet_room_at_the_durable_cursor() {
        use matrix_sdk::{authentication::matrix::MatrixSession, SessionMeta, SessionTokens};
        use wiremock::{matchers::{method, path, query_param}, Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.13"]})))
            .mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .and(query_param("since", "committed"))
            .and(query_param("full_state", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "next_batch":"next","rooms":{"join":{"!quiet:test":{
                    "state":{"events":[{"type":"m.room.member","event_id":"$member",
                        "state_key":"@worker:test","sender":"@worker:test","origin_server_ts":1,
                        "content":{"membership":"join"}}]},
                    "timeline":{"events":[]}
                }}}
            })))
            .expect(1).mount(&server).await;
        let client = MatrixSdkClient::builder().homeserver_url(server.uri()).build().await.unwrap();
        client.restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: "@worker:test".try_into().unwrap(),
                device_id: "TEST".into(),
            },
            tokens: SessionTokens {
                access_token: "local-test-only".into(),
                refresh_token: None,
            },
        }).await.unwrap();
        let room: OwnedRoomId = "!quiet:test".try_into().unwrap();
        assert!(client.get_room(&room).is_none());
        let batch = client.sync_once(sync_settings("committed", true)).await.unwrap();
        assert!(batch.rooms.joined[&room].timeline.events.is_empty());
        assert_eq!(client.get_room(&room).unwrap().state(), RoomState::Joined);
    }

    #[tokio::test]
    async fn sdk_replay_with_the_same_token_preserves_the_uncommitted_payload() {
        use matrix_sdk::{authentication::matrix::MatrixSession, SessionMeta, SessionTokens};
        use wiremock::{matchers::{method, path}, Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/versions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.13"]})))
            .mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/_matrix/client/v3/sync"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "next_batch":"next","rooms":{"join":{
                    "!blocked:test":{"timeline":{"events":[{
                        "type":"m.room.encrypted","event_id":"$unresolved","sender":"@human:test",
                        "origin_server_ts":1,"content":{"algorithm":"test"}
                    }]}},
                    "!healthy:test":{"timeline":{"events":[{
                        "type":"m.room.message","event_id":"$fresh","sender":"@human:test",
                        "origin_server_ts":2,"content":{"msgtype":"m.text","body":"fresh"}
                    }]}}
                }}
            })))
            .mount(&server).await;
        let client = MatrixSdkClient::builder().homeserver_url(server.uri()).build().await.unwrap();
        client.restore_session(MatrixSession {
            meta: SessionMeta {
                user_id: "@worker:test".try_into().unwrap(),
                device_id: "TEST".into(),
            },
            tokens: SessionTokens {
                access_token: "local-test-only".into(),
                refresh_token: None,
            },
        }).await.unwrap();

        let settings = || SyncSettings::new().token(SyncToken::Specific("committed".into()));
        let mut retained = None;
        let first = client.sync_once(settings()).await.unwrap();
        assert_eq!(retain_sync(&mut retained, first).rooms.joined.len(), 2);
        let replay = client.sync_once(settings()).await.unwrap();
        assert_eq!(replay.next_batch, "next");
        assert!(replay.rooms.joined.is_empty());
        let response = retain_sync(&mut retained, replay);
        let healthy: OwnedRoomId = "!healthy:test".try_into().unwrap();
        let event = &response.rooms.joined[&healthy].timeline.events[0];
        assert_eq!(event.raw().get_field::<String>("event_id").unwrap().as_deref(), Some("$fresh"));
    }

    #[test]
    fn scoped_native_approval_does_not_need_a_mention_or_complete_history() {
        let channel = MatrixChannel::new("http://localhost".into(), "test-token".into(),
            "!dm:test".into(), vec!["@human:test".into()]);
        let target: OwnedRoomId = "!dm:test".try_into().unwrap();
        let room: OwnedRoomId = "!task:test".try_into().unwrap();
        let account: OwnedUserId = "@worker:test".try_into().unwrap();
        let mut raw = json!({"type":"m.room.message","event_id":"$answer","sender":"@human:test",
            "content":{"msgtype":"m.text","body":"批准本次", "com.agentteams.answer":{
                "kind":"tool_approval","agent_id":"@worker:test","confirmation_id":"req-1",
                "context_id":"ctx-1","answer":"approved"}}});
        assert_eq!(classify(&channel, &target, &account, &room, &raw).unwrap().unwrap()["intent"], "message");
        assert!(!crate::openhuman::approval::hitl::requires_history(&raw["content"], account.as_str()));
        raw["sender"] = json!("@stranger:test");
        assert!(classify(&channel, &target, &account, &room, &raw).unwrap().unwrap()["intent"].is_null());
        raw["sender"] = json!("@human:test");
        raw["content"]["com.agentteams.answer"]["agent_id"] = json!("@other:test");
        assert!(classify(&channel, &target, &account, &room, &raw).unwrap().unwrap()["intent"].is_null());
        assert!(crate::openhuman::approval::hitl::requires_history(&raw["content"], account.as_str()));
    }
}

// Exclude terminal gaps before advance_gap spawns a Python RPC for a fresh snapshot.
fn active_gaps(room: &Value) -> impl Iterator<Item = &str> {
    room["gaps"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .filter(move |id| !gap_incomplete(&room["backfill"][*id]))
}

async fn recover<F, Fut>(
    channel: &MatrixChannel,
    client: &MatrixSdkClient,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    handle: &F,
    inbox_commit: &Mutex<()>,
) -> Result<(), &'static str>
where
    F: Fn(OriginalSyncRoomMessageEvent, Room, Value) -> Fut,
    Fut: Future<Output = ()>,
{
    let snapshot = rpc(json!({"action":"matrix.load"})).await?;
    for (id, room) in snapshot["state"]["rooms"]
        .as_object()
        .ok_or("missing rooms")?
    {
        let room_id: OwnedRoomId = id.as_str().try_into().map_err(|_| "invalid room ID")?;
        for gap in active_gaps(room) {
            if let Err(error) =
                advance_gap(channel, client, target, account, &room_id, gap, inbox_commit).await
            {
                tracing::warn!("Matrix history remains pending in {id}: {error}");
            }
        }
    }
    let snapshot = {
        // Sync publishes prompt-origin evidence before dispatch can see the
        // newly committed input. Release the gate before processing any rows.
        let _commit = inbox_commit.lock().await;
        rpc(json!({"action":"matrix.load"})).await?
    };
    // Each accepted input has its own storage key. Keep RPC response sizes
    // bounded when a Worker has accumulated many events while stopped.
    let mut records = Vec::new();
    let keys = snapshot["state"]["pending"].as_array().ok_or("missing pending inputs")?;
    for chunk in keys.chunks(10) {
        let batch = json!({"state":{"pending":chunk}});
        if let Ok(Value::Array(items)) = rpc(json!({"action":"matrix.pending","snapshot":batch})).await {
            records.extend(items);
            continue;
        }
        // Oversized or unavailable rows must not prevent unrelated inputs from dispatching.
        for key in chunk {
            match rpc(json!({"action":"matrix.input","event_key":key,"dispatch":true})).await {
                Ok(record) => records.push(record),
                Err(error) => tracing::warn!("Retained Matrix input remains pending: {error}"),
            }
        }
    }
    for intent in ["task_notification", "message"] {
        for record in records.iter().filter(|r| r["intent"] == intent) {
            let room = record["room_id"].as_str().ok_or("missing room ID")?;
            if history_blocking(&snapshot["state"]["rooms"][room], record)
                && crate::openhuman::approval::hitl::requires_history(
                    &record["input"]["content"], account.as_str())
            {
                continue;
            }
            let room_id: OwnedRoomId = room.try_into().map_err(|_| "invalid room ID")?;
            let Some(native) = client
                .get_room(&room_id)
                .filter(|r| r.state() == RoomState::Joined)
            else {
                continue;
            };
            let mut raw = record["input"].clone();
            raw["event_id"] = record["event_id"].clone();
            crate::openhuman::channels::prompt_origin::reject_changed_input(
                raw["event_id"].as_str().unwrap_or_default(), room,
                raw["sender"].as_str().unwrap_or_default(),
                raw["content"]["body"].as_str().unwrap_or_default(),
            );
            // The shared inbox verified the original control. Adapt only the SDK view.
            let mut sdk_event = raw.clone();
            if sdk_event["type"] == "org.agentteams.coordination" {
                sdk_event["type"] = json!("m.room.message");
            }
            let Ok(typed) = serde_json::from_value::<OriginalSyncRoomMessageEvent>(sdk_event)
            else {
                continue;
            };
            handle(typed, native, raw).await;
        }
        if intent == "task_notification" {
            crate::openhuman::channels::task_recovery::matrix_inbox_scanned();
        }
    }
    wait_ready().await;
    rpc(json!({"action":"recovery.scanned"})).await?;
    Ok(())
}

fn retain_sync(retained: &mut Option<SyncResponse>, update: SyncResponse) -> &SyncResponse {
    // The SDK returns empty room updates for a token it has already processed.
    // Controller durability, rather than SDK observation, ends the retry.
    if retained.as_ref().is_none_or(|previous| previous.next_batch != update.next_batch) {
        *retained = Some(update);
    }
    retained.as_ref().expect("retained sync response")
}

fn sync_settings(from: &str, restore_room_state: bool) -> SyncSettings {
    let token = if from.is_empty() {
        SyncToken::NoToken
    } else {
        SyncToken::Specific(from.to_owned())
    };
    SyncSettings::new()
        .timeout(Duration::from_secs(3))
        .token(token)
        .full_state(restore_room_state && !from.is_empty())
}

pub(super) async fn listen<F, Fut>(
    channel: &MatrixChannel,
    client: &MatrixSdkClient,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    tx: &mpsc::Sender<ChannelMessage>,
    handle: F,
) -> anyhow::Result<()>
where
    F: Fn(OriginalSyncRoomMessageEvent, Room, Value) -> Fut + Sync,
    Fut: Future<Output = ()> + Send,
{
    let who = client.whoami().await?;
    anyhow::ensure!(&who.user_id == account, "Worker Matrix identity changed");
    let device = who
        .device_id
        .ok_or_else(|| anyhow::anyhow!("Worker Matrix device unavailable"))?;
    let inbox_commit = Mutex::new(());
    let (wake, notifications) = mpsc::channel(1);
    // The queue carries a wake-up only. The Controller inbox remains the
    // source of truth, so one queued wake covers all input received meanwhile.
    tokio::select! {
        result = sync_inbox(channel, client, target, account, &device, &inbox_commit, &wake) => result,
        () = recovery_loop(notifications, || recover(channel, client, target, account, &handle, &inbox_commit)) => Ok(()),
        () = tx.closed() => Ok(()),
    }
}

async fn recovery_loop<F, Fut>(mut notifications: mpsc::Receiver<()>, mut recover: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), &'static str>>,
{
    while notifications.recv().await.is_some() {
        if let Err(error) = recover().await {
            tracing::warn!("Worker Matrix recovery deferred: {error}");
        }
    }
}

async fn sync_inbox(
    channel: &MatrixChannel,
    client: &MatrixSdkClient,
    target: &OwnedRoomId,
    account: &OwnedUserId,
    device: &matrix_sdk::ruma::OwnedDeviceId,
    inbox_commit: &Mutex<()>,
    wake: &mpsc::Sender<()>,
) -> anyhow::Result<()> {
    let mut previous_cursor = None;
    let mut uncommitted = None;
    let mut requested_from = String::new();
    let mut restore_room_state = true;
    'polls: loop {
        let snapshot = match rpc(json!({"action":"matrix.start"})).await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let consumer=rpc(json!({"action":"matrix.consumer","snapshot":snapshot,"account":account.as_str(),"device":device.as_str(),"format":"matrix-rust-sdk-sync-v3"})).await.map_err(anyhow::Error::msg)?;
        let from = consumer["token"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing Matrix cursor"))?;
        let contiguous = !from.is_empty() && previous_cursor.as_deref() == Some(from);
        if requested_from != from {
            uncommitted = None;
            from.clone_into(&mut requested_from);
        }
        // A restarted SDK has no cached room objects. Load room state in the
        // first durable poll while keeping its timeline bounded by the cursor.
        let update = match client.sync_once(sync_settings(from, restore_room_state)).await {
            Ok(v) => v,
            Err(error) => {
                tracing::warn!("Matrix sync deferred: {error}");
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        restore_room_state = false;
        let response = retain_sync(&mut uncommitted, update);
        // After transient failures, poll again from the durable cursor. A
        // duplicate SDK response must still use the original room timelines.
        let mut commit_attempts = 0;
        let (committed, committing) = loop {
            commit_attempts += 1;
            let committing = inbox_commit.lock().await;
            let commit = async {
                let fresh = rpc(json!({"action":"matrix.load"})).await?;
                let mut timelines = Vec::new();
                let mut complete = true;
                for (room,update) in &response.rooms.joined {
                    let timeline = &update.timeline;
                    let batch = inputs(
                        channel, target, account, room,
                        timeline.events.iter().map(|event| event.raw().json().get()), None,
                    ).await;
                    match batch {
                        Ok(batch) => timelines.push(json!({
                            "room_id":room.as_str(),"inputs":batch,
                            "limited":timeline.limited,"prev_batch":timeline.prev_batch,
                        })),
                        Err(error) => {
                            complete = false;
                            tracing::warn!("Matrix timeline remains uncommitted in {room}: {error}");
                        }
                    }
                }
                if complete {
                    rpc(json!({"action":"matrix.sync","snapshot":fresh,"consumer":consumer,
                        "next_batch":response.next_batch,"timelines":timelines})).await?;
                } else if !timelines.is_empty() {
                    rpc(json!({"action":"matrix.sync.partial","snapshot":fresh,
                        "consumer":consumer,"timelines":timelines})).await?;
                }
                Ok::<_, &'static str>(complete)
            }.await;
            match commit {
                Ok(complete) => break (complete, committing),
                Err(error) => {
                    let fresh = rpc(json!({"action":"matrix.load"}))
                        .await
                        .map_err(anyhow::Error::msg)?;
                    let current=rpc(json!({"action":"matrix.consumer","snapshot":fresh,"account":account.as_str(),"device":device.as_str(),"format":"matrix-rust-sdk-sync-v3"})).await.map_err(anyhow::Error::msg)?;
                    if from != response.next_batch && current["token"] == response.next_batch {
                        break (true, committing);
                    }
                    anyhow::ensure!(
                        current["token"] == consumer["token"],
                        "Matrix cursor changed during native commit"
                    );
                    drop(committing);
                    if error == "conflict" && commit_attempts < 3 {
                        // A concurrent execution can retire an input while
                        // sync is saving. Retry with the current ETag first.
                        continue;
                    }
                    tracing::warn!("Matrix batch remains pending: {error}");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if commit_attempts >= 3 {
                        continue 'polls;
                    }
                }
            }
        };
        if committed {
            previous_cursor = Some(response.next_batch.clone());
        }
        if committed && contiguous && crate::openhuman::channels::prompt_origin::enabled() {
            let team_room = std::env::var("AGENTTEAMS_OPENHUMAN_PROMPT_ROOM").unwrap_or_default();
            for (room, update) in &response.rooms.joined {
                if room.as_str() != team_room || update.timeline.limited {
                    continue;
                }
                for event in &update.timeline.events {
                    let Ok(raw) = serde_json::from_str::<Value>(event.raw().json().get()) else {
                        continue;
                    };
                    if raw["type"] == "m.room.message"
                        && raw["content"]["msgtype"] == "m.text"
                        && raw["unsigned"]["redacted_because"].is_null()
                        && raw["content"]["m.relates_to"]["rel_type"] != "m.replace"
                    {
                        if let (Some(id), Some(sender), Some(body)) = (raw["event_id"].as_str(),
                            raw["sender"].as_str(), raw["content"]["body"].as_str()) {
                            crate::openhuman::channels::prompt_origin::offer(id, room.as_str(), sender, body);
                        }
                    }
                }
            }
        }
        drop(committing);
        let _ = wake.try_send(());
        if committed {
            uncommitted = None;
        } else {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
}
