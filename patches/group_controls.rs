use super::DirectRun;
use crate::openhuman::channels::task_recovery::rpc;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(super) fn supplement_text(event: &str, body: &str) -> String {
    format!("[Matrix {event}]\nThis is a supplement to the current request. \
        Keep earlier requirements unless the user explicitly changes them and preserve completed work. \
        Address the original request and all applicable supplements in one final response.\n\n{body}")
}

pub(crate) async fn media_body(
    client: &matrix_sdk::Client, id: &str, body: &str, mxc: &str, name: &str,
) -> anyhow::Result<String> {
    let root = std::env::var_os("OPENHUMAN_ACTION_DIR").ok_or_else(|| anyhow::anyhow!("missing workspace"))?;
    let path = cache_media(client, root.as_ref(), id, mxc, name).await?;
    Ok(format!("{body}\nMatrix attachment: {}", path.display()))
}

async fn cache_media(
    client: &matrix_sdk::Client, root: &std::path::Path, id: &str, mxc: &str, name: &str,
) -> anyhow::Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    use tokio::io::AsyncWriteExt;

    let uri: &matrix_sdk::ruma::MxcUri = mxc.into();
    let (server, media) = uri.parts()?;
    let ext = std::path::Path::new(name).extension().and_then(|e| e.to_str())
        .filter(|s| s.len() <= 12 && s.bytes().all(|b| b.is_ascii_alphanumeric())).unwrap_or("bin");
    let key = Sha256::digest(json!([id, mxc]).to_string());
    let path = root.join(format!("matrix-{key:x}.{ext}"));
    if tokio::fs::symlink_metadata(&path).await.is_ok_and(|m| m.is_file()) {
        return Ok(path);
    }
    let mut url = client.homeserver();
    url.path_segments_mut().map_err(|_| anyhow::anyhow!("invalid homeserver"))?.pop_if_empty()
        .extend(["_matrix", "client", "v1", "media", "download", server.as_str(), media]);
    let token = client.access_token().ok_or_else(|| anyhow::anyhow!("no Matrix session"))?;
    let mut response = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15)).build()?.get(url).bearer_auth(token).send().await?;
    anyhow::ensure!(response.status().is_success(), "Matrix media download failed");
    let tmp = tempfile::NamedTempFile::new_in(root)?;
    let mut file = tokio::fs::File::from_std(tmp.reopen()?);
    let mut remaining = 25 * 1024 * 1024;
    while let Some(chunk) = response.chunk().await? {
        anyhow::ensure!(chunk.len() <= remaining, "Matrix attachment too large");
        remaining -= chunk.len();
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    tmp.persist(&path)?;
    Ok(path)
}

#[cfg(test)]
#[tokio::test]
async fn media_download_uses_the_session_and_reuses_the_file_on_replay() {
    use matrix_sdk::{authentication::matrix::MatrixSession, Client, SessionMeta, SessionTokens};
    use wiremock::{matchers::{header, path}, Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(path("/_matrix/client/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versions":["v1.13"]})))
        .mount(&server).await;
    Mock::given(path("/_matrix/client/v1/media/download/test/id"))
        .and(header("authorization", "Bearer fixture"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"image")).expect(1).mount(&server).await;
    let client = Client::builder().homeserver_url(server.uri()).build().await.unwrap();
    client.restore_session(MatrixSession {
        meta: SessionMeta { user_id: "@worker:test".try_into().unwrap(), device_id: "TEST".into() },
        tokens: SessionTokens { access_token: "fixture".into(), refresh_token: None },
    }).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        let file = cache_media(&client, root.path(), "$event", "mxc://test/id", "../../input.jpg").await.unwrap();
        assert_eq!(file.parent().unwrap(), root.path());
        assert_eq!(file.extension().unwrap(), "jpg");
        assert_eq!(std::fs::read(file).unwrap(), b"image");
    }
    assert!(cache_media(&client, root.path(), "$event", "mxc://test/missing", "a.txt").await.is_err());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[derive(Default)]
