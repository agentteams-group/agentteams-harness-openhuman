//! Native Matrix display only. No run blocks are appended to model history.
use crate::openhuman::approval::matrix::Context;
use crate::openhuman::inference::provider::ProviderDelta;
use serde_json::{Value, json};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

tokio::task_local! { static DISPLAY: Arc<Display>; }
struct Display {
    context: Arc<Context>,
    run_id: String,
    child_count: AtomicUsize,
    published: AtomicBool,
    phase_complete: AtomicBool,
    writers: AtomicUsize,
    revision: AtomicUsize,
    supplement: Mutex<Option<String>>,
    preview: Mutex<Option<(String, String)>>,
}
// A later or concurrent writer invalidates the baseline, including on cancellation.
struct Writer(Arc<Display>);
impl Drop for Writer {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::SeqCst);
    }
}
pub(crate) struct Call {
    _writer: Option<Writer>,
    baseline: Option<(usize, Value, std::path::PathBuf)>,
    display: Arc<Display>,
    event: String,
    block: Value,
    segment: Option<String>,
}

fn safe(value: &Value) -> Value {
    match value {
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    let secret = [
                        "token",
                        "password",
                        "api_key",
                        "api-key",
                        "apikey",
                        "secret",
                        "authorization",
                        "credential",
                    ]
                    .iter()
                    .any(|part| lower.contains(part));
                    (
                        key.clone(),
                        if secret {
                            json!("[REDACTED]")
                        } else {
                            safe(value)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(safe).collect()),
        Value::String(text) => {
            if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) =
                serde_json::from_str::<Value>(text)
            {
                return json!(safe(&parsed).to_string());
            }
            let mut text = text.clone();
            for (key, secret) in std::env::vars() {
                if key == "AGENTTEAMS_FS_ACCESS_KEY"
                    && secret == std::env::var("AGENTTEAMS_WORKER_NAME").unwrap_or_default()
                {
                    continue;
                }
                if secret.len() >= 8
                    && ["TOKEN", "PASSWORD", "SECRET", "KEY", "AUTH"]
                        .iter()
                        .any(|part| key.contains(part))
                {
                    text = text.replace(&secret, "[REDACTED]");
                }
            }
            static PATTERNS: std::sync::LazyLock<Vec<(regex::Regex, &str)>> =
                std::sync::LazyLock::new(|| {
                    vec![
                (regex::Regex::new(r#"(?i)(Bearer\s+)[^\s\"',]+"#).unwrap(), "${1}[REDACTED]"),
                (regex::Regex::new(r#"(?i)((?:access_token|api_key|apiKey|password|secret|authorization)[\"']?\s*[:=]\s*)(\"[^\"]*\"|'[^']*'|[^\s,}]+)"#).unwrap(), "${1}\"[REDACTED]\""),
                (regex::Regex::new(r"(https?://)[^/\s@]+@").unwrap(), "${1}[REDACTED]@"),
            ]
                });
            for (pattern, replacement) in PATTERNS.iter() {
                text = pattern.replace_all(&text, *replacement).into_owned();
            }
            json!(text)
        }
        _ => value.clone(),
    }
}
fn bounded(value: &Value) -> Value {
    let value = safe(value);
    let text = value.to_string();
    if text.len() > 4096 {
        json!({"preview":text.chars().take(4096).collect::<String>(), "truncated":true})
    } else {
        value
    }
}
fn now() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
impl Display {
    async fn send(
        &self,
        block: Value,
        previous: Option<&str>,
        segment: Option<&str>,
    ) -> anyhow::Result<String> {
        let mut content = json!({"msgtype":"m.notice", "body":block["text"].as_str().or_else(|| block["tool_name"].as_str()).unwrap_or("执行过程"),
            "org.agentteams.progress_only":true, "m.mentions":{"user_ids":[]},
            "org.agentteams.run":{"version":"1", "run_id":self.run_id, "blocks":[block]}});
        if let Some(event_id) = segment {
            content["org.agentteams.run"]["supplement_event_id"] = json!(event_id);
            if block["type"] == "text" {
                content["org.agentteams.run"]["supplement_ack"] = json!(true);
                content["m.relates_to"] = json!({"m.in_reply_to":{"event_id":event_id}});
            }
        }
        let content = if let Some(event) = previous {
            json!({
            "msgtype":"m.notice", "body":"执行过程", "org.agentteams.progress_only":true,
            "m.new_content":content, "m.relates_to":{"rel_type":"m.replace","event_id":event}})
        } else {
            content
        };
        let event = self
            .context
            .channel
            .send_progress(&self.context.room, content)
            .await?;
        self.published.store(true, Ordering::Release);
        Ok(event)
    }
    async fn end(&self, kind: &str) {
        let title = match kind {
            "completed" => "已完成",
            "quiet" => "已处理",
            "cancelled" => "已停止",
            _ => "执行失败",
        };
        let segment = self.supplement.lock().unwrap().clone();
        if self.published.load(Ordering::Acquire) {
            if let Err(error) = self
                .send(
                    json!({"type":"end","kind":kind,"title":title}),
                    None,
                    segment.as_deref(),
                )
                .await
            {
                tracing::warn!(%error, "Matrix native progress closure failed");
            }
        }
    }
}
struct CloseOnDrop {
    display: Arc<Display>,
    finished: bool,
}
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if !self.finished {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let display = self.display.clone();
                runtime.spawn(async move { display.end("cancelled").await });
            }
        }
    }
}
pub(crate) async fn scope(
    run_id: String,
    future: impl Future<Output = anyhow::Result<String>>,
) -> anyhow::Result<String> {
    if super::task_recovery::quiet_leader_intake() {
        return future.await;
    }
    let run_id = crate::openhuman::channels::task_recovery::progress_run_id().unwrap_or(run_id);
    let context = crate::openhuman::approval::matrix::CONTEXT
        .try_with(Arc::clone)
        .ok();
    let Some(context) = context else {
        return future.await;
    };
    let display = Arc::new(Display {
        context,
        run_id,
        child_count: AtomicUsize::new(0),
        published: AtomicBool::new(false),
        phase_complete: AtomicBool::new(false),
        writers: AtomicUsize::new(0),
        revision: AtomicUsize::new(0),
        supplement: Mutex::new(None),
        preview: Mutex::new(None),
    });
    let mut closing = CloseOnDrop {
        display: display.clone(),
        finished: false,
    };
    let result = DISPLAY.scope(display.clone(), future).await;
    if !display.phase_complete.load(Ordering::Acquire) {
        let kind = match &result {
            Err(_) => "failed",
            Ok(text) if matches!(text.trim(), "" | "NO_REPLY") => "quiet",
            Ok(_) => "completed",
        };
        display.end(kind).await;
    }
    closing.finished = true;
    result
}
pub(crate) fn continue_after(event: &str, original: &str, supplement: &str) {
    let Ok(display) = DISPLAY.try_with(Arc::clone) else {
        return;
    };
    let event = event.to_owned();
    *display.supplement.lock().unwrap() = Some(event.clone());
    let data = json!({"original_request": original.chars().take(1800).collect::<String>(),
                     "latest_user_message": supplement.chars().take(1800).collect::<String>(),
                     "tool_progress": "the original tool segment is retained"})
    .to_string();
    tokio::spawn(async move {
        if let Err(error) = send_feedback(display, &event, &data).await {
            tracing::warn!(%error, "Matrix supplement feedback was unavailable");
        }
    });
}

async fn send_feedback(display: Arc<Display>, event: &str, data: &str) -> anyhow::Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("/opt/agentteams/harness-health")
        .arg("--supplement-feedback")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().expect("piped feedback input");
    input.write_all(data.as_bytes()).await?;
    drop(input);
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(9), child.wait_with_output()).await??;
    if result.status.success() {
        let output: Value = serde_json::from_slice(&result.stdout)?;
        if output["text"].as_str().is_some_and(|text| !text.is_empty()) {
            display
                .send(
                    json!({"type":"text", "text":safe(&output["text"])}),
                    None,
                    Some(event),
                )
                .await?;
        }
    }
    Ok(())
}
pub(crate) fn run_id() -> Option<String> {
    DISPLAY.try_with(|display| display.run_id.clone()).ok()
}
pub(crate) fn phase_completed() {
    let _ = DISPLAY.try_with(|display| display.phase_complete.store(true, Ordering::Release));
}
pub(crate) fn reply_content(
    text: &str,
    transaction: &str,
    run_id: &str,
    source: Option<&str>,
) -> Value {
    let mut content = json!({"msgtype":"m.text", "body":text,
        "org.agentteams.reply_txn":transaction, "org.agentteams.progress_only":true,
        "org.agentteams.run_id":run_id, "m.mentions":{"user_ids":[]}});
    if let Some(event_id) = source {
        content["m.relates_to"] = json!({"m.in_reply_to":{"event_id":event_id}});
    }
    content
}
pub(crate) fn reasoning_stream() -> Option<(
    tokio::sync::mpsc::Sender<ProviderDelta>,
    tokio::task::JoinHandle<()>,
)> {
    let display = DISPLAY.try_with(Arc::clone).ok()?;
    if super::task_protocol::suppress_progress() {
        return None;
    }
    let segment = display.supplement.lock().unwrap().clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let handle = tokio::spawn(async move {
        let mut text = String::new();
        let mut event = None;
        let mut last = None;
        while let Some(chunk) = rx.recv().await {
            let ProviderDelta::ThinkingDelta { delta } = chunk else { continue };
            if text.len() >= 16384 || delta.is_empty() {
                continue;
            }
            text.extend(delta.chars().take(4096));
            if last.is_some_and(|t: std::time::Instant| t.elapsed().as_secs() < 2) {
                continue;
            }
            last = Some(std::time::Instant::now());
            let block = json!({"type":"thinking","content":thinking_text(&text),"isStreaming":true});
            if let Ok(id) = display.send(block, event.as_deref(), segment.as_deref()).await {
                event.get_or_insert(id);
            }
        }
        *display.preview.lock().unwrap() = event.map(|id| (id, text));
    });
    Some((tx, handle))
}

