//! Worker Task authority is shared with the other Harnesses; history is native.
use super::traits::ChannelMessage;
use crate::openhuman::inference::provider::ChatMessage;
use matrix_sdk::{config::RequestConfig, room::MessagesOptions, Client, RoomState};
use once_cell::sync::Lazy;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

static RUNS: Lazy<Mutex<HashMap<String, Arc<Run>>>> = Lazy::new(|| Mutex::new(HashMap::new()));
static ADMITTED: Lazy<Mutex<HashSet<String>>> = Lazy::new(|| Mutex::new(HashSet::new()));
static SOURCES: Lazy<Mutex<HashMap<String, Vec<String>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));
static READY: AtomicBool = AtomicBool::new(false);
static MATRIX_INBOX_READY: Notify = Notify::const_new();
static WAKE: Notify = Notify::const_new();

tokio::task_local! { pub(crate) static TASK_RUN: Arc<Run>; }
tokio::task_local! { pub(crate) static CHILD_OPERATION: String; }

fn owns_child_operation(value: &Value, message: bool, id: &str) -> bool {
    let entry = if message { value } else { &value["task"] };
    let execution = &entry["execution"];
    let op = &execution["checkpoint"]["operation"];
    let current = if message { entry["recovery"] == "verify" } else { execution["state"] == "active" };
    current && execution["runtime"] == "openhuman" && op["state"] == "started" && op["id"] == id
}

#[test]
fn child_requests_require_the_same_pending_operation() {
    let mut entry = json!({"recovery":"verify","execution":{"runtime":"openhuman","state":"active",
        "checkpoint":{"operation":{"state":"started","id":"one"}}}});
    assert!(owns_child_operation(&entry, true, "one"));
    assert!(owns_child_operation(&json!({"task":entry}), false, "one"));
    assert!(!owns_child_operation(&entry, true, "two"));
    entry["execution"]["checkpoint"]["operation"]["state"] = json!("verified");
    assert!(!owns_child_operation(&entry, true, "one"));
}

pub(crate) async fn check_child_operation() -> anyhow::Result<()> {
    let run = TASK_RUN.try_with(Arc::clone)?;
    let id = CHILD_OPERATION.try_with(Clone::clone)?;
    let owned = run.call("current", "matrix.message.owned", json!({})).await.map_err(anyhow::Error::msg)?;
    anyhow::ensure!(!run.cancel.is_cancelled() && owns_child_operation(&owned, run.message(), &id),
        "Parent no longer owns this child operation");
    Ok(())
}

pub(crate) async fn check_authority(for_tool: bool) -> anyhow::Result<Value> {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        let current = if run.message() {
            run.current().await
        } else {
            rpc(json!({"action":"admit_tools","identity":run.identity})).await
        }.map_err(anyhow::Error::msg)?;
        if for_tool && current["task"]["execution"]["state"] == "released" {
            anyhow::bail!("Task execution was released; only saved-result delivery is permitted");
        }
        return Ok(current);
    }
    Ok(Value::Null)
}

pub(crate) fn unexecuted_tool_frame(text: &str) -> bool {
    TASK_RUN.try_with(|_| ()).is_ok()
        && ["<tool_call>", "<toolcall>", "<tool-call>"]
            .iter()
            .any(|tag| text.contains(tag))
}

pub(crate) async fn attach_pending(history: &mut Vec<ChatMessage>) -> anyhow::Result<()> {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        run.attach_pending(history)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// Called only after the native tool loop has appended its actual tool results.
pub(crate) async fn checkpoint(history: &[ChatMessage]) -> anyhow::Result<()> {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        run.remember(history).await.map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

pub(crate) async fn commit_steer(event: &str, history: &[ChatMessage], group: bool) -> anyhow::Result<()> {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        let input = history
            .last()
            .ok_or_else(|| anyhow::anyhow!("Missing native steering input"))?;
        super::session_receipts::checkpoint(
            &home(),
            &run.room,
            event,
            &run.session,
            input,
            &[event.to_owned()],
        )?;
        commit_input(&home(), &run.room, event, &run.session)
            .await
            .map_err(anyhow::Error::msg)?;
        if group {
            return Ok(());
        }
        let control = rpc(
            json!({"action":"matrix.message.claim","event_key":digest(&json!([run.room,event]))}),
        )
        .await
        .map_err(anyhow::Error::msg)?;
        if control["recovery"] == "resume" {
            rpc(json!({"action":"matrix.message.cancel","identity":control["identity"]}))
                .await
                .map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

pub(crate) struct Run {
    identity: Value,
    work: Value,
    scope: Value,
    admission: String,
    client: Client,
    room: String,
    session: String,
    restored: Vec<ChatMessage>,
    native_history: Mutex<Vec<ChatMessage>>,
    cache_path: PathBuf,
    pub cancel: CancellationToken,
    pub started: AtomicBool,
    pub finished: AtomicBool,
    pub succeeded: AtomicBool,
    planning_control_consumed: AtomicBool,
    leader_intake: AtomicBool,
}

pub(crate) fn enabled() -> bool {
    std::env::var_os("AGENTTEAMS_CONTROLLER_URL").is_some()
        && std::env::var_os("AGENTTEAMS_PROCESS_ID").is_some()
        && matches!(
            std::env::var("AGENTTEAMS_AGENT_ROLE")
                .as_deref()
                .unwrap_or("worker"),
            "worker" | "standalone" | "leader" | "team_leader" | "remote-member"
        )
}

pub(crate) fn get(id: &str) -> Option<Arc<Run>> {
    RUNS.lock().unwrap().get(id).cloned()
}
pub(crate) fn handoff_target() -> Option<Value> {
    TASK_RUN.try_with(|run| (!run.message()).then(|| json!({"runtime":"openhuman",
        "session":run.session,"scope":digest(&run.scope)}))).ok().flatten()
}

pub(crate) fn mark_planned_control() {
    let _ = TASK_RUN.try_with(|run| run.planning_control_consumed.store(true, Ordering::Release));
}

pub(crate) async fn retire_settled_planning_control() -> anyhow::Result<()> {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        if run.message() {
            rpc(json!({"action":"matrix.message.cancel","identity":run.identity})).await.map_err(anyhow::Error::msg)?;
            run.succeeded.store(true, Ordering::Release);
        }
    }
    Ok(())
}

pub(crate) fn quiet_leader_intake() -> bool {
    TASK_RUN.try_with(|run| run.leader_intake.load(Ordering::Acquire)).unwrap_or_default()
}
pub(crate) fn progress_run_id() -> Option<String> {
    TASK_RUN.try_with(|run| run.progress_run_id()).ok()
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string()))
}
fn authority() -> String {
    digest(&json!([
        std::env::var("AGENTTEAMS_CONTROLLER_URL").ok(),
        std::env::var("AGENTTEAMS_WORKER_NAME").ok()
    ]))
}
fn home() -> PathBuf {
    std::env::var_os("AGENTTEAMS_WORKER_HOME")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .expect("Worker home is required")
}

// Each in-flight call owns its pipe. Never hold the pool lock over I/O or
// reuse a child after cancellation, timeout, EOF or a broken response frame.
static IDLE_MATRIX_RPC: Mutex<Vec<tokio::process::Child>> = Mutex::new(Vec::new());

async fn matrix_rpc(request: &Value) -> Result<Value, &'static str> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let idle = IDLE_MATRIX_RPC.lock().unwrap().pop();
    let mut child = match idle {
        Some(child) => child,
        None => tokio::process::Command::new("python3")
            .args(["/opt/agentteams/scripts/lib/task_recovery_rpc.py", "--matrix-stream"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "unavailable")?,
    };
    let mut line = request.to_string();
    line.push('\n');
    child.stdin.as_mut().ok_or("unavailable")?.write_all(line.as_bytes())
        .await.map_err(|_| "unavailable")?;
    let stdout = child.stdout.as_mut().ok_or("unavailable")?;
    let mut response = Vec::new();
    BufReader::new(stdout).take(2 * 1024 * 1024 + 1).read_until(b'\n', &mut response)
        .await.map_err(|_| "unavailable")?;
    if !response.ends_with(b"\n") || response.len() > 2 * 1024 * 1024 {
        return Err("unavailable");
    }
    let output: Value = serde_json::from_slice(&response).map_err(|_| "unavailable")?;
    let mut idle = IDLE_MATRIX_RPC.lock().unwrap();
    if idle.len() < 4 {
        idle.push(child);
    }
    Ok(output)
}

pub(crate) async fn rpc(mut request: Value) -> Result<Value, &'static str> {
    request["device_delivery"] = json!(true);
    request["runtime"] = json!("openhuman");
    let output = if request["action"].as_str().is_some_and(|name| name.starts_with("matrix.")) {
        tokio::time::timeout(Duration::from_secs(20), matrix_rpc(&request))
            .await.map_err(|_| "unavailable")??
    } else {
        single_rpc(&request).await?
    };
    match output.get("error").and_then(Value::as_str) {
        Some("conflict") => Err("conflict"),
        Some(_) => Err("unavailable"),
        None => output.get("value").cloned().ok_or("unavailable"),
    }
}

