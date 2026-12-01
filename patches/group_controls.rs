use super::DirectRun;
use crate::openhuman::channels::task_recovery::rpc;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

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
        let message_run = super::super::task_recovery::get(&run.id)
            .map_or_else(|| run.id.clone(), |execution| execution.progress_run_id());
        if let Ok(scope) = rpc(
            json!({"action":"matrix.group.start","room_id":run.room.room_id().as_str(),
            "sender":run.sender,"message_run":message_run}),
        )
        .await
        {
            if scope.is_object() {
                *self.scope.lock().unwrap() = Some(scope);
                let run = run.clone();
                *self.watcher.lock().unwrap() =
                    Some(tokio::spawn(async move { run.group.watch(&run).await }));
            }
        }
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
                self.settle(control, "rejected", "run_ended").await?;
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
        if let Some(control) = stop {
            let _ = self.settle(&control, "stopped", "").await;
        }
        for event in undelivered {
            let control = self.pending.lock().unwrap().remove(event);
            if let Some(control) = control {
                let _ = self.settle(&control, "rejected", "run_ended").await;
            }
        }
        let scope = self.scope.lock().unwrap().take();
        if let Some(scope) = scope {
            let status = if run.cancel.is_cancelled() {
                "stopped"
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