fn thinking_text(text: &str) -> String {
    safe(&json!(text)).as_str().unwrap_or_default().chars().take(4096).collect()
}

pub(crate) async fn thinking(text: Option<&str>) {
    if super::task_protocol::suppress_progress() {
        return;
    }
    if let Ok(display) = DISPLAY.try_with(Arc::clone) {
        let segment = display.supplement.lock().unwrap().clone();
        let preview = display.preview.lock().unwrap().take();
        let Some(text) = text.filter(|s| !s.is_empty()).or_else(|| preview.as_ref().map(|p| p.1.as_str())) else {
            return;
        };
        let block = json!({"type":"thinking","content":thinking_text(text),"isStreaming":false});
        let previous = preview.as_ref().map(|p| p.0.as_str());
        if let Err(error) = display.send(block, previous, segment.as_deref()).await {
            tracing::warn!(%error, "Matrix native reasoning delivery failed");
        }
    }
}
async fn metadata(request: Value) -> Option<Value> {
    tokio::time::timeout(std::time::Duration::from_millis(650), query(request)).await.ok()?
}

async fn query(request: Value) -> Option<Value> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new("python3")
        .arg("/opt/agentteams/scripts/lib/run_file_activity.py")
        .kill_on_drop(true)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().ok()?;
    let data = request.to_string();
    child.stdin.take()?.write_all(data.as_bytes()).await.ok()?;
    let result = child.wait_with_output().await.ok()?;
    let info: Value = serde_json::from_slice(&result.stdout).ok()?;
    (result.status.success() && info.is_object()).then_some(info)
}