async fn single_rpc(request: &Value) -> Result<Value, &'static str> {
    let mut child = tokio::process::Command::new("python3")
        .arg("/opt/agentteams/scripts/lib/task_recovery_rpc.py")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "unavailable")?;
    let mut stdin = child.stdin.take().ok_or("unavailable")?;
    stdin
        .write_all(request.to_string().as_bytes())
        .await
        .map_err(|_| "unavailable")?;
    drop(stdin);
    let result = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .map_err(|_| "unavailable")?
        .map_err(|_| "unavailable")?;
    if result.stdout.len() > 2 * 1024 * 1024 {
        return Err("unavailable");
    }
    let output: Value = serde_json::from_slice(&result.stdout).map_err(|_| "unavailable")?;
    if !result.status.success() && output.get("error").is_none() {
        return Err("unavailable");
    }
    Ok(output)
}

fn task_source_ids(id: &str) -> Vec<String> {
    id.starts_with('$').then(|| id.to_owned()).into_iter().collect()
}

pub(crate) fn source(room: &str, task: &str, event: &str) {
    let mut pending = SOURCES.lock().unwrap();
    let events = pending.entry(digest(&json!([room, task]))).or_default();
    if !events.iter().any(|id| id == event) {
        events.push(event.to_owned());
    }
    WAKE.notify_one();
}

pub(crate) async fn commit_input(
    workspace: &std::path::Path,
    room: &str,
    event: &str,
    session: &str,
) -> Result<(), &'static str> {
    if !enabled() || !event.starts_with('$') {
        return Ok(());
    }
    let key = digest(&json!([room, event]));
    let file = workspace.join(".agentteams/matrix-sessions").join(format!(
        "{:x}.json",
        Sha256::digest(format!("{room}\0{event}"))
    ));
    let data = std::fs::read(file).map_err(|_| "native input missing")?;
    let row: Value = serde_json::from_slice(&data).map_err(|_| "invalid native input")?;
    if row["session"] != session
        || !row["receipts"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|r| r["room_id"] == room && r["event_id"] == event)
        })
    {
        return Err("native source identity changed");
    }
    let view = rpc(json!({"action":"matrix.native.get","event_key":key})).await?;
    rpc(json!({"action":"matrix.native.commit","event_key":key,"snapshot":view,"native_ref":session,"native_digest":format!("{:x}",Sha256::digest(&data))})).await?;
    Ok(())
}

pub(crate) fn matrix_inbox_scanned() {
    MATRIX_INBOX_READY.notify_one();
}

pub(crate) async fn wait_ready() {
    while enabled() && !READY.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn select_session(
    path: &PathBuf,
    checkpoint: Option<&str>,
    scope: &Value,
) -> (String, Vec<ChatMessage>) {
    let Some(checkpoint) = checkpoint else {
        return (String::new(), Vec::new());
    };
    let saved: Option<Value> = std::fs::read(path)
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok());
    if let Some(saved) = saved {
        if saved["format_version"] == 1
            && saved["runtime"] == "openhuman"
            && saved["authority"] == authority()
            && saved["scope"] == *scope
            && saved["checkpoint_digest"] == checkpoint
            && saved["expires_at"].as_u64().unwrap_or(0) > now()
            && saved["native_digest"] == digest(&saved["history"])
        {
            if let (Some(session), Ok(history)) = (
                saved["session_id"].as_str(),
                serde_json::from_value::<Vec<ChatMessage>>(saved["history"].clone()),
            ) {
                if !session.is_empty() && !history.is_empty() {
                    return (session.to_owned(), history);
                }
            }
        }
    }
    (uuid::Uuid::new_v4().to_string(), Vec::new())
}

fn delivered_event(
    event: &Value,
    room: &str,
    sender: &str,
    text: &str,
    txn: &str,
    legacy: bool,
) -> Option<String> {
    let content = &event["content"];
    if event["type"] != "m.room.message"
        || event.get("room_id").is_some_and(|id| id != room)
        || event["sender"] != sender
        || content["msgtype"] != "m.text"
        || content["body"] != text
    {
        return None;
    }
    if content["org.agentteams.reply_txn"] == txn
        || (legacy
            && content.get("org.agentteams.reply_txn").is_none()
            && event["unsigned"]["transaction_id"] == txn)
    {
        return event["event_id"]
            .as_str()
            .filter(|id| id.starts_with('$') && id.len() > 1)
            .map(str::to_owned);
    }
    None
}

fn ordinary_task_input(input: &Value) -> bool {
    let content = &input["input"]["content"];
    input["intent"] == "message"
        && input["work"]["kind"] == "message"
        && ["org.agentteams.coordination", "com.agentteams.control", "com.agentteams.answer"]
            .iter().all(|key| content.get(*key).is_none())
}

/// Retain a room supplement for the owned Task's next native engine boundary.
/// The shared message lease is retired only after actual Task-history persistence.
pub(crate) async fn route_task_message(input: &Value) -> Result<bool, &'static str> {
    if !ordinary_task_input(input) {
        return Ok(false);
    }
    let candidates: Vec<_> = RUNS.lock().unwrap().values()
        .filter(|run| !run.message() && input["room_id"] == run.room
            && !run.finished.load(Ordering::Acquire) && !run.cancel.is_cancelled())
        .cloned().collect();
    let room = input["room_id"].as_str().ok_or("missing supplement room")?;
    let task_id = match candidates.as_slice() {
        [run] => {
            let owned = run.current().await?;
            if owned["task"]["status"] != "in_progress" { return Ok(false); }
            run.work["task_id"].as_str().ok_or("missing Task identity")?.to_owned()
        }
        [] => {
            let snapshot = rpc(json!({"action":"discover"})).await?;
            let Some(task) = supplement_task(&snapshot, room) else { return Ok(false); };
            task.to_owned()
        }
        _ => return Ok(false),
    };
    let event = input["event_id"].as_str().ok_or("missing supplement event")?;
    let claim = rpc(json!({"action":"matrix.message.claim","event_key":digest(&json!([room,event]))})).await?;
    match claim["recovery"].as_str() {
        Some("resume") => {
            source(room, &task_id, event);
            Ok(true)
        }
        Some("verify") => Err("supplement has an unverified ordinary operation"),
        _ => Ok(false),
    }
}

fn supplement_task<'a>(snapshot: &'a Value, room: &str) -> Option<&'a str> {
    let mut tasks = snapshot["tasks"].as_array()?.iter()
        .map(|entry| &entry["task"])
        .filter(|task| task["room_id"] == room && task["task_plan_id"].is_string()
            && matches!(task["status"].as_str(), Some("assigned" | "in_progress")));
    let task = tasks.next()?;
    if tasks.next().is_some() { return None; }
    task["task_id"].as_str()
}

fn business_history_input(input: &Value) -> bool {
    let content = &input["input"]["content"];
    matches!(input["intent"].as_str(), Some("context" | "message"))
        && input.get("retired_content_sha256").is_none()
        && content["org.agentteams.progress_only"] != true
        && ["org.agentteams.coordination", "com.agentteams.control", "com.agentteams.answer"]
            .iter().all(|key| content.get(*key).is_none())
}

fn append_assignment(
    history: &mut Vec<ChatMessage>,
    input: &Value,
    work: &Value,
    room: &str,
    id: &str,
) -> Result<Option<ChatMessage>, &'static str> {
    let supplement = ordinary_task_input(input);
    if (!supplement && (input["work"] != *work || input["intent"] != "task_notification"))
        || input["room_id"] != room
        || input["event_id"] != id
    {
        return Err("assignment scope changed");
    }
    if !supplement && !input["native_commit"].is_null() {
        return Ok(None);
    }
    let msg = ChatMessage::user(json!({"room_id":room,"event_id":id,"sender":input["input"]["sender"],"content":input["input"]["content"]}).to_string());
    if !history
        .iter()
        .any(|row| row.role == msg.role && row.content == msg.content)
    {
        history.push(msg.clone());
    }
    Ok(Some(msg))
}

impl Run {
    pub(crate) fn group_task_identity(&self) -> Option<&Value> {
        (!self.message()).then_some(&self.identity)
    }

