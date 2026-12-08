//! Provenance for the AgentTeams Matrix shell. Other channel inputs cannot offer it.

use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};
use tokio_util::sync::{CancellationToken, DropGuard};

use super::traits::ChannelMessage;
use crate::openhuman::agent::turn_origin::{self, AgentTurnOrigin};

const SIGNER: &str = "AGENTTEAMS_OPENHUMAN_PROMPT_ORIGIN_SIGNER";
static NEXT_UID: AtomicU32 = AtomicU32::new(20000);
static SHELLS: AsyncMutex<()> = AsyncMutex::const_new(());
static INPUTS: LazyLock<Mutex<HashMap<String, Input>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Input {
    room: String,
    sender: String,
    body_hash: [u8; 32],
    received: Instant,
    admitted: bool,
    revoked: CancellationToken,
}

pub(crate) fn enabled() -> bool {
    std::env::var_os(SIGNER).is_some_and(|path| !path.is_empty())
}

pub(crate) fn offer(event: &str, room: &str, sender: &str, body: &str) {
    if !enabled() {
        return;
    }
    let Ok(mut inputs) = INPUTS.lock() else {
        return;
    };
    inputs.retain(|_, input| input.admitted || input.received.elapsed() < Duration::from_secs(120));
    if inputs.len() < 512 {
        inputs.entry(event.to_owned()).or_insert_with(|| Input {
            room: room.to_owned(),
            sender: sender.to_owned(),
            body_hash: Sha256::digest(body).into(),
            received: Instant::now(),
            admitted: false,
            revoked: CancellationToken::new(),
        });
    }
}

pub(crate) fn reject_changed_input(event: &str, room: &str, sender: &str, body: &str) {
    if let Ok(inputs) = INPUTS.lock() {
        if let Some(input) = inputs.get(event) {
            let body_hash: [u8; 32] = Sha256::digest(body).into();
            if input.room != room || input.sender != sender || input.body_hash != body_hash {
                input.revoked.cancel();
            }
        }
    }
}

pub(crate) struct Admission(String);

impl Drop for Admission {
    fn drop(&mut self) {
        if let Ok(mut inputs) = INPUTS.lock() {
            if let Some(input) = inputs.remove(&self.0) {
                input.revoked.cancel();
            }
        }
    }
}

pub(crate) fn revoke(event: &str) {
    if let Ok(inputs) = INPUTS.lock() {
        if let Some(input) = inputs.get(event) {
            input.revoked.cancel();
        }
    }
}

pub(crate) fn admit(message: &ChannelMessage) -> Option<Admission> {
    if !enabled() || message.channel != "matrix" {
        return None;
    }
    let mut inputs = INPUTS.lock().ok()?;
    let input = inputs.get_mut(&message.id)?;
    if input.admitted
        || input.sender != message.sender
        || input.received.elapsed() >= Duration::from_secs(120)
        || input.revoked.is_cancelled()
    {
        return None;
    }
    input.admitted = true;
    Some(Admission(message.id.clone()))
}

fn source() -> Option<(String, CancellationToken)> {
    let AgentTurnOrigin::ExternalChannel {
        channel,
        sender: Some(sender),
        message_id,
        ..
    } = turn_origin::current()?
    else {
        return None;
    };
    let inputs = INPUTS.lock().ok()?;
    let input = inputs.get(&message_id)?;
    (channel == "matrix"
        && input.admitted
        && input.sender == sender
        && !input.revoked.is_cancelled())
    .then(|| (message_id, input.revoked.clone()))
}

pub(crate) struct Shell {
    _lifetime: DropGuard,
    _relay: Child,
    _lock: MutexGuard<'static, ()>,
    uid: String,
    token: String,
    socket: String,
    home: std::path::PathBuf,
}

impl Shell {
    pub(crate) async fn start(workspace: &Path) -> anyhow::Result<Option<Self>> {
        if !enabled() {
            return Ok(None);
        }
        let lock = SHELLS.lock().await;
        let uid = NEXT_UID.fetch_add(1, Ordering::Relaxed);
        anyhow::ensure!(uid < 60000, "OpenHuman exhausted its per-shell principals");
        let uid = uid.to_string();
        let (event, revoked) = source().unwrap_or_default();
        let lifetime = CancellationToken::new();
        let closed = lifetime.clone();
        let mut relay = Command::new("python3")
            .arg("/opt/agentteams/scripts/openhuman-prompt-shell.py")
            .arg(workspace)
            .arg(&uid)
            .arg(event)
            .stdout(std::process::Stdio::piped())
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        let lifetime = lifetime.drop_guard();
        let mut control = relay.stdin.take().expect("piped shell relay stdin");
        tokio::spawn(async move {
            tokio::select! {
                _ = closed.cancelled() => (),
                _ = revoked.cancelled() => {
                    let _ = control.write_all(b"r").await;
                    closed.cancelled().await;
                }
            }
        });
        let stdout = relay
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("Missing shell relay response"))?;
        let mut response = String::new();
        tokio::time::timeout(
            Duration::from_secs(8),
            BufReader::new(stdout).read_line(&mut response),
        )
        .await??;
        let (token, socket): (String, String) = serde_json::from_str(&response)?;
        Ok(Some(Self {
            _lifetime: lifetime,
            _relay: relay,
            _lock: lock,
            uid,
            token,
            socket,
            home: workspace.to_owned(),
        }))
    }

    pub(crate) fn command(&self, command: Command) -> Command {
        let original = command.into_std();
        let mut protected = Command::new("setpriv");
        protected
            .args([
                "--reuid",
                &self.uid,
                "--regid",
                "1000",
                "--clear-groups",
                "--no-new-privs",
            ])
            .arg(original.get_program())
            .args(original.get_args())
            .env_clear()
            .envs(
                original
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            )
            .env("HOME", &self.home)
            .env("AGENTTEAMS_AUTH_TOKEN_FILE", &self.token)
            .env("AGENTTEAMS_PROMPT_ORIGIN_SOCKET", &self.socket)
            .kill_on_drop(true);
        if let Some(url) = std::env::var_os("AGENTTEAMS_CONTROLLER_URL") {
            protected.env("AGENTTEAMS_CONTROLLER_URL", url);
        }
        if let Some(cwd) = original.get_current_dir() {
            protected.current_dir(cwd);
        }
        protected
    }
}
