//! Provenance for the AgentTeams Matrix shell. Other channel inputs cannot offer it.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard};

use super::traits::ChannelMessage;
use crate::openhuman::agent::turn_origin::{self, AgentTurnOrigin};

const SIGNER: &str = "AGENTTEAMS_OPENHUMAN_PROMPT_ORIGIN_SIGNER";
static NEXT_UID: AtomicU32 = AtomicU32::new(20000);
static SHELLS: AsyncMutex<()> = AsyncMutex::const_new(());
static INPUTS: LazyLock<Mutex<HashMap<String, Input>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct Input {
    sender: String,
    received: Instant,
    admitted: bool,
}

pub(crate) fn enabled() -> bool {
    std::env::var_os(SIGNER).is_some_and(|path| !path.is_empty())
}

pub(crate) fn offer(event: &str, sender: &str) {
    if !enabled() {
        return;
    }
    let Ok(mut inputs) = INPUTS.lock() else {
        return;
    };
    inputs.retain(|_, input| input.admitted || input.received.elapsed() < Duration::from_secs(120));
    if inputs.len() < 512 {
        inputs.entry(event.to_owned()).or_insert_with(|| Input {
            sender: sender.to_owned(),
            received: Instant::now(),
            admitted: false,
        });
    }
}

pub(crate) struct Admission(String);

impl Drop for Admission {
    fn drop(&mut self) {
        if let Ok(mut inputs) = INPUTS.lock() {
            inputs.remove(&self.0);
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
    {
        return None;
    }
    input.admitted = true;
    Some(Admission(message.id.clone()))
}

fn source() -> Option<String> {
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
    (channel == "matrix" && input.admitted && input.sender == sender).then_some(message_id)
}

pub(crate) struct Shell {
    _relay: Child,
    _lock: MutexGuard<'static, ()>,
    uid: String,
    token: String,
    socket: String,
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
        let mut relay = Command::new("python3")
            .arg("/opt/agentteams/scripts/openhuman-prompt-shell.py")
            .arg(workspace)
            .arg(&uid)
            .arg(source().unwrap_or_default())
            .stdout(std::process::Stdio::piped())
            .stdin(std::process::Stdio::piped())
            .spawn()?;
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
            _relay: relay,
            _lock: lock,
            uid,
            token,
            socket,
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