    pub(crate) fn progress_run_id(&self) -> String {
        format!("openhuman:{}:{}:{}", self.room, digest(&self.scope), self.identity["generation"])
    }
    async fn new(
        client: &Client,
        room: &str,
        identity: Value,
        work: Value,
        scope: Value,
        checkpoint_digest: &str,
        delivery_only: bool,
    ) -> Result<Arc<Self>, &'static str> {
        let key = digest(&scope);
        let cache_path = home()
            .join(if work["kind"] == "task" {
                "runtime/openhuman-task-sessions"
            } else {
                "runtime/openhuman-message-sessions"
            })
            .join(format!("{key}.json"));
        // Delivery uses only the verified saved bytes, SDK device and durable
        // transaction. A submitted Task no longer admits session-cache reads.
        let (mut session, mut restored) = select_session(
            &cache_path,
            (!delivery_only).then_some(checkpoint_digest),
            &scope,
        );
        if !restored.is_empty() {
            let view = rpc(json!({"action":"session.load","work":work})).await?;
            let native = serde_json::to_value(&restored).map_err(|_| "invalid native history")?;
            if rpc(json!({"action":"session.usable","snapshot":view,"native_ref":session,"native_digest":digest(&native)})).await? != true {
                restored.clear();
                session = uuid::Uuid::new_v4().to_string();
            }
        }
        if !delivery_only && work["kind"] == "task" && restored.is_empty() {
            // An incompatible SDK cache is only a locator for original sources.
            // Re-project accepted business input; never restore its old tools,
            // system policy, rendered snapshots, or execution authority.
            for id in super::session_receipts::task_business_sources(
                &cache_path, &authority(), &scope, room,
            ) {
                let key = digest(&json!([room, id]));
                let accepted = rpc(json!({"action":"matrix.input","event_key":key})).await?;
                if ordinary_task_input(&accepted) && business_history_input(&accepted)
                    && accepted["room_id"] == room && accepted["event_id"] == id
                    && !accepted["native_commit"].is_null() {
                    restored.push(ChatMessage::user(json!({"room_id":room,"event_id":id,
                        "sender":accepted["input"]["sender"],"content":accepted["input"]["content"]}).to_string()));
                }
            }
        }
        Ok(Arc::new(Run {
            work,
            scope,
            admission: identity.to_string(),
            identity,
            client: client.clone(),
            room: room.to_owned(),
            session: session.clone(),
            native_history: Mutex::new(restored.clone()),
            restored,
            cache_path,
            cancel: CancellationToken::new(),
            started: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            succeeded: AtomicBool::new(false),
            planning_control_consumed: AtomicBool::new(false),
            leader_intake: AtomicBool::new(false),
        }))
    }

    async fn attach_pending(&self, history: &mut Vec<ChatMessage>) -> Result<(), &'static str> {
        if self.message() {
            return Ok(());
        }
        let scope = digest(&json!([self.room, self.work["task_id"]]));
        let events = SOURCES
            .lock()
            .unwrap()
            .get(&scope)
            .cloned()
            .unwrap_or_default();
        for id in events {
            let key = digest(&json!([self.room, id]));
            let view = rpc(json!({"action":"matrix.native.get","event_key":key})).await?;
            if let Some(msg) =
                append_assignment(history, &view["input"], &self.work, &self.room, &id)?
            {
                // Publish the actual native transcript before making the Matrix
                // source eligible for a read receipt. Repeated sync is idempotent.
                self.remember(history).await?;
                super::session_receipts::checkpoint(
                    &home(),
                    &self.room,
                    &id,
                    &self.session,
                    &msg,
                    std::slice::from_ref(&id),
                )
                .map_err(|_| "native assignment persistence failed")?;
                commit_input(&home(), &self.room, &id, &self.session).await?;
                if ordinary_task_input(&view["input"]) {
                    let claim = rpc(json!({"action":"matrix.message.claim","event_key":key})).await?;
                    if claim["recovery"] != "resume" {
                        return Err("supplement execution requires verification");
                    }
                    rpc(json!({"action":"matrix.message.cancel","identity":claim["identity"]})).await?;
                }
            }
            if let Some(events) = SOURCES.lock().unwrap().get_mut(&scope) {
                events.retain(|old| old != &id);
            }
        }
        Ok(())
    }

    fn message(&self) -> bool {
        self.work["kind"] == "message"
    }

    async fn call(
        &self,
        task_action: &str,
        message_action: &str,
        mut fields: Value,
    ) -> Result<Value, &'static str> {
        fields["action"] = json!(if self.message() {
            message_action
        } else {
            task_action
        });
        fields["identity"] = self.identity.clone();
        rpc(fields).await
    }
    pub(crate) async fn current(&self) -> Result<Value, &'static str> {
        if self.cancel.is_cancelled() {
            return Err("conflict");
        }
        self.call("current", "matrix.message.current", json!({}))
            .await
    }

    pub(crate) fn restore(&self) -> Vec<ChatMessage> {
        self.restored.clone()
    }

    pub(crate) async fn guard(self: Arc<Self>) {
        while !self.finished.load(Ordering::Acquire) {
            if self
                .call("current", "matrix.message.owned", json!({}))
                .await
                == Err("conflict")
            {
                self.cancel.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    async fn deliver(&self, text: &str, checkpoint: &Value) -> Result<(), &'static str> {
        let room_id = self
            .room
            .parse::<matrix_sdk::ruma::OwnedRoomId>()
            .map_err(|_| "invalid room")?;
        let room = self
            .client
            .get_room(&room_id)
            .filter(|room| room.state() == RoomState::Joined)
            .ok_or("room not joined")?;
        let who = self
            .client
            .whoami()
            .await
            .map_err(|_| "Matrix whoami unavailable")?;
        let device = who.device_id.ok_or("Matrix device unavailable")?;
        if self.client.user_id() != Some(&who.user_id) || self.client.device_id() != Some(&device) {
            return Err("Matrix identity differs from the restored SDK session");
        }
        let plan = self
            .call(
                "plan_reply",
                "matrix.message.plan_reply",
                json!({"text":text,
            "sender":who.user_id.as_str(), "device":device.as_str()}),
            )
            .await?;
        let transaction = plan["reply_txn"]
            .as_str()
            .ok_or("missing durable transaction")?;
        if checkpoint["reply_txn"] != transaction {
            return Err("saved reply changed before native delivery");
        }
        let mut content = super::task_progress::reply_content(
            text,
            transaction,
            &self.progress_run_id(),
            self.scope[1].as_str().filter(|_| self.message()),
        );
        if self.leader_intake.load(Ordering::Acquire) {
            content.as_object_mut().unwrap().remove("org.agentteams.progress_only");
        }
        let event_id = match plan["mode"].as_str() {
            Some("send") => room
                .send_raw("m.room.message", content)
                .with_transaction_id(transaction.into())
                .with_request_config(
                    RequestConfig::default()
                        .disable_retry()
                        .timeout(Duration::from_secs(15)),
                )
                .await
                .map_err(|_| "Matrix delivery failed")?
                .event_id
                .to_string(),
            Some("find") => {
                let mut page = matrix_sdk::room::MessagesOptions::backward();
                let mut seen = HashSet::new();
                loop {
                    let entries = room
                        .messages(page)
                        .await
                        .map_err(|_| "Matrix history unavailable")?;
                    if let Some(id) = entries.chunk.iter().find_map(|entry| {
                        let event: Value = serde_json::from_str(entry.raw().json().get()).ok()?;
                        delivered_event(
                            &event,
                            &self.room,
                            who.user_id.as_str(),
                            text,
                            transaction,
                            plan["legacy"] == true,
                        )
                    }) {
                        break id;
                    }
                    let from = entries.end.ok_or("prior delivery needs verification")?;
                    if !seen.insert(from.clone()) {
                        return Err("Matrix history pagination loop");
                    }
                    page = matrix_sdk::room::MessagesOptions::backward();
                    page.from = Some(from);
                }
            }
            _ => return Err("invalid delivery mode"),
        };
        self.call(
            "delivered",
            "matrix.message.delivered",
            json!({"event_id":event_id}),
        )
        .await?;
        Ok(())
    }

    pub(crate) async fn complete(&self, text: &str) -> Result<(), &'static str> {
        let leader_result;
        let text = if self.leader_intake.load(Ordering::Acquire) {
            leader_result = rpc(json!({"action":"matrix.message.leader_result","identity":self.identity,"text":text})).await?;
            let Some(answer) = leader_result.as_str() else { return Ok(()); };
            answer
        } else {
            text
        };
        // The Controller has already published the plan in this room. Finish
        // its transport trigger once the native tool transcript is checkpointed.
        if self.message() && text.trim().is_empty() && self.planning_control_consumed.load(Ordering::Acquire) {
            rpc(json!({"action":"matrix.message.cancel","identity":self.identity})).await?;
            return Ok(());
        }
        let reply = self
            .call(
                "prepare_reply",
                "matrix.message.save_reply",
                json!({"text":text}),
            )
            .await?;
        let (cp, body) = if self.message() {
            (
                &reply["execution"]["checkpoint"],
                reply["saved_result"].as_str().unwrap_or(text),
            )
        } else {
            (
                &reply["saved"]["execution"]["checkpoint"],
                reply["text"].as_str().ok_or("missing saved reply")?,
            )
        };
        if cp["delivery"] != "delivered" {
            self.deliver(body, cp).await?;
        }
        let history = self.native_history.lock().unwrap().clone();
        if let Err(error) = self.remember(&history).await {
            // The result is already durable/delivered. A cache failure must not
            // regress its authoritative checkpoint to an unknown operation.
            tracing::warn!("Delivered Task native cache was not refreshed: {error}");
        }
        Ok(())
    }

    async fn remember(&self, history: &[ChatMessage]) -> Result<(), &'static str> {
        let work = &self.work;
        let owned = self.current().await?;
        let terminal = !self.message()
            && matches!(owned["task"]["status"].as_str(), Some("submitted" | "completed"));
        // Terminal Tasks close the optional session registry; their actual
        // native tool returns and sent facts must still be persisted locally.
        let current = if terminal { owned } else {
            rpc(json!({"action":"session.load","work":work})).await?
        };
        // Preserve the actual native tool transcript. New startup system policy
        // is projected separately, never restored from an old Harness session.
        let history: Vec<ChatMessage> = history
            .iter()
            .filter(|message| message.role != "system")
            .cloned()
            .collect();
        let serialized =
            serde_json::to_value(&history).map_err(|_| "native history serialization failed")?;
        let cache = json!({"format_version":1, "runtime":"openhuman", "authority":authority(), "scope":self.scope,
            "session_id":self.session, "checkpoint_digest":current["checkpoint_digest"],
            "native_digest":digest(&serialized), "history":serialized, "expires_at":now()+86400});
        write_session(&self.cache_path, &cache)?;
        *self.native_history.lock().unwrap() = history;
        if !terminal {
            rpc(json!({"action":"session.remember","work":work,"snapshot":current,"identity":self.identity,
                "native_ref":self.session,"native_digest":cache["native_digest"],"expires_at":cache["expires_at"]})).await?;
        }
        Ok(())
    }

    pub(crate) async fn cancel_message(&self) {
        if self.message() {
            let _ = rpc(json!({"action":"matrix.message.cancel","identity":self.identity})).await;
        }
    }

    pub(crate) async fn close(&self, id: &str, success: bool) {
        if !success && self.started.load(Ordering::Acquire) && !self.message() {
            let _ = rpc(json!({"action":"interrupted", "identity":self.identity})).await;
        } else if !success {
            ADMITTED.lock().unwrap().remove(&self.admission);
        }
        self.finished.store(true, Ordering::Release);
        RUNS.lock().unwrap().remove(id);
    }
}

