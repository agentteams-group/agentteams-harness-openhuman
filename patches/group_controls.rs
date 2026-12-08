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
            "sender":run.sender,"message_run":message_run,"task":task});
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