pub(crate) async fn start(id: &str, name: &str, arguments: &Value) -> Option<Call> {
    if super::task_protocol::suppress_progress() {
        return None;
    }
    let display = DISPLAY.try_with(Arc::clone).ok()?;
    let mut block = json!({"type":"tool_call","tool_call_id":id,"tool_name":name,
        "arguments":bounded(arguments),"status":"running","started_at":now()});
    let output = super::task_protocol::output_directory();
    let mut writer = None;
    let mut baseline = None;
    if matches!(name, "shell" | "file_write") {
        if let Some(project) = output.as_ref() {
            let idle = display.writers.fetch_add(1, Ordering::SeqCst) == 0;
            writer = Some(Writer(display.clone()));
            let revision = display.revision.fetch_add(1, Ordering::SeqCst) + 1;
            if idle && name == "shell" && arguments["background"] != true && arguments["run_in_background"] != true {
                if let Some(before) = metadata(json!({"operation":"before","project":project})).await {
                    baseline = Some((revision, before, project.clone()));
                }
            }
        }
    }
    if name == "file_write" {
        if let Some(path) = arguments["path"].as_str().filter(|s| !s.is_empty() && s.len() <= 4096) {
            let project = output.or_else(|| std::env::var_os("OPENHUMAN_ACTION_DIR").map(std::path::PathBuf::from));
            if let Some(info) = metadata(json!({"path":path, "project":project})).await {
                if info["path"].is_string() {
                    block["file_activity"] = info;
                }
            }
        }
    }
    if matches!(name, "spawn_worker_thread" | "spawn_subagent" | "spawn_async_subagent" | "spawn_parallel_agents")
        || name.starts_with("delegate_")
    {
        let tasks = arguments["tasks"].as_array().map(Vec::as_slice).unwrap_or(std::slice::from_ref(arguments));
        let mut children = Vec::new();
        let mut labels = Vec::new();
        for task in tasks {
            let number = display.child_count.fetch_add(1, Ordering::Relaxed) + 1;
            let field = |keys: &[&str]| keys.iter().find_map(|key| task[*key].as_str()?.trim().lines().next());
            let agent = field(&["name", "agent_id", "archetype"]).or_else(|| name.strip_prefix("delegate_"))
                .map(str::to_owned).unwrap_or_else(|| format!("子智能体 {number}"));
            let title = field(&["task_title", "task", "prompt"]).unwrap_or("");
            let agent = safe(&json!(agent)).as_str().unwrap_or_default().chars().take(48).collect::<String>();
            let title = safe(&json!(title)).as_str().unwrap_or_default().chars().take(120).collect::<String>();
            labels.push(format!("{agent} · {title}"));
            children.push(json!({"id":format!("child-{number}"), "name":agent, "task":title, "status":"creating"}));
        }
        block["subagent_action"] = json!("spawn_agent");
        block["subagent_target"] = json!(labels.join("、").chars().take(160).collect::<String>());
        block["subagents"] = json!(children);
    }
    let segment = display.supplement.lock().unwrap().clone();
    match display.send(block.clone(), None, segment.as_deref()).await {
        Ok(event) => Some(Call {
            _writer: writer,
            baseline,
            display,
            event,
            block,
            segment,
        }),
        Err(error) => {
            tracing::warn!(%error, "Matrix native tool start delivery failed");
            None
        }
    }
}
pub(crate) async fn finish(call: Option<Call>, result: &str, success: bool) {
    if let Some(mut call) = call {
        if let Some(path) = call.block["file_activity"]["path"].as_str() {
            let target = json!({"path":path});
            call.block["arguments"] = target;
        }
        if let (true, Some((revision, before, project))) = (success, call.baseline.take()) {
            if let Some(info) = metadata(json!({"operation":"after","project":project,"before":before})).await {
                if call.display.revision.load(Ordering::SeqCst) == revision && info["file_activity"]["path"].is_string() {
                    call.block["file_activity"] = info["file_activity"].clone();
                    if info["additional_files"].is_array() {
                        call.block["additional_files"] = info["additional_files"].clone();
                    }
                }
            }
        }
        call.block["status"] = json!(if success { "succeeded" } else { "failed" });
        let detached = call.block["tool_name"] == "spawn_async_subagent";
        if let Some(children) = call.block.get_mut("subagents").and_then(Value::as_array_mut) {
            let report = serde_json::from_str::<Value>(result).unwrap_or_default();
            for (index, child) in children.iter_mut().enumerate() {
                child["status"] = json!(if !success || report["parallel_agents"]["results"][index]["success"] == false {
                    "failed"
                } else if detached { "running" } else { "completed" });
            }
        }
        call.block["result"] = bounded(&json!(result));
        call.block["finished_at"] = json!(now());
        if let Err(error) = call
            .display
            .send(call.block, Some(&call.event), call.segment.as_deref())
            .await
        {
            tracing::warn!(%error, "Matrix native tool result delivery failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openhuman::channels::traits::{Channel, ChannelMessage, SendMessage};
    use std::sync::Mutex;
    #[test]
    fn saved_business_reply_keeps_the_native_process_identity_without_another_receipt() {
        let content = reply_content("独立验证通过，已交付 calc.py。", "own-transaction", "own-run", Some("$original"));
        assert_eq!(content["m.relates_to"]["m.in_reply_to"]["event_id"], "$original");
        assert_eq!(content["org.agentteams.run_id"], "own-run");
        assert_eq!(content["body"], "独立验证通过，已交付 calc.py。");
        assert_eq!(content["msgtype"], "m.text");
        assert_eq!(content["org.agentteams.reply_txn"], "own-transaction");
        assert_eq!(content["org.agentteams.progress_only"], true);
        assert_eq!(content["m.mentions"]["user_ids"], json!([]));
        assert!(content.get("org.agentteams.run").is_none());
    }
    #[tokio::test]
    async fn successful_task_phase_keeps_its_run_without_an_extra_quiet_notice() {
        let channel = Arc::new(Matrix::default());
        let context = Arc::new(Context { channel: channel.clone(), room: "!own".into(), sender: "@human".into() });
        crate::openhuman::approval::matrix::CONTEXT.scope(context, scope("test-run".into(), async {
            assert_eq!(run_id().as_deref(), Some("test-run"));
            thinking(Some("核对文件")).await;
            phase_completed();
            Ok(String::new())
        })).await.unwrap();
        assert_eq!(channel.sent.lock().unwrap().len(), 1);
    }
    #[tokio::test]
    async fn no_reply_and_failed_turns_have_distinct_endings() {
        for (result, kind) in [(Ok("NO_REPLY".into()), "quiet"), (Err(anyhow::anyhow!("failed")), "failed")] {
            let channel = Arc::new(Matrix::default());
            let context = Arc::new(Context { channel: channel.clone(), room: "!own".into(), sender: "@human".into() });
            let actual = crate::openhuman::approval::matrix::CONTEXT.scope(context, scope("test".into(), async {
                thinking(Some("检查")).await;
                result
            })).await;
            assert_eq!(actual.is_err(), kind == "failed");
            let rows = channel.sent.lock().unwrap();
            assert_eq!(rows[1]["org.agentteams.run"]["blocks"][0]["type"], "end");
            assert_eq!(rows[1]["org.agentteams.run"]["blocks"][0]["kind"], kind);
        }
    }
    #[tokio::test]
    async fn matrix_reasoning_previews_once_then_replaces_the_same_event() {
        let channel = Arc::new(Matrix::default());
        let context = Arc::new(Context { channel: channel.clone(), room: "!own".into(), sender: "@human".into() });
        crate::openhuman::approval::matrix::CONTEXT.scope(context, scope("test-run".into(), async {
            let (tx, handle) = reasoning_stream().unwrap();
            for word in ["one", "two"] {
                tx.send(ProviderDelta::ThinkingDelta { delta: word.into() }).await.unwrap();
            }
            drop(tx);
            handle.await.unwrap();
            assert_eq!(channel.sent.lock().unwrap().len(), 1);
            thinking(Some("complete")).await;
            Ok("完成回复".into())
        })).await.unwrap();
        let rows = channel.sent.lock().unwrap();
        assert_eq!(rows[0]["org.agentteams.run"]["blocks"][0]["isStreaming"], true);
        assert_eq!(rows[1]["m.relates_to"]["event_id"], "$1");
        assert_eq!(rows[1]["m.new_content"]["org.agentteams.run"]["blocks"][0]["content"], "complete");
        assert_eq!(rows[2]["org.agentteams.run"]["blocks"][0],
                   json!({"type":"end", "kind":"completed", "title":"已完成"}));
    }
    #[derive(Default)]
    struct Matrix {
        sent: Mutex<Vec<Value>>,
    }
    #[async_trait::async_trait]
    impl Channel for Matrix {
        fn name(&self) -> &str {
            "matrix"
        }
        async fn send(&self, _: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn listen(&self, _: tokio::sync::mpsc::Sender<ChannelMessage>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_progress(&self, room: &str, content: Value) -> anyhow::Result<String> {
            assert_eq!(room, "!own");
            let mut rows = self.sent.lock().unwrap();
            rows.push(content);
            Ok(format!("${}", rows.len()))
        }
    }
    #[tokio::test]
    async fn native_subagent_keeps_registered_name_and_short_task_title() {
        let channel = Arc::new(Matrix::default());
        let context = Arc::new(Context {
            channel: channel.clone(), room: "!own".into(), sender: "@human".into(),
        });
        crate::openhuman::approval::matrix::CONTEXT.scope(context, scope("test-run".into(), async {
            let call = start("child", "spawn_worker_thread", &json!({
                "agent_id":"researcher", "task_title":"扫描目录", "prompt":"较长任务说明"
            })).await;
            finish(call, "accepted", true).await;
            Ok("已发起".into())
        })).await.unwrap();
        let rows = channel.sent.lock().unwrap();
        let block = &rows[0]["org.agentteams.run"]["blocks"][0];
        assert_eq!(block["subagent_action"], "spawn_agent");
        assert_eq!(block["subagent_target"], "researcher · 扫描目录");
        assert_eq!(block["subagents"][0], json!({"id":"child-1", "name":"researcher", "task":"扫描目录", "status":"creating"}));
        assert_eq!(rows[1]["m.new_content"]["org.agentteams.run"]["blocks"][0]["subagents"][0]["status"], "completed");
        assert_eq!(rows[1]["m.new_content"]["org.agentteams.run"]["blocks"][0]["subagent_target"],
                   block["subagent_target"]);
    }
    #[tokio::test]
    async fn native_progress_keeps_ids_inputs_outputs_and_failure_independent_of_model_context() {
        assert_eq!(
            safe(&json!("Authorization: Bearer unconfigured-private-token")),
            json!("Authorization: \"[REDACTED]\" [REDACTED]")
        );
        assert!(
            !safe(&json!(r#"{"password":"unconfigured-private-value"}"#))
                .to_string()
                .contains("unconfigured-private-value")
        );
        let channel = Arc::new(Matrix::default());
        let context = Arc::new(Context {
            channel: channel.clone(),
            room: "!own".into(),
            sender: "@human".into(),
        });
        let display = Arc::new(Display {
            context,
            run_id: "own-run".into(),
            child_count: AtomicUsize::new(0),
            published: AtomicBool::new(false),
            phase_complete: AtomicBool::new(false),
            writers: AtomicUsize::new(0),
            revision: AtomicUsize::new(0),
            supplement: Mutex::new(None),
            preview: Mutex::new(None),
        });
        DISPLAY
            .scope(display.clone(), async {
                thinking(Some("独立检查页面。")).await;
                let first = start(
                    "one",
                    "read",
                    &json!({"path":"index.html","api_key":"sensitive-value"}),
                )
                .await;
                *display.supplement.lock().unwrap() = Some("$supplement".into());
                let second = start("two", "read", &json!({"path":"missing.html"})).await;
                finish(second, "not found", false).await;
                finish(first, "<html>ok</html>", true).await;
            })
            .await;
        display.end("quiet").await;
        let rows = channel.sent.lock().unwrap();
        assert_eq!(rows.len(), 6);
        let content = |index: usize| rows[index].get("m.new_content").unwrap_or(&rows[index]);
        let block = |index: usize| content(index)["org.agentteams.run"]["blocks"][0].clone();
        assert_eq!(block(0)["content"], "独立检查页面。");
        assert_eq!(block(3)["tool_call_id"], "two");
        assert_eq!(block(3)["status"], "failed");
        assert_eq!(content(3)["org.agentteams.run"]["supplement_event_id"], "$supplement");
        assert!(content(4)["org.agentteams.run"].get("supplement_event_id").is_none());
        assert_eq!(block(4)["tool_call_id"], "one");
        assert_eq!(block(4)["status"], "succeeded");
        assert_eq!(block(4)["arguments"]["api_key"], "[REDACTED]");
        assert_eq!(block(4)["result"], "<html>ok</html>");
        assert_eq!(rows[3]["m.relates_to"]["event_id"], "$3");
        assert_eq!(rows[4]["m.relates_to"]["event_id"], "$2");
        assert_eq!(block(5), json!({"type":"end", "kind":"quiet", "title":"已处理"}));
        assert!(rows
            .iter()
            .enumerate()
            .all(|(i, _)| content(i)["org.agentteams.progress_only"] == true
                && content(i)["org.agentteams.run"]["run_id"] == "own-run"
                && content(i)["m.mentions"]["user_ids"] == json!([])));
    }

    #[tokio::test]
    async fn cancelled_native_scope_closes_the_process_without_claiming_task_success() {
        let channel = Arc::new(Matrix::default());
        let context = Arc::new(Context {
            channel: channel.clone(),
            room: "!own".into(),
            sender: "@human".into(),
        });
        let turn = crate::openhuman::approval::matrix::CONTEXT.scope(
            context,
            scope("cancelled-run".into(), async {
                start("one", "read", &json!({"path":"calc.py"})).await;
                std::future::pending().await
            }),
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), turn)
                .await
                .is_err()
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let rows = channel.sent.lock().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[1]["org.agentteams.run"]["blocks"][0]["kind"],
            "cancelled"
        );
    }
}