fn same_input(event: &Value, record: &Value) -> bool {
    event["event_id"] == record["event_id"]
        && event["sender"] == record["input"]["sender"]
        && event["type"] == record["input"]["type"]
        && event["content"] == record["input"]["content"]
        && event
            .get("room_id")
            .is_none_or(|id| id == &record["room_id"])
}

fn prior_room_message(room: &str, event: &Value, accepted: &Value) -> Result<Option<Value>, &'static str> {
    let projected;
    let record = if let Some(expected) = accepted["retired_content_sha256"].as_str() {
        let mut content = event["content"].clone();
        content.sort_all_objects();
        // The Controller hashes Go's encoding/json output, including HTML escapes.
        let encoded = content.to_string().replace('<', "\\u003c").replace('>', "\\u003e")
            .replace('&', "\\u0026").replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029");
        if format!("{:x}", Sha256::digest(encoded)) != expected {
            return Ok(None);
        }
        projected = {
            let mut record = accepted.clone();
            let Some(fields) = record.as_object_mut() else { return Ok(None) };
            fields.remove("retired_content_sha256");
            record["input"]["content"] = content;
            record
        };
        &projected
    } else {
        accepted
    };
    if !business_history_input(record) {
        return Ok(None);
    }
    if record["room_id"] != room || !same_input(event, record) {
        return Err("Matrix history differs from the shared input");
    }
    Ok(Some(json!({"event_id":event["event_id"],"sender":event["sender"],"body":event["content"]["body"]})))
}

pub(crate) fn gap_incomplete(gap: &Value) -> bool {
    !gap["from_token"].as_str().is_some_and(|token| !token.is_empty())
        || gap["boundary"] == true
        || gap["degraded"].as_str().is_some_and(|value| !value.is_empty())
}

fn history_incomplete(room: &Value) -> bool {
    room["gaps"].as_array().is_some_and(|gaps| {
        gaps.iter().filter_map(Value::as_str).any(|key| gap_incomplete(&room["backfill"][key]))
    })
}

async fn room_context(client: &Client, record: &Value, history: bool) -> Result<Vec<Value>, &'static str> {
    let room_id = record["room_id"]
        .as_str()
        .ok_or("missing source room")?
        .parse::<matrix_sdk::ruma::OwnedRoomId>()
        .map_err(|_| "invalid source room")?;
    let id = record["event_id"]
        .as_str()
        .ok_or("missing source event")?
        .parse::<matrix_sdk::ruma::OwnedEventId>()
        .map_err(|_| "invalid source event")?;
    let room = client.get_room(&room_id).ok_or("missing SDK room")?;
    if !history {
        // When earlier history is incomplete, verify the current source
        // independently; do not request or treat missing context as trusted.
        let event = room.event(&id, None).await.map_err(|_| "Matrix source unavailable")?;
        let original: Value =
            serde_json::from_str(event.raw().json().get()).map_err(|_| "invalid source event")?;
        if !same_input(&original, record) {
            return Err("Matrix source differs from the shared input");
        }
        return Ok(Vec::new());
    }
    let page = room
        .event_with_context(&id, false, 0u32.into(), None)
        .await
        .map_err(|_| "Matrix source context unavailable")?;
    let original: Value = serde_json::from_str(
        page.event
            .as_ref()
            .ok_or("source event unavailable")?
            .raw()
            .json()
            .get(),
    )
    .map_err(|_| "invalid source event")?;
    if !same_input(&original, record) {
        return Err("Matrix source differs from the shared input");
    }
    let mut history = Vec::new();
    // Page backward from the verified input. A raw /context window counts
    // timeline progress and state events against the history limit.
    let previous = if let Some(anchor) = page.prev_batch_token {
        let mut options = MessagesOptions::backward();
        options.from = Some(anchor);
        options.limit = 24u32.into();
        options.filter.types = Some(vec!["m.room.message".into(), "m.room.encrypted".into()]);
        options.filter.not_senders = client.user_id().map(ToOwned::to_owned).into_iter().collect();
        room.messages(options).await.map_err(|_| "Matrix room history unavailable")?.chunk
    } else {
        page.events_before
    };
    let mut candidates = Vec::new();
    for item in previous.iter().rev() {
        let raw: Value =
            serde_json::from_str(item.raw().json().get()).map_err(|_| "invalid history")?;
        let Some(prior) = raw["event_id"].as_str() else { continue };
        if raw["type"] != "m.room.message" || prior == id.as_str()
            || raw["content"]["org.agentteams.progress_only"] == true
        {
            continue;
        }
        candidates.push((digest(&json!([room_id.as_str(), prior])), raw));
    }
    let reply_to = original
        .pointer("/content/m.relates_to/m.in_reply_to/event_id")
        .and_then(Value::as_str);
    let mut keys: Vec<_> = candidates.iter().map(|(key, _)| key.clone()).collect();
    if let Some(parent) = reply_to {
        let key = digest(&json!([room_id.as_str(), parent]));
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    let mut records = HashMap::new();
    for batch in keys.chunks(10) {
        match rpc(json!({"action":"matrix.inputs","keys":batch})).await {
            Ok(rows) => {
                for key in batch {
                    let row = rows.get(key.as_str()).ok_or("incomplete history batch")?;
                    records.insert(key.clone(), row.clone());
                }
            }
            // A large batch can exceed the bridge output limit.
            Err("unavailable") => {
                for key in batch {
                    let row = rpc(json!({"action":"matrix.input","event_key":key})).await?;
                    records.insert(key.clone(), row);
                }
            }
            Err(error) => return Err(error),
        }
    }
    for (key, raw) in candidates {
        if let Some(message) = prior_room_message(room_id.as_str(), &raw, &records[&key])? {
            history.push(message);
        }
    }
    if let Some(parent) = reply_to.filter(|p| !history.iter().any(|e| e["event_id"] == *p)) {
        let accepted = &records[&digest(&json!([room_id.as_str(), parent]))];
        if business_history_input(accepted) {
            history.insert(0,json!({"event_id":parent,"sender":accepted["input"]["sender"],"body":accepted["input"]["content"]["body"]}));
        }
    }
    Ok(history)
}