pub(crate) struct GroupControls {
    pub enabled: AtomicBool,
    scope: Mutex<Option<Value>>,
    pending: Mutex<HashMap<String, Value>>,
    stop: Mutex<Option<Value>>,
    closing: CancellationToken,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl GroupControls {
    pub async fn start(&self, run: &Arc<DirectRun>) {
        let execution = super::super::task_recovery::get(&run.id);
        let message_run = execution
            .as_ref()
            .map_or_else(|| run.id.clone(), |execution| execution.progress_run_id());
        let task = execution
            .as_ref()
            .and_then(|execution| execution.group_task_identity());
        let start = json!({"action":"matrix.group.start","room_id":run.room.room_id().as_str(),
            "sender":run.sender,"message_run":message_run,"task":task,"steer_media":true});
        let run = run.clone();
        *self.watcher.lock().unwrap() = Some(tokio::spawn(async move {
            loop {
                let scope = tokio::select! {
                    _ = run.group.closing.cancelled() => return,
                    scope = rpc(start.clone()) => scope,
                };
                if let Ok(value) = scope {
                    if value.is_object() {
                        *run.group.scope.lock().unwrap() = Some(value);
                        break;
                    }
                }
                if start["task"].is_null() {
                    return;
                }
                tokio::select! {
                    _ = run.group.closing.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
            run.group.watch(&run).await;
        }));
    }

    async fn watch(&self, run: &DirectRun) {
        loop {
            tokio::select! {
                _ = self.closing.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
            let scope = self.scope.lock().unwrap().clone();
            let Ok(page) = rpc(json!({"action":"matrix.group.poll","scope":scope})).await else {
                continue;
            };
            *self.scope.lock().unwrap() = Some(page["scope"].clone());
            if let Some(controls) = page["controls"].as_array() {
                for control in controls {
                    if let Err(error) = self.receive(run, control).await {
                        tracing::warn!("Matrix group control deferred: {error}");
                    }
                }
            }
        }
    }

    async fn settle(
        &self,
        control: &Value,
        status: &str,
        reason: &str,
    ) -> Result<(), &'static str> {
        let scope = self
            .scope
            .lock()
            .unwrap()
            .clone()
            .ok_or("group run has ended")?;
        rpc(json!({"action":"matrix.group.finish","scope":scope,"control":control,"status":status,"reason":reason})).await?;
        Ok(())
    }

    async fn receive(&self, run: &DirectRun, control: &Value) -> Result<(), &'static str> {
        if self.closing.is_cancelled() || run.cancel.is_cancelled() || run.done.is_cancelled() {
            return self.settle(control, "rejected", "run_ending").await;
        }
        if control["action"] == "stop" {
            *self.stop.lock().unwrap() = Some(control.clone());
            crate::openhuman::channels::prompt_origin::revoke(&run.id);
            run.cancel.cancel();
        } else {
            let id = control["event_id"]
                .as_str()
                .ok_or("missing group control ID")?;
            let body = control["body"]
                .as_str()
                .ok_or("missing group control body")?;
            let attachment;
            let body = if let Some(mxc) = control["mxc_url"].as_str() {
                let name = control["filename"].as_str().unwrap_or(body);
                let client = run.room.client();
                let result = tokio::select! {
                    _ = self.closing.cancelled() => None,
                    result = media_body(&client, id, body, mxc, name) => result.ok(),
                };
                let Some(text) = result else {
                    return self.settle(control, "rejected", "run_ending").await;
                };
                attachment = text;
                &attachment
            } else {
                body
            };
            self.pending
                .lock()
                .unwrap()
                .insert(id.to_owned(), control.clone());
            if !run.steer(id, body).await {
                self.pending.lock().unwrap().remove(id);
                self.settle(control, "rejected", "run_ending").await?;
            }
        }
        Ok(())
    }

    pub async fn delivered(&self, event: &str) {
        let pending = self.pending.lock().unwrap().get(event).cloned();
        if let Some(control) = pending {
            if self.settle(&control, "accepted", "").await.is_ok() {
                self.pending.lock().unwrap().remove(event);
            }
        }
    }

    pub async fn finish(&self, run: &DirectRun, undelivered: &[String]) {
        self.closing.cancel();
        let watcher = self.watcher.lock().unwrap().take();
        if let Some(watcher) = watcher {
            let _ = watcher.await;
        }
        let stop = self.stop.lock().unwrap().take();
        let scope = self.scope.lock().unwrap().clone();
        let mut stopped = run.cancel.is_cancelled();
        if let Some(control) = stop {
            if scope
                .as_ref()
                .is_some_and(|value| value["task"].is_object())
            {
                stopped = rpc(json!({"action":"matrix.group.task_stop","scope":scope}))
                    .await
                    .is_ok_and(|result| result == true);
            }
            let (status, reason) = if stopped {
                ("stopped", "")
            } else {
                ("rejected", "task_report_unconfirmed")
            };
            let _ = self.settle(&control, status, reason).await;
        }
        for event in undelivered {
            let control = self.pending.lock().unwrap().remove(event);
            if let Some(control) = control {
                let _ = self.settle(&control, "rejected", "run_ending").await;
            }
        }
        let scope = self.scope.lock().unwrap().take();
        if let Some(scope) = scope {
            let status = if stopped {
                "stopped"
            } else if run.cancel.is_cancelled() {
                "failed"
            } else {
                "completed"
            };
            let _ = rpc(json!({"action":"matrix.group.close","scope":scope,"status":status})).await;
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }
}