fn reporting_hint(output: &str) -> String {
    let zone = output.trim().strip_suffix(')').and_then(|line| {
        if line.contains(['\r', '\n']) { return None; }
        line.rsplit_once(" (").map(|(_, zone)| zone)
    });
    match zone.filter(|z| !z.is_empty() && z.len() <= 128 &&
        z.bytes().all(|c| c.is_ascii_alphanumeric() || b"_+./-".contains(&c))) {
        Some(zone) => format!("Current sender's verified reporting timezone for this turn: {zone}. Use this fresh lookup unless explicitly asked for another zone. Include the zone when reporting a time."),
        None => "Sender timezone lookup failed. Label times UTC unless an explicit zone was requested.".into(),
    }
}

// Read preferences for the admitted Matrix sender only. Never use IDs from the body.
async fn reporting_time(room: &str, sender: &str) -> String {
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("/usr/local/bin/agt")
            .args(["time", "--room", room, "--sender", sender])
            .kill_on_drop(true)
            .output(),
    ).await;
    match result {
        Ok(Ok(output)) if output.status.success() =>
            reporting_hint(std::str::from_utf8(&output.stdout).unwrap_or_default()),
        _ => reporting_hint(""),
    }
}

pub(crate) async fn admit_message(
    client: &Client,
    record: &Value,
    key: &str,
    tx: &mpsc::Sender<ChannelMessage>,
    body: &str,
    on_admit: impl FnOnce(),
) -> Result<(), &'static str> {
    let id = record["event_id"].as_str().ok_or("missing source event")?;
    if get(id).is_some() {
        return Ok(());
    }
    let claim = rpc(json!({"action":"matrix.message.claim","event_key":key})).await?;
    if !matches!(claim["recovery"].as_str(), Some("resume" | "deliver")) {
        return Ok(());
    }
    let room = record["room_id"].as_str().ok_or("missing source room")?;
    let run = Run::new(
        client,
        room,
        claim["identity"].clone(),
        json!({"kind":"message","event_key":key}),
        json!([room, id]),
        claim["checkpoint_digest"]
            .as_str()
            .ok_or("missing checkpoint digest")?,
        claim["recovery"] == "deliver",
    )
    .await?;
    let leader_intake = record["work"]["leader_intake"] == true;
    run.leader_intake.store(leader_intake, Ordering::Release);
    if claim["recovery"] == "deliver" {
        if leader_intake && rpc(json!({"action":"matrix.message.leader_result","identity":run.identity,
                "text":claim["saved_result"],"saved":true})).await?.is_null() {
            return Ok(());
        }
        return run
            .deliver(
                claim["saved_result"]
                    .as_str()
                    .ok_or("missing saved reply")?,
                &claim["execution"]["checkpoint"],
            )
            .await;
    }
    let mut prompt = claim["resume_text"]
        .as_str()
        .ok_or("missing recovery context")?
        .to_owned();
    if run.restored.is_empty() {
        let snapshot = rpc(json!({"action":"matrix.load"})).await?;
        let previous = room_context(client, record,
            !history_incomplete(&snapshot["state"]["rooms"][room])).await?;
        if !previous.is_empty() {
            prompt.push_str("\nEarlier accepted room messages for context:\n");
            prompt.push_str(&json!(previous).to_string());
        }
    }
    let sender = record["input"]["sender"].as_str().ok_or("missing sender")?;
    if room.starts_with('!') && sender.starts_with('@') && id.starts_with('$')
        && record["input"]["content"]["org.agentteams.coordination"].is_null() {
        prompt.push('\n');
        prompt.push_str(&reporting_time(room, sender).await);
    }
    prompt.push_str("\nNative Matrix input:\n");
    prompt.push_str(body);
    if leader_intake {
        prompt = rpc(json!({"action":"matrix.leader_prompt","room_id":room,"event_id":id,"text":prompt})).await?
            .as_str().ok_or("Leader prompt unavailable")?.to_owned();
    }
    let input = ChannelMessage {
        id: id.to_owned(),
        sender: sender.to_owned(),
        reply_target: room.to_owned(),
        content: prompt,
        channel: "matrix".into(),
        timestamp: now(),
        thread_ts: Some(run.session.clone()),
    };
    if !ADMITTED.lock().unwrap().insert(run.admission.clone()) {
        return Ok(());
    }
    on_admit();
    RUNS.lock().unwrap().insert(id.to_owned(), run.clone());
    if tx.send(input).await.is_err() {
        run.close(id, false).await;
        return Err("native dispatcher stopped");
    }
    Ok(())
}

pub(crate) async fn begin_message_tools(calls: Value, registration: Option<Value>) -> anyhow::Result<Option<String>> {
    if let Some(registration) = registration {
        let policy = rpc(json!({"action":"tool_policy","registration":registration})).await.map_err(anyhow::Error::msg)?;
        if policy["mode"] == "delegate" {
            check_authority(true).await?;
            return Ok(None);
        }
    }
    let Ok(run) = TASK_RUN.try_with(Arc::clone) else {
        return Ok(None);
    };
    let action = if run.message() { "matrix.message.begin_tools" } else { "begin_tools" };
    let op =
        rpc(json!({"action":action,"identity":run.identity,"calls":calls}))
            .await
            .map_err(anyhow::Error::msg)?;
    Ok(Some(
        op.as_str()
            .ok_or_else(|| anyhow::anyhow!("missing tool operation identity"))?
            .to_owned(),
    ))
}

pub(crate) fn abort_unconfirmed() {
    if let Ok(run) = TASK_RUN.try_with(Arc::clone) {
        run.cancel.cancel();
    }
}

pub(crate) async fn finish_message_tools(op: Option<String>, results: Value) -> anyhow::Result<()> {
    if let Some(op) = op {
        let run = TASK_RUN.try_with(Arc::clone)?;
        rpc(json!({"action":if run.message() {"matrix.message.finish_tools"} else {"finish_tools"},"identity":run.identity,"operation_id":op,"results":results})).await.map_err(anyhow::Error::msg)?;
    }
    Ok(())
}

/// The same binding used by scan and the actual native ingress regression.
pub(crate) fn bind_protocol_source(id: &str, task: &Value, own: &str) {
    if task.get("task_plan_id").and_then(Value::as_str).is_some() {
        super::task_protocol::register_recovered(id, json!({"agent_matrix_user_id":own,"teamharness_coordination": {
            "kind":"task_assigned", "task_id":task["task_id"], "main_task_id":task["main_task_id"],
            "project_id":task.get("project_id").cloned().unwrap_or(json!("")), "delivery_id":task["notifyTxn"]
        }}));
    }
}

fn write_session(path: &std::path::Path, cache: &Value) -> Result<(), &'static str> {
    let directory = path.parent().ok_or("missing cache directory")?;
    std::fs::create_dir_all(directory).map_err(|_| "native cache persistence failed")?;
    let temporary = directory.join(uuid::Uuid::new_v4().to_string());
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(cache.to_string().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
        return Err("native cache persistence failed");
    }
    Ok(())
}

fn cached_submission(history: &[Value], task: &str, submission: &str) -> bool {
    history.iter().filter(|row| row["role"] == "tool").any(|row| {
        let result = row["content"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok());
        let receipt = result.as_ref().and_then(|r| r["content"].as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        receipt.is_some_and(|r| r["phaseComplete"] == true && r["task"]["id"] == task
            && r["task"]["submissionId"] == submission)
    })
}

async fn retain_handoffs() -> Result<(), &'static str> {
    let folder = home().join(".agentteams/native-handoffs");
    if !folder.is_dir() || std::fs::read_dir(&folder).map_err(|_| "handoff directory unavailable")?.next().is_none() {
        return Ok(());
    }
    let pending = super::task_protocol::bridge(json!({"operation":"confirmed_handoffs","runtime":"openhuman"}))
        .await.map_err(|_| "handoff lookup unavailable")?;
    for item in pending["items"].as_array().ok_or("invalid handoff response")? {
        let target = &item["target"];
        let scope = target["scope"].as_str().ok_or("missing session scope")?;
        let key = item["key"].as_str().ok_or("missing handoff key")?;
        if [scope, key].iter().any(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err("invalid native handoff reference");
        }
        if RUNS.lock().unwrap().values().any(|run| digest(&run.scope) == scope) {
            continue;
        }
        let path = home().join("runtime/openhuman-task-sessions").join(format!("{scope}.json"));
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let mut saved: Value = serde_json::from_slice(&bytes).map_err(|_| "invalid saved native transcript")?;
        if saved["session_id"] != target["session"] || saved["authority"] != authority()
            || digest(&saved["scope"]) != scope || saved["native_digest"] != digest(&saved["history"]) {
            continue;
        }
        let history = saved["history"].as_array_mut().ok_or("invalid native history")?;
        // Submission can release the Task before a post-delivery cache refresh.
        // Match the native tool result to the very submission the outbox confirmed.
        let task = item["taskId"].as_str().ok_or("missing submitted task")?;
        let submission = item["submissionId"].as_str().ok_or("missing submission")?;
        if !cached_submission(history, task, submission) {
            continue;
        }
        for fact in item["facts"].as_array().ok_or("missing confirmed facts")? {
            let row = serde_json::to_value(ChatMessage::system(fact.as_str().ok_or("invalid confirmed fact")?))
                .map_err(|_| "invalid native system message")?;
            if !history.contains(&row) {
                history.push(row);
            }
        }
        saved["native_digest"] = json!(digest(&saved["history"]));
        write_session(&path, &saved)?;
        std::fs::remove_file(folder.join(format!("{key}.json"))).map_err(|_| "handoff acknowledgement failed")?;
    }
    Ok(())
}

async fn scan(
    client: &Client,
    own: &str,
    tx: &mpsc::Sender<ChannelMessage>,
) -> Result<(), &'static str> {
    if let Err(error) = retain_handoffs().await {
        tracing::warn!("Confirmed Task handoffs remain pending: {error}");
    }
    let snapshot = rpc(json!({"action":"discover"})).await?;
    let mut entries = snapshot["tasks"]
        .as_array()
        .cloned()
        .ok_or("invalid discovery")?;
    entries.sort_by_key(|entry| entry["task"]["status"] == "assigned");
    for entry in entries {
        let task = &entry["task"];
        let key = digest(&json!([entry["team_id"], task["task_id"]]));
        if RUNS
            .lock()
            .unwrap()
            .values()
            .any(|run| digest(&json!([run.identity["team_id"], run.identity["task_id"]])) == key)
        {
            continue;
        }
        let claimed = match rpc(json!({"action":"claim", "snapshot":snapshot, "entry":entry})).await
        {
            Ok(v) => v,
            Err("conflict") => continue,
            Err(e) => return Err(e),
        };
        let task = &claimed["task"];
        let execution = &task["execution"];
        let identity = json!({"task_id":task["task_id"], "team_id":entry["team_id"], "generation":execution["generation"], "instance_id":execution["instance_id"],"process_id":execution["process_id"]});
        let admission = identity.to_string();
        let delivery_only = execution["checkpoint"]["delivery"] == "pending";
        let admitted = ADMITTED.lock().unwrap().contains(&admission);
        let source_key = digest(&json!([task["room_id"], task["task_id"]]));
        let waiting_source = SOURCES
            .lock()
            .unwrap()
            .get(&source_key)
            .is_some_and(|ids| !ids.is_empty());
        if !delivery_only && ((task["status"] == "submitted" || task["status"] == "completed") || (admitted && !waiting_source)) {
            continue;
        }
        if execution["state"] == "needs_verification" {
            tracing::warn!("Owned Task is waiting for side-effect verification");
            continue;
        }
        let room = task["room_id"]
            .as_str()
            .ok_or("missing Task room")?
            .to_owned();
        let room_id = room
            .parse::<matrix_sdk::ruma::OwnedRoomId>()
            .map_err(|_| "invalid Task room")?;
        if client
            .get_room(&room_id)
            .filter(|room| room.state() == RoomState::Joined)
            .is_none()
        {
            // Discovery and claim already verified that this Task belongs to us.
            if client.join_room_by_id(&room_id).await.is_err() {
                continue;
            }
        }
        let run = Run::new(
            client,
            &room,
            identity.clone(),
            json!({"kind":"task","task_id":task["task_id"],"team_id":entry["team_id"]}),
            json!([entry["team_id"], task["task_id"]]),
            claimed["checkpoint_digest"]
                .as_str()
                .ok_or("missing checkpoint digest")?,
            delivery_only,
        )
        .await?;
        if delivery_only {
            run.deliver(
                claimed["saved_result"]
                    .as_str()
                    .ok_or("missing saved result")?,
                &execution["checkpoint"],
            )
            .await?;
            continue;
        }
        if admitted {
            if !run.restored.is_empty() {
                run.attach_pending(&mut run.restore()).await?;
            }
            continue;
        }
        ADMITTED.lock().unwrap().insert(admission);
        let id = SOURCES
            .lock()
            .unwrap()
            .get(&source_key)
            .and_then(|ids| ids.first())
            .cloned()
            .unwrap_or_else(|| format!("recovery:{}", uuid::Uuid::new_v4()));
        bind_protocol_source(&id, &task, own);
        super::task_protocol::register_recovered(&id, json!({"agent_matrix_user_id":own}));
        RUNS.lock().unwrap().insert(id.clone(), run.clone());
        if let Some(matrix_room) = client.get_room(&room_id) {
            super::matrix_direct::register(matrix_room, id.clone(), own.to_owned(), Vec::new(), task_source_ids(&id));
            if let Some(control) = super::matrix_direct::get(&id) {
                control.group.enabled.store(true, Ordering::Release);
            }
        }
        let input = ChannelMessage {
            id: id.clone(),
            sender: own.to_owned(),
            reply_target: room,
            content: claimed["resume_text"]
                .as_str()
                .ok_or("missing recovery context")?
                .to_owned(),
            channel: "matrix".into(),
            timestamp: now(),
            thread_ts: Some(run.session.clone()),
        };
        if tx.send(input).await.is_err() {
            run.close(&id, false).await;
            return Err("native dispatcher stopped");
        }
    }
    READY.store(true, Ordering::Release);
    Ok(())
}

pub(crate) struct Monitor(tokio::task::JoinHandle<()>);
impl Drop for Monitor {
    fn drop(&mut self) {
        self.0.abort();
        for run in RUNS.lock().unwrap().values() {
            run.cancel.cancel();
        }
    }
}

pub(crate) fn start(
    client: Client,
    own: String,
    tx: mpsc::Sender<ChannelMessage>,
) -> Option<Monitor> {
    if !enabled() {
        return None;
    }
    READY.store(false, Ordering::Release);
    Some(Monitor(tokio::spawn(async move {
        while !tx.is_closed() {
            if rpc(json!({"action":"matrix.start"})).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        // Prefer original assignment events already staged by the first SDK
        // scan. Slow Matrix startup must not indefinitely block assigned Tasks.
        let _ = tokio::time::timeout(Duration::from_secs(5), MATRIX_INBOX_READY.notified()).await;
        while !tx.is_closed() {
            if let Err(error) = scan(&client, &own, &tx).await {
                tracing::warn!("Owned Task recovery deferred: {error}");
            }
            tokio::select! { _ = tokio::time::sleep(Duration::from_secs(10)) => {}, _ = WAKE.notified() => {} }
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reporting_time_uses_only_a_single_current_cli_zone() {
        assert!(reporting_hint("2026-12-28T02:00:00+09:00 (Asia/Tokyo)\n").contains("Asia/Tokyo"));
        let next = reporting_hint("2026-12-27T12:00:00-05:00 (America/New_York)");
        assert!(next.contains("America/New_York") && !next.contains("Asia/Tokyo"));
        for invalid in ["", "time (bad zone)", "time (Asia/Tokyo)\nother (UTC)", "time ()"] {
            assert_eq!(reporting_hint(invalid), reporting_hint(""));
            assert!(reporting_hint(invalid).contains("UTC"));
        }
    }

    #[test]
    fn recovered_task_carries_only_a_real_matrix_source() {
        assert_eq!(task_source_ids("$assignment"), ["$assignment"]);
        assert!(task_source_ids("recovery:local").is_empty());
    }

    #[test]
    fn blocked_owned_task_keeps_supplements_and_control_history_out_of_inference() {
        let task = json!({"task_id":"T","room_id":"!task:test","task_plan_id":"plan",
            "status":"in_progress","execution":{"state":"needs_verification"}});
        let snapshot = json!({"tasks":[{"task":task}]});
        assert_eq!(supplement_task(&snapshot, "!task:test"), Some("T"));
        assert!(supplement_task(&snapshot, "!elsewhere:test").is_none());
        let mut ambiguous = snapshot.clone();
        ambiguous["tasks"].as_array_mut().unwrap().push(json!({"task":task}));
        assert!(supplement_task(&ambiguous, "!task:test").is_none());
        for state in ["submitted", "completed", "cancelled"] {
            let mut ended = snapshot.clone(); ended["tasks"][0]["task"]["status"] = json!(state);
            assert!(supplement_task(&ended, "!task:test").is_none());
        }
        let mut input = json!({"intent":"message","input":{"content":{"body":"business clarification"}}});
        assert!(business_history_input(&input));
        for key in ["com.agentteams.answer", "com.agentteams.control", "org.agentteams.coordination", "org.agentteams.progress_only"] {
            input["input"]["content"][key] = json!(true);
            assert!(!business_history_input(&input), "{key}");
            input["input"]["content"].as_object_mut().unwrap().remove(key);
        }
    }

    #[test]
    fn compacted_inputs_are_not_used_as_optional_history() {
        let mut input = json!({"intent":"message","input":{"content":{"body":"previous reply"}}});
        assert!(business_history_input(&input));
        input["retired_content_sha256"] = json!("a".repeat(64));
        input["input"]["content"] = Value::Null;
        assert!(!business_history_input(&input));
    }

    #[test]
    fn previously_accepted_matrix_text_can_restore_context_after_compaction() {
        let mut event = json!({"event_id":"$prior","sender":"@human:test","type":"m.room.message",
            "room_id":"!dm:test","content":{"msgtype":"m.text","body":"旧代号 <A>&B"}});
        let mut input = json!({"event_id":"$prior","intent":"message","room_id":"!dm:test",
            "input":{"sender":"@human:test","type":"m.room.message","content":null},
            "retired_content_sha256":format!("{:x}", Sha256::digest(
                r#"{"body":"旧代号 \u003cA\u003e\u0026B","msgtype":"m.text"}"#))});
        assert_eq!(prior_room_message("!dm:test", &event, &input).unwrap().unwrap()["body"], "旧代号 <A>&B");
        assert!(prior_room_message("!another:test", &event, &input).is_err());
        input["intent"] = json!("control");
        assert!(prior_room_message("!dm:test", &event, &input).unwrap().is_none());
        input["intent"] = json!("message");
        event["content"]["body"] = json!("different bytes");
        assert!(prior_room_message("!dm:test", &event, &input).unwrap().is_none());
    }

    #[test]
    fn confirmed_handoff_matches_the_native_terminal_tool_result() {
        let result = json!({"phaseComplete":true,"task":{"id":"task","submissionId":"sub"}});
        let tool = json!({"role":"tool","content":json!({"content":result.to_string()}).to_string()});
        assert!(cached_submission(std::slice::from_ref(&tool), "task", "sub"));
        assert!(!cached_submission(std::slice::from_ref(&tool), "task", "other"));
        assert!(!cached_submission(&[json!({"role":"assistant","content":tool["content"]})], "task", "sub"));
    }

    #[tokio::test]
    async fn terminal_native_history_is_persisted_after_session_registry_closes() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::{method, path}};
        let directory = tempfile::tempdir().unwrap();
        let token = directory.path().join("token");
        std::fs::write(&token, "fixture-worker-token").unwrap();
        let names = ["AGENTTEAMS_CONTROLLER_URL", "AGENTTEAMS_PROCESS_ID", "AGENTTEAMS_AUTH_TOKEN_FILE", "AGENTTEAMS_WORKER_HOME"];
        let previous: Vec<_> = names.iter().map(std::env::var_os).collect();
        for status in ["submitted", "completed"] {
            let server = MockServer::start().await;
            let identity = json!({"task_id":"T","team_id":"team","process_id":"own-process","instance_id":"container/start","generation":1});
            let task = json!({"task_id":"T","status":status,"execution":{
                "process_id":"own-process","instance_id":"container/start","generation":1,
                "state":"released","checkpoint":{"version":2}}});
            Mock::given(method("GET")).and(path("/api/v1/tasks/recoverable"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"instance_id":"container/start",
                    "tasks":[{"team_id":"team","task":task}]}))).expect(1).mount(&server).await;
            Mock::given(path("/api/v1/runtime/sessions"))
                .respond_with(ResponseTemplate::new(409)).expect(0).mount(&server).await;
            // This test runs in the native-recovery test invocation; other
            // recovery unit tests do not modify process configuration.
            for (name, value) in names.iter().zip([
                server.uri(), "own-process".to_owned(), token.to_string_lossy().into_owned(),
                directory.path().to_string_lossy().into_owned(),
            ]) { unsafe { std::env::set_var(name, value); } }
            let client = Client::builder().homeserver_url(server.uri()).build().await.unwrap();
            let run = Run::new(&client, "!task:test", identity,
                json!({"kind":"task","team_id":"team","task_id":"T"}),
                json!(["team", "T"]), "checkpoint-before-submit", false).await.unwrap();
            let delivery = Run::new(&client, "!task:test", run.identity.clone(),
                run.work.clone(), run.scope.clone(), "checkpoint-after-submit", true).await.unwrap();
            assert_eq!(run.progress_run_id(), delivery.progress_run_id());
            TASK_RUN.scope(run.clone(), async {
                assert_eq!(progress_run_id().as_deref(), Some(run.progress_run_id().as_str()));
                for frame in ["<tool_call>", "<toolcall>", "<tool-call>"] {
                    assert!(unexecuted_tool_frame(&format!("我开始检查。\n{frame}invalid")));
                    assert!(unexecuted_tool_frame(&format!("{frame}invalid")));
                }
                assert!(!unexecuted_tool_frame("验证完成，报告已提交。"));
            }).await;
            let history: Vec<ChatMessage> = serde_json::from_value(json!([
                {"role":"user","content":"Own requirement"},
                {"role":"tool","content":"Actual tool return; downstream sent as matrix:$confirmed"}
            ])).unwrap();
            run.remember(&history).await.unwrap();
            let persisted: Value = serde_json::from_slice(&std::fs::read(&run.cache_path).unwrap()).unwrap();
            assert_eq!(persisted["history"], serde_json::to_value(&history).unwrap());
            assert!(run.native_history.lock().unwrap()[1].content.contains("$confirmed"));
            server.verify().await;
            std::fs::remove_file(&run.cache_path).unwrap();
        }
        // A plain accepted room supplement joins the existing owned Task.
        // It must not be dispatched as a second ordinary message execution.
        let server = MockServer::start().await;
        unsafe { std::env::set_var("AGENTTEAMS_CONTROLLER_URL", server.uri()); }
        let identity = json!({"task_id":"T","team_id":"team","process_id":"own-process","instance_id":"container/start","generation":1});
        let task = json!({"task_id":"T","room_id":"!task:test","task_plan_id":"plan","status":"in_progress","execution":{
            "process_id":"own-process","instance_id":"container/start","generation":1,"state":"needs_verification"}});
        Mock::given(method("GET")).and(path("/api/v1/tasks/recoverable"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"instance_id":"container/start",
                "tasks":[{"team_id":"team","task":task}]}))).expect(4).mount(&server).await;
        let event_key = digest(&json!(["!task:test", "$supplement"]));
        let route = format!("/api/v1/runtime/matrix/events/{event_key}/execution");
        for verb in ["GET", "POST"] {
            Mock::given(method(verb)).and(path(route.clone()))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"etag":"fixture-etag","instance_id":"container/start","runtime":"openhuman",
                    "input":{"room_id":"!task:test","event_id":"$supplement"},
                    "execution":{"generation":1,"instance_id":"container/start","process_id":"own-process"},
                    "recovery":"resume"}))).expect(3).mount(&server).await;
        }
        let client = Client::builder().homeserver_url(server.uri()).build().await.unwrap();
        let run = Run::new(&client, "!task:test", identity,
            json!({"kind":"task","team_id":"team","task_id":"T"}), json!(["team","T"]), "new-task", false).await.unwrap();
        RUNS.lock().unwrap().insert("$owned-task".into(), run.clone());
        let input = json!({"intent":"message","work":{"kind":"message"},"room_id":"!task:test",
            "event_id":"$supplement","input":{"sender":"@human:test","content":{"body":"Use the browser"}}});
        for _ in 0..2 { assert!(route_task_message(&input).await.unwrap()); }
        let pending_key = digest(&json!(["!task:test","T"]));
        assert_eq!(SOURCES.lock().unwrap().get(&pending_key).unwrap(), &["$supplement"]);
        assert_eq!(RUNS.lock().unwrap().len(), 1, "a supplement must not create a message Run");
        let mut elsewhere = input.clone();
        elsewhere["room_id"] = json!("!other:test");
        assert!(!route_task_message(&elsewhere).await.unwrap());
        let mut approval = input.clone();
        approval["input"]["content"]["com.agentteams.answer"] = json!({});
        assert!(!route_task_message(&approval).await.unwrap());
        run.finished.store(true, Ordering::Release);
        assert!(route_task_message(&input).await.unwrap(), "an interrupted owned Task still owns its room supplement");
        RUNS.lock().unwrap().remove("$owned-task");
        SOURCES.lock().unwrap().remove(&pending_key);
        server.verify().await;

        // A checkpoint/config change invalidates opaque history, not accepted
        // business requirements. Old control/tool frames must stay discarded.
        // A reused Matrix helper inherits the controller URL at process start.
        // Change the verified mock routes without changing its endpoint.
        server.reset().await;
        let scope = json!(["team","T"]);
        let cache_path = directory.path().join("runtime/openhuman-task-sessions")
            .join(format!("{}.json",digest(&scope)));
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        let source = |id: &str| json!({"role":"user","content":json!({
            "room_id":"!task:test","event_id":id,"sender":"@human:test",
            "content":{"body":"old cached bytes must not be authoritative"}}).to_string()});
        std::fs::write(&cache_path,json!({"format_version":1,"runtime":"openhuman",
            "authority":authority(),"scope":scope,"session_id":"old-session",
            "checkpoint_digest":"old-checkpoint","history":[source("$requirement"),
                {"role":"system","content":"old policy"},
                {"role":"tool","content":"old result"},source("$approval"),source("$requirement")]
        }).to_string()).unwrap();
        for (id,control) in [("$requirement",false),("$approval",true)] {
            let mut accepted=json!({"intent":"message","work":{"kind":"message"},
                "room_id":"!task:test","event_id":id,"native_commit":{"native_ref":"old-session"},
                "input":{"sender":"@human:test","content":{"body":"Keep independent browser testing mandatory"}}});
            if control { accepted["input"]["content"]["com.agentteams.answer"]=json!({"answer":"approved"}); }
            let route=format!("/api/v1/runtime/matrix/events/{}",digest(&json!(["!task:test",id])));
            Mock::given(method("GET")).and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(accepted))
                .expect(1).mount(&server).await;
        }
        let client=Client::builder().homeserver_url(server.uri()).build().await.unwrap();
        let recovered=Run::new(&client,"!task:test",run.identity.clone(),run.work.clone(),
            scope,"current-checkpoint",false).await.unwrap();
        assert_ne!(recovered.session,"old-session");
        assert_eq!(recovered.restored.len(),1);
        let actual:Value=serde_json::from_str(&recovered.restored[0].content).unwrap();
        assert_eq!(actual["event_id"],"$requirement");
        assert_eq!(actual["content"]["body"],"Keep independent browser testing mandatory");
        let delivered=Run::new(&client,"!task:test",run.identity.clone(),run.work.clone(),
            recovered.scope.clone(),"current-checkpoint",true).await.unwrap();
        assert!(delivered.restored.is_empty(),"delivery must not recover model inputs");
        server.verify().await;
        IDLE_MATRIX_RPC.lock().unwrap().clear();
        for (name, value) in names.iter().zip(previous) {
            unsafe { if let Some(value) = value { std::env::set_var(name, value); }
                     else { std::env::remove_var(name); } }
        }
    }

    #[test]
    fn late_assignment_enters_the_original_history_once() {
        let work = json!({"kind":"task","team_id":"team","task_id":"task"});
        let mut input = json!({"work":work,"room_id":"!room:d","event_id":"$one","intent":"task_notification","input":{"sender":"@leader:d","content":{"body":"assigned"}}});
        let mut history = vec![ChatMessage::assistant("existing turn")];
        for _ in 0..2 {
            let msg = append_assignment(&mut history, &input, &work, "!room:d", "$one")
                .unwrap()
                .unwrap();
            let body: Value = serde_json::from_str(&msg.content).unwrap();
            assert_eq!(body["event_id"], "$one");
            assert_eq!(body["content"], input["input"]["content"]);
        }
        assert_eq!(history.len(), 2);
        assert!(append_assignment(&mut history, &input, &work, "!other:d", "$one").is_err());
        assert!(append_assignment(&mut history, &input, &work, "!room:d", "$other").is_err());
        input["work"]["team_id"] = json!("another");
        assert!(append_assignment(&mut history, &input, &work, "!room:d", "$one").is_err());
        input["work"] = work.clone();
        input["native_commit"] = json!({"native_ref":"existing"});
        assert!(
            append_assignment(&mut history, &input, &work, "!room:d", "$one")
                .unwrap()
                .is_none()
        );
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn task_room_supplement_preserves_the_actual_input_without_an_extra_message_turn() {
        let work = json!({"kind":"task","team_id":"team","task_id":"task"});
        let mut input = json!({"work":{"kind":"message"},"room_id":"!room:d","event_id":"$human",
            "intent":"message","input":{"sender":"@human:d","content":{"body":"Keep browser testing mandatory"}},
            "native_commit":{"native_ref":"previous-ordinary-session"}});
        let mut history = vec![ChatMessage::assistant("existing Task work")];
        for _ in 0..2 {
            append_assignment(&mut history, &input, &work, "!room:d", "$human").unwrap();
        }
        assert_eq!(history.len(), 2);
        let persisted: Value = serde_json::from_str(&history[1].content).unwrap();
        assert_eq!(persisted["event_id"], "$human");
        assert_eq!(persisted["content"], input["input"]["content"]);
        assert!(append_assignment(&mut history, &input, &work, "!other:d", "$human").is_err());
        for key in ["org.agentteams.coordination", "com.agentteams.control", "com.agentteams.answer"] {
            input["input"]["content"][key] = json!({});
            assert!(!ordinary_task_input(&input));
            assert!(append_assignment(&mut history, &input, &work, "!room:d", "$human").is_err());
            input["input"]["content"].as_object_mut().unwrap().remove(key);
        }
        input["work"] = json!({"kind":"task","team_id":"other","task_id":"other"});
        assert!(append_assignment(&mut history, &input, &work, "!room:d", "$human").is_err());
    }

    #[test]
    fn history_requires_the_same_accepted_event_and_room() {
        let source = json!({"type":"m.room.message","content":{"body":"one"},"sender":"@alice:d"});
        let record = json!({"input":source,"event_id":"$one","room_id":"!a:d"});
        let mut event = source;
        event["event_id"] = json!("$one");
        assert!(same_input(&event, &record));
        for (key, changed) in [
            ("room_id", json!("!b:d")),
            ("event_id", json!("$other")),
            ("sender", json!("@mallory:d")),
            ("content", json!({"body":"changed"})),
        ] {
            let mut altered = event.clone();
            altered[key] = changed;
            assert!(!same_input(&altered, &record));
        }
    }

    #[test]
    fn saved_reply_proof_is_bound_to_room_sender_bytes_and_transaction() {
        let mut event = json!({"type":"m.room.message","room_id":"!room:d","sender":"@me:d","event_id":"$ok",
            "content":{"msgtype":"m.text","body":"final","org.agentteams.reply_txn":"txn"}});
        let confirm = |event: &Value, legacy| {
            delivered_event(event, "!room:d", "@me:d", "final", "txn", legacy)
        };
        assert_eq!(confirm(&event, false).as_deref(), Some("$ok"));
        for (path, changed) in [
            ("/room_id", "!other:d"),
            ("/sender", "@else:d"),
            ("/content/body", "different"),
            ("/content/org.agentteams.reply_txn", "other"),
        ] {
            let mut bad = event.clone();
            *bad.pointer_mut(path).unwrap() = json!(changed);
            assert!(confirm(&bad, false).is_none());
        }
        event["content"]
            .as_object_mut()
            .unwrap()
            .remove("org.agentteams.reply_txn");
        event["unsigned"] = json!({"transaction_id":"txn"});
        assert!(confirm(&event, false).is_none());
        assert_eq!(confirm(&event, true).as_deref(), Some("$ok"));
    }

    #[test]
    fn only_current_scoped_unexpired_native_history_is_reused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session.json");
        let scope = json!(["team-a", "task-a"]);
        let history = json!([
            {"role":"user","content":"Continue task-a"},
            {"role":"assistant","content":"step one native tool call"},
            {"role":"tool","content":"step one result: artifact sha256 verified"}
        ]);
        let saved = json!({"format_version":1,"runtime":"openhuman","scope":scope,
            "authority":authority(),"checkpoint_digest":"checkpoint-4","session_id":"native-thread-a",
            "expires_at":now()+3600,"history":history,"native_digest":digest(&history)});
        std::fs::write(&path, saved.to_string()).unwrap();
        let (delivery_session, delivery_history) = select_session(&path, None, &scope);
        assert!(delivery_session.is_empty() && delivery_history.is_empty());
        let (id, restored) = select_session(&path, Some("checkpoint-4"), &scope);
        assert_eq!(id, "native-thread-a");
        assert_eq!(restored.len(), 3);
        assert_eq!(restored[2].role, "tool");
        assert!(restored[2].content.contains("artifact sha256 verified"));
        for (field, replacement) in [
            ("runtime", json!("hermes")),
            ("checkpoint_digest", json!("checkpoint-3")),
            ("scope", json!(["team-b", "task-a"])),
            ("scope", json!(["team-a", "task-b"])),
            ("authority", json!("another-worker")),
            ("expires_at", json!(now() - 1)),
            ("native_digest", json!("outdated-native-transcript")),
            ("format_version", json!(2)),
            ("history", json!([])),
        ] {
            let mut invalid = saved.clone();
            invalid[field] = replacement;
            std::fs::write(&path, invalid.to_string()).unwrap();
            let (new_id, restored) = select_session(&path, Some("checkpoint-4"), &scope);
            assert_ne!(new_id, "native-thread-a", "{field}");
            assert!(restored.is_empty(), "{field}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(select_session(&path, Some("checkpoint-4"), &scope)
            .1
            .is_empty());
        std::fs::write(&path, "{broken").unwrap();
        assert!(select_session(&path, Some("checkpoint-4"), &scope)
            .1
            .is_empty());
    }
}
