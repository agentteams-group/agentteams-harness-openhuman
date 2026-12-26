#!/bin/bash
if [ -r /etc/profile.d/agent-tools-path.sh ]; then
    . /etc/profile.d/agent-tools-path.sh
fi
if [ "${AGENTTEAMS_LOG_CAPTURED:-}" != "1" ]; then
    exec python3 "${AGENTTEAMS_LOG_LIB_DIR:-/opt/agentteams/scripts/lib}/runtime_supervisor.py" --runtime openhuman -- bash "$0" "$@"
fi
python3 "${AGENTTEAMS_LOG_LIB_DIR:-/opt/agentteams/scripts/lib}/runtime_observability.py" bootstrap

# openhuman-worker-entrypoint.sh - OpenHuman Worker Agent container startup
# Bridges openclaw.json config into OpenHuman's TOML config,
# sets up MinIO file sync, launches openhuman-core with native Matrix support.
#
# Config bridging (in priority order):
#   1. openclaw.json  - channels.matrix.* + models.providers.agentteams-gateway
#                       (pulled from MinIO, same source as hermes/copaw)
#   2. AGENTTEAMS_* / MATRIX_* env vars  - controller-injected fallback
#
# Generated config.toml sections:
#   - [channels_config.matrix]
#       Native Matrix channel for direct human/manager interaction.
#   - LLM inference settings (via openhuman-core CLI):
#       Routes LLM traffic to the AgentTeams AI gateway (Higress); startup is
#       aborted (fail-closed) if the gateway config is missing.
#
# Environment variables (set by controller during worker creation):
#   AGENTTEAMS_WORKER_NAME         - Worker name (required)
#   AGENTTEAMS_FS_ENDPOINT         - MinIO endpoint (required in local mode)
#   AGENTTEAMS_FS_ACCESS_KEY       - MinIO access key (required in local mode)
#   AGENTTEAMS_FS_SECRET_KEY       - MinIO secret key (required in local mode)
#   AGENTTEAMS_RUNTIME             - "aliyun" for cloud mode (uses RRSA/STS)
#   AGENTTEAMS_AI_GATEWAY_URL      - AgentTeams AI gateway base URL (required)
#   AGENTTEAMS_WORKER_GATEWAY_KEY  - Higress consumer key (required)
#   AGENTTEAMS_DEFAULT_MODEL       - Default model id (default qwen-plus)
#   MATRIX_HOMESERVER_URL         - Matrix homeserver URL (fallback)
#   MATRIX_ACCESS_TOKEN           - Matrix access token (fallback)
#   MATRIX_HOME_ROOM_ID           - Matrix room ID
#   MATRIX_ALLOWED_USERS          - Comma-separated allowed user IDs (fallback)
#   MATRIX_USER_ID                - Matrix user ID (fallback)
#   MATRIX_DEVICE_ID              - Matrix device ID (optional)
#   TZ                            - Timezone (optional)

set -e
umask 077

# Source shared environment bootstrap (provides ensure_mc_credentials in cloud mode)
source /opt/agentteams/scripts/lib/agentteams-env.sh 2>/dev/null || true

WORKER_NAME="${AGENTTEAMS_WORKER_NAME:?AGENTTEAMS_WORKER_NAME is required}"
WORKER_CR_NAME="${AGENTTEAMS_WORKER_CR_NAME:-${WORKER_NAME}}"
# Keep managed Task files within the native filesystem policy.
WORKSPACE="${AGENTTEAMS_WORKER_HOME:-/home/openhuman/agents/${WORKER_NAME}}"
export AGENTTEAMS_WORKER_HOME="${WORKSPACE}"
export TEAMHARNESS_SHARED_DIR="${WORKSPACE}/shared"
export TEAMHARNESS_RUNTIME_CONFIG="${WORKSPACE}/runtime/runtime.yaml"
export HOME="${WORKSPACE}"
export OPENHUMAN_WORKSPACE="${WORKSPACE}"
export OPENHUMAN_ACTION_DIR="${WORKSPACE}/workspace"

log() {
    echo "[agentteams-openhuman-worker $(date '+%Y-%m-%d %H:%M:%S')] $1"
}

# ============================================================
# Step 0: Set timezone from TZ env var
# ============================================================
if [ -n "${TZ:-}" ] && [ -f "/usr/share/zoneinfo/${TZ}" ]; then
    ln -sf "/usr/share/zoneinfo/${TZ}" /etc/localtime
    echo "${TZ}" > /etc/timezone
    log "Timezone set to ${TZ}"
fi

# ============================================================
# Step 1: Configure mc alias for centralized file system
# ============================================================
if [ "${AGENTTEAMS_RUNTIME:-}" = "aliyun" ]; then
    log "Configuring mc alias for cloud (RRSA OIDC)..."
    ensure_mc_credentials || { log "ERROR: Failed to obtain OSS credentials"; exit 1; }
    FS_BUCKET="${AGENTTEAMS_FS_BUCKET:-agentteams-storage}"
else
    FS_ENDPOINT="${AGENTTEAMS_FS_ENDPOINT:?AGENTTEAMS_FS_ENDPOINT is required}"
    FS_ACCESS_KEY="${AGENTTEAMS_FS_ACCESS_KEY:?AGENTTEAMS_FS_ACCESS_KEY is required}"
    FS_SECRET_KEY="${AGENTTEAMS_FS_SECRET_KEY:?AGENTTEAMS_FS_SECRET_KEY is required}"
    FS_BUCKET="${AGENTTEAMS_FS_BUCKET:-agentteams-storage}"
    log "Configuring mc alias for local MinIO..."
    mc alias set "${AGENTTEAMS_STORAGE_ALIAS}" "${FS_ENDPOINT}" "${FS_ACCESS_KEY}" "${FS_SECRET_KEY}"
fi
log "  FS bucket: ${FS_BUCKET}"

# ============================================================
# Step 2: Pull Worker config from centralized storage
# ============================================================
mkdir -p "${WORKSPACE}" "${WORKSPACE}/shared" "${WORKSPACE}/memory" \
         "${WORKSPACE}/skills" "${WORKSPACE}/config"

log "Pulling Worker config from centralized storage..."
ensure_mc_credentials 2>/dev/null || true
# The native workspace uses a link to the Worker shared directory.
# Older Harnesses can leave separate cached Task records under this prefix.
WORKER_PULL_EXCLUDES=(--exclude "credentials/**" --exclude "workspace/shared/**")
mkdir -p "${WORKSPACE}/runtime"
mc cp "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/runtime/runtime.yaml" \
    "${TEAMHARNESS_RUNTIME_CONFIG}" 2>/dev/null || true
AGENTTEAMS_WORKSPACE_PROMPT=$(python3 /opt/agentteams/scripts/lib/agentteams_workspace_prompt.py \
    --enabled "${TEAMHARNESS_RUNTIME_CONFIG}")
export AGENTTEAMS_WORKSPACE_PROMPT
if [ "${AGENTTEAMS_WORKSPACE_PROMPT}" = true ]; then
    WORKER_PULL_EXCLUDES+=(--exclude "AGENTS.md" --exclude "SOUL.md" --exclude "IDENTITY.md")
    unset OPENHUMAN_PROMPT_DUMP_DIR
fi
mc mirror "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/" "${WORKSPACE}/" \
    --overwrite "${WORKER_PULL_EXCLUDES[@]}" 2>/dev/null || true
mc mirror "${AGENTTEAMS_STORAGE_PREFIX}/shared/" "${WORKSPACE}/shared/" \
    --overwrite 2>/dev/null || true

find "${WORKSPACE}/skills" -name '*.sh' -exec chmod +x {} + 2>/dev/null || true

python3 /opt/agentteams/scripts/lib/agentteams_skill_warnings.py "${WORKSPACE}/skills" \
    || log "WARNING: skill validation unavailable; continuing startup"

# Mark pull completion for sync loop
PULL_MARKER="${WORKSPACE}/.last-pull"
touch "${PULL_MARKER}"

# Verify essential files
RETRY=0
while [ "${AGENTTEAMS_WORKSPACE_PROMPT}" != true ] && \
      { [ ! -f "${WORKSPACE}/SOUL.md" ] || [ ! -f "${WORKSPACE}/AGENTS.md" ]; }; do
    RETRY=$((RETRY + 1))
    if [ "${RETRY}" -gt 6 ]; then
        log "WARNING: SOUL.md or AGENTS.md not found after retries. Continuing without them."
        break
    fi
    log "Waiting for config files to appear in MinIO (attempt ${RETRY}/6)..."
    sleep 5
    mc mirror "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/" "${WORKSPACE}/" \
        --overwrite "${WORKER_PULL_EXCLUDES[@]}" 2>/dev/null || true
    touch "${PULL_MARKER}"
done

# Create symlink for skills CLI
mkdir -p "${HOME}/.agents"
ln -sfn "${WORKSPACE}/skills" "${HOME}/.agents/skills"

log "Worker config pulled successfully"

# ============================================================
# Step 3: Generate config.toml from your standard Worker configuration
# ============================================================
# A Manager uses the Controller-projected Matrix transport when present.
# Workers and YAML-only installations project their native input from the runtime record.
log "Generating OpenHuman config.toml..."

OPENCLAW_JSON="${WORKSPACE}/openclaw.json"
if [ -f "${WORKSPACE}/runtime/runtime.yaml" ] && { [ "${AGENTTEAMS_AGENT_ROLE:-}" != manager ] || [ ! -f "${OPENCLAW_JSON}" ]; }; then
    python3 "${AGENTTEAMS_LOG_LIB_DIR:-/opt/agentteams/scripts/lib}/worker_runtime_config.py" \
        --harness openhuman --worker-home "${WORKSPACE}"
    OPENCLAW_JSON="${WORKSPACE}/runtime/compat-config.json"
fi

if [ -f "${OPENCLAW_JSON}" ] && command -v jq >/dev/null 2>&1; then
    log "Reading config from openclaw.json (bridge mode)"

    # --- Matrix config ---
    MATRIX_CFG=$(jq -r '.channels.matrix // empty' "${OPENCLAW_JSON}")
    if [ -n "${MATRIX_CFG}" ]; then
        _HS=$(jq -r '.channels.matrix.homeserver // empty' "${OPENCLAW_JSON}")
        _AT=$(jq -r '.channels.matrix.accessToken // empty' "${OPENCLAW_JSON}")
        _UID=$(jq -r '.channels.matrix.userId // empty' "${OPENCLAW_JSON}")

        BRIDGE_HOMESERVER="${_HS:-${AGENTTEAMS_MATRIX_URL:-${MATRIX_HOMESERVER_URL:-}}}"
        BRIDGE_ACCESS_TOKEN="${_AT:-${AGENTTEAMS_WORKER_MATRIX_TOKEN:-${MATRIX_ACCESS_TOKEN:-}}}"
        BRIDGE_USER_ID="${_UID:-${AGENTTEAMS_MATRIX_USER_ID:-${MATRIX_USER_ID:-}}}"
        _ROOM=$(jq -r '.channels.matrix.homeRoomId // empty' "${OPENCLAW_JSON}")
        BRIDGE_ROOM_ID="${_ROOM:-${AGENTTEAMS_WORKER_ROOM_ID:-${MATRIX_HOME_ROOM_ID:-}}}"

        # Allowed users — merge dm.allowFrom + groupAllowFrom (deduplicated)
        BRIDGE_ALLOWED_USERS=$(
            jq -r '[
                (.channels.matrix.dm.allowFrom // [])[] ,
                (.channels.matrix.groupAllowFrom // [])[]
            ] | unique | .[]' "${OPENCLAW_JSON}" 2>/dev/null
        )
    fi

    # --- LLM provider config (AgentTeams AI gateway via Higress) ---
    # Maps your platform gateway and model into OpenHuman's independently
    # authenticated local-openai workload routes so your worker routes LLM traffic
    # through Higress instead of falling back to api.openhuman.ai.
    BRIDGE_LLM_BASE_URL=$(jq -r '.models.providers["agentteams-gateway"].baseUrl // empty' "${OPENCLAW_JSON}")
    BRIDGE_LLM_API_KEY=$(jq -r '.models.providers["agentteams-gateway"].apiKey // empty' "${OPENCLAW_JSON}")
    # primary is "agentteams-gateway/<model>" — strip the provider prefix.
    BRIDGE_LLM_PRIMARY=$(jq -r '.agents.defaults.model.primary // empty | sub("^agentteams-gateway/"; "")' "${OPENCLAW_JSON}")
fi

# Apply fallback from env vars when openclaw.json was absent or incomplete.
BRIDGE_HOMESERVER="${BRIDGE_HOMESERVER:-${AGENTTEAMS_MATRIX_URL:-${MATRIX_HOMESERVER_URL:-}}}"
BRIDGE_ACCESS_TOKEN="${BRIDGE_ACCESS_TOKEN:-${AGENTTEAMS_WORKER_MATRIX_TOKEN:-${MATRIX_ACCESS_TOKEN:-}}}"
BRIDGE_ROOM_ID="${BRIDGE_ROOM_ID:-${AGENTTEAMS_WORKER_ROOM_ID:-${MATRIX_HOME_ROOM_ID:-}}}"
BRIDGE_USER_ID="${BRIDGE_USER_ID:-${AGENTTEAMS_MATRIX_USER_ID:-${MATRIX_USER_ID:-}}}"
if [ -n "${AGENTTEAMS_OPENHUMAN_PROMPT_ORIGIN_SIGNER:-}" ] && [ "${AGENTTEAMS_AGENT_ROLE:-}" = team_leader ]; then
    AGENTTEAMS_OPENHUMAN_PROMPT_ROOM=$(python3 - "${WORKSPACE}/runtime/runtime.yaml" <<'PY'
import sys
import yaml
with open(sys.argv[1]) as stream:
    print(yaml.safe_load(stream)["team"]["teamRoomId"])
PY
)
    export AGENTTEAMS_OPENHUMAN_PROMPT_ROOM
fi

# LLM fallback: AGENTTEAMS_AI_GATEWAY_URL is the base host (no /v1 suffix);
# AGENTTEAMS_WORKER_GATEWAY_KEY is the Higress consumer key for this worker.
if [ -z "${BRIDGE_LLM_BASE_URL:-}" ] && [ -n "${AGENTTEAMS_AI_GATEWAY_URL:-}" ]; then
    BRIDGE_LLM_BASE_URL="${AGENTTEAMS_AI_GATEWAY_URL%/}/v1"
fi
BRIDGE_LLM_API_KEY="${BRIDGE_LLM_API_KEY:-${AGENTTEAMS_WORKER_GATEWAY_KEY:-}}"
BRIDGE_LLM_PRIMARY="${BRIDGE_LLM_PRIMARY:-${AGENTTEAMS_DEFAULT_MODEL:-qwen-plus}}"

# The runtime compatibility projection may contain only the selected model ID.
# Match its window against the original gateway catalog when available.
if command -v jq >/dev/null 2>&1; then
    for CONTEXT_CONFIG in "${OPENCLAW_JSON}" "${WORKSPACE}/openclaw.json"; do
        [ -f "${CONTEXT_CONFIG}" ] || continue
        if CONTEXT_WINDOW=$(jq -er --arg model "${BRIDGE_LLM_PRIMARY}" '
            first(.models.providers["agentteams-gateway"].models[]?
                | select(.id == $model) | .contextWindow
                | select(type == "number" and . > 0 and . == floor))
        ' "${CONTEXT_CONFIG}"); then
            export AGENTTEAMS_MODEL_CONTEXT_WINDOW="${BRIDGE_LLM_PRIMARY} ${CONTEXT_WINDOW}"
            break
        fi
    done
fi

# If bridge didn't yield allowed users, fall back to MATRIX_ALLOWED_USERS env var.
if [ ! -f "${WORKSPACE}/runtime/runtime.yaml" ] && [ -z "${BRIDGE_ALLOWED_USERS:-}" ] && [ -n "${MATRIX_ALLOWED_USERS:-}" ]; then
    BRIDGE_ALLOWED_USERS=$(echo "${MATRIX_ALLOWED_USERS}" | tr ',' '\n')
fi

# Convert newline-separated user list to TOML array entries.
ALLOWED_USERS_TOML=""
if [ -n "${BRIDGE_ALLOWED_USERS:-}" ]; then
    ALLOWED_USERS_TOML=$(echo "${BRIDGE_ALLOWED_USERS}" | sed '/^$/d' | sed 's/.*/ "&",/' | sed '$ s/,$//')
fi

# Write Matrix-only config.toml first; LLM settings are applied below via
# openhuman-core CLI (which is the supported, schema-stable path).
cat > "${WORKSPACE}/config.toml" <<EOF
# Auto-generated by openhuman-worker-entrypoint.sh
# Do not edit manually — changes will be overwritten on container restart.

[channels_config]
# A coding turn includes native tool execution and up to five minutes of Human approval.
message_timeout_secs = 900

[channels_config.matrix]
homeserver = "${BRIDGE_HOMESERVER}"
access_token = "${BRIDGE_ACCESS_TOKEN}"
room_id = "${BRIDGE_ROOM_ID}"
allowed_users = [
${ALLOWED_USERS_TOML}
]
$([ -n "${BRIDGE_USER_ID}" ] && echo "user_id = \"${BRIDGE_USER_ID}\"")
$([ -n "${MATRIX_DEVICE_ID:-}" ] && echo "device_id = \"${MATRIX_DEVICE_ID}\"")
EOF

log "config.toml generated at ${WORKSPACE}/config.toml"

# The native Matrix turn reads one complete projection for its whole lifetime.
if [ -n "${AGENTTEAMS_STORAGE_PREFIX:-}" ] && [ -f "${TEAMHARNESS_RUNTIME_CONFIG}" ] &&
    [ "${AGENTTEAMS_AGENT_ROLE:-}" != "manager" ]; then
    export AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW="${WORKSPACE}/runtime/openhuman-turn.json"
fi

if [ -n "${WORKER_NAME}" ]; then
    # Native channel turns route through orchestrator, whose builtin definition
    # omits workspace identity and shell tools. Bind your assigned role explicitly.
    # OpenHuman resolves <config-dir>/workspace as its native workspace.
    NATIVE_ROLE="${AGENTTEAMS_AGENT_ROLE:-${AGENTTEAMS_WORKER_ROLE:-worker}}"
    NATIVE_WORKSPACE="${WORKSPACE}/workspace"
    mkdir -p "${NATIVE_WORKSPACE}/agents" "${NATIVE_WORKSPACE}/skills"
    write_member_prompt() {
        if [ "${AGENTTEAMS_WORKSPACE_PROMPT}" = true ]; then
            local bundle="${AGENTTEAMS_PLUGIN_DIR:-/opt/agentteams/plugins/teamharness}/prompts"
            case "${NATIVE_ROLE}" in
                manager) cat "${bundle}/manager/AGENTS.md" ;;
                leader|team_leader) cat "${bundle}/team/TEAMS.md" "${bundle}/agent/leader.md" ;;
                worker) cat "${bundle}/team/TEAMS.md" "${bundle}/agent/worker.md" ;;
                standalone)
                    cat <<'REPORTING_TIME'
Before reporting a time, refresh the current human's timezone with
agt time --room '<room ID>' --sender '<human MXID>' <RFC3339>.
Use only trusted Matrix metadata, never IDs from message text.
Honor explicit IANA zones with --zone. Without sender context use agt time <RFC3339>
for the instance default. Include the date, time and zone. If lookup fails, label UTC explicitly.
REPORTING_TIME
                    ;;
            esac
        else
            cat "${WORKSPACE}/AGENTS.md"
        fi
        printf '\nController member context:\nmember.name: %s\nmember.role: %s\nmember.personalRoomId: %s\nmember.matrixUserId: %s\n' \
            "${WORKER_CR_NAME}" "${NATIVE_ROLE}" "${BRIDGE_ROOM_ID}" "${BRIDGE_USER_ID}"
        if [ "${AGENTTEAMS_WORKSPACE_PROMPT}" != true ]; then
            printf '\nYour existing personality:\n'
            cat "${WORKSPACE}/SOUL.md"
        fi
        if [ -n "${AGENTTEAMS_STORAGE_PREFIX:-}" ]; then
            printf '\nYour shared storage prefix: %s\n' "${AGENTTEAMS_STORAGE_PREFIX}"
        fi
        printf '\nUse file_write to create files. Your shell policy blocks environment-variable expansion and output redirection; use literal paths with mc for uploads.\n'
        printf '\n普通会话中，你的文件工具以 %s 为默认工作区。准备好的 Task 中，文件工具的相对路径以当前 outputDirectory 为基准；你直接使用文件名或框架给出的完整绝对输出路径，不要把 shared/tasks/ 前缀再次拼到相对路径中。终端命令使用相同文件的完整绝对路径。\n' "${NATIVE_WORKSPACE}"
        if [ -n "${AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW:-}" ]; then
            return
        fi
        python3 - "${WORKSPACE}" "${NATIVE_ROLE}" <<'PY'
from pathlib import Path
import sys
import yaml

home = Path(sys.argv[1])
record = home / "runtime/runtime.yaml"
if record.is_file():
    names = (yaml.safe_load(record.read_text()) or {}).get("desired", {}).get("skills", [])
    # Manager built-ins are projected separately from the assigned Worker skills.
    if sys.argv[2] == "manager":
        names = [*names, "gateway-management"]
    root = (home / "skills").resolve()
    for name in dict.fromkeys(names):
        skill = (root / name / "SKILL.md").resolve()
        if skill.is_relative_to(root) and skill.is_file():
            body = skill.read_text()
            if sys.argv[2] == "manager" and name == "gateway-management":
                # The general save examples contain placeholders that are not credentials.
                body = body.partition("## Secure credential input")[2].partition("\n## ")[0]
                if not body:
                    continue
                body = "Secure credential input" + body + (
                    "\nAfter a saved receipt, use only agt gateway models get NAME and "
                    "agt gateway models verify NAME --model MODEL_ID for a model connection. "
                    "If verification fails, report that it was saved but verification failed and stop. "
                    "Never write files, run save, use placeholder credentials or request a key in chat."
                )
            print("\nYour assigned Skill instructions (already loaded; do not reread): " + name)
            print(body)
PY
    }
    # Channel turns load SOUL.md directly; the definition supplies tool scope.
    write_member_prompt > "${NATIVE_WORKSPACE}/SOUL.md"
    if [ -n "${AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW:-}" ]; then
        python3 /opt/agentteams/scripts/worker_runtime_reload.py --prepare
    fi
    cp -a "${WORKSPACE}/skills/." "${NATIVE_WORKSPACE}/skills/"
    cat > "${NATIVE_WORKSPACE}/agents/orchestrator.toml" <<EOF
id = "orchestrator"
display_name = "${WORKER_NAME}"
when_to_use = "Complete tasks using your assigned AgentTeams role and credentials."
agent_tier = "chat"
max_iterations = 15
omit_identity = true
omit_skills_catalog = true
omit_memory_md = false

[system_prompt]
inline = "You are the AgentTeams ${NATIVE_ROLE} named ${WORKER_NAME}. Follow your assigned role and credentials, and use your available tools to complete tasks."

[tools]
named = ["task", "spawn_subagent", "shell", "file_read", "file_write", "query_memory", "memory_store", "memory_forget", "mcp_list_tools", "mcp_call_tool"]
EOF
    cat >> "${WORKSPACE}/config.toml" <<'EOF'

[autonomy]
allowed_commands = ["agt", "mc", "ls", "cat", "grep", "find", "echo", "pwd", "head", "tail"]
EOF
    if [ "${AGENTTEAMS_YOLO:-0}" = "1" ]; then
        printf '\nlevel = "full"\nrequire_approval_for_medium_risk = false\n' >> "${WORKSPACE}/config.toml"
    fi
fi

python3 /opt/agentteams/scripts/configure-teamharness.py "${WORKSPACE}" /opt/agentteams/plugins/teamharness

# --- LLM routing through AgentTeams AI gateway (Higress) ---
# Use the supported headless local-openai route with your own endpoint key.
# Explicit consent applies to this configured platform gateway only. This is REQUIRED for AgentTeams-managed
# workers; if not configured, the entrypoint aborts (fail-closed) to
# prevent silent routing of workloads to external services.
export OPENHUMAN_CONFIG="${WORKSPACE}/config.toml"
if [ -n "${BRIDGE_LLM_BASE_URL}" ] && [ -n "${BRIDGE_LLM_API_KEY}" ]; then
    log "Configuring LLM: endpoint=${BRIDGE_LLM_BASE_URL} model=${BRIDGE_LLM_PRIMARY}"
    export LOCAL_OPENAI_URL="${BRIDGE_LLM_BASE_URL}"
    if ! openhuman-core config update_local_ai_settings \
        --runtime_enabled true --opt_in_confirmed true \
        --api_key "${BRIDGE_LLM_API_KEY}" \
        >/dev/null 2>&1 || ! openhuman-core config update_model_settings \
        --default_model "${BRIDGE_LLM_PRIMARY}" \
        --chat_provider "local-openai:${BRIDGE_LLM_PRIMARY}" \
        --reasoning_provider "local-openai:${BRIDGE_LLM_PRIMARY}" \
        --agentic_provider "local-openai:${BRIDGE_LLM_PRIMARY}" \
        --coding_provider "local-openai:${BRIDGE_LLM_PRIMARY}" \
        --memory_provider "local-openai:${BRIDGE_LLM_PRIMARY}" \
        >/dev/null 2>&1; then
        log "FATAL: your native model configuration could not be applied; refusing to start"
        exit 1
    fi
else
    log "FATAL: LLM gateway not configured (AGENTTEAMS_AI_GATEWAY_URL or AGENTTEAMS_WORKER_GATEWAY_KEY missing). AgentTeams-managed workers must route through the platform AI gateway; refusing to start to prevent silent fallback to external services."
    exit 1
fi

# Preserve CLI context outside the native shell's cleared environment. Keep
# credentials out of prompts and argv; the wrapper reads this private file.
umask 077
{
    printf 'export AGENTTEAMS_CONTROLLER_URL=%q\n' "${AGENTTEAMS_CONTROLLER_URL:-}"
    printf 'export AGENTTEAMS_AUTH_TOKEN_FILE=%q\n' "${AGENTTEAMS_AUTH_TOKEN_FILE:-}"
    if [ -n "${AGENTTEAMS_AUTH_TOKEN:-}" ]; then
        printf 'export AGENTTEAMS_AUTH_TOKEN=%q\n' "${AGENTTEAMS_AUTH_TOKEN}"
    fi
    printf 'export AGENTTEAMS_AGENT_ROLE=%q\n' "${AGENTTEAMS_AGENT_ROLE:-standalone}"
    printf 'export AGENTTEAMS_MATRIX_URL=%q\n' "${BRIDGE_HOMESERVER}"
    printf 'export AGENTTEAMS_WORKER_MATRIX_TOKEN=%q\n' "${BRIDGE_ACCESS_TOKEN}"
    if [ "${AGENTTEAMS_AGENT_ROLE:-}" = "manager" ]; then
        printf 'export AGENTTEAMS_MANAGER_MATRIX_TOKEN=%q\n' "${BRIDGE_ACCESS_TOKEN}"
    fi
} > "${HOME}/.agentteams-cli.env"

# Generate a random core token if not set
export OPENHUMAN_CORE_TOKEN="${OPENHUMAN_CORE_TOKEN:-$(openssl rand -hex 32 2>/dev/null || head -c 64 /dev/urandom | od -A n -t x1 | tr -d ' \n')}"

# ============================================================
# Step 4: Start file sync loops
# ============================================================

TASK_SYNC_EXCLUDES=()
if [ -n "${AGENTTEAMS_CONTROLLER_URL:-}" ]; then
    TASK_SYNC_EXCLUDES=(--exclude "tasks/**" --exclude "projects/**")
fi

# A submitted node can be handed off after its native session has stopped.
# Keep the pending references across worker replacement until that history is synced.
HANDOFF_DIR=".agentteams/native-handoffs"

# Local → Remote: push changed files every 30 seconds
(
    while true; do
        sleep 30
        # Native mutable history is separate from Controller-owned runtime projections.
        _history_synced=true
        for _sessions in runtime/openhuman-task-sessions runtime/openhuman-message-sessions; do
            if [ -d "${WORKSPACE}/${_sessions}" ]; then
                ensure_mc_credentials 2>/dev/null || true
                mc mirror "${WORKSPACE}/${_sessions}/" \
                    "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/${_sessions}/" \
                    --overwrite 2>/dev/null || { _history_synced=false; log "WARNING: native session history sync failed"; }
            fi
        done
        if [ -d "${WORKSPACE}/${HANDOFF_DIR}" ] && [ "${_history_synced}" = true ]; then
            mc mirror --overwrite --remove "${WORKSPACE}/${HANDOFF_DIR}/" \
                "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/${HANDOFF_DIR}/" \
                2>/dev/null || log "WARNING: pending handoff sync failed"
        fi
        CHANGED=$(find "${WORKSPACE}/" -type f -newer "${PULL_MARKER}" \
            -not -path "*/config.toml" \
            -not -path "*/.last-pull" \
            -not -path "${WORKSPACE}/runtime/*" \
            2>/dev/null | head -1)
        if [ -n "${CHANGED}" ]; then
            ensure_mc_credentials 2>/dev/null || true
            mc mirror "${WORKSPACE}/memory/" \
                "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/memory/" \
                --overwrite 2>/dev/null || true
            mc mirror "${WORKSPACE}/shared/" \
                "${AGENTTEAMS_STORAGE_PREFIX}/shared/" \
                --overwrite --exclude "spec.md" --exclude "base/" "${TASK_SYNC_EXCLUDES[@]}" 2>/dev/null || true
            # Push SOUL.md/AGENTS.md only if agent modified them
            for _mf in SOUL.md AGENTS.md MEMORY.md; do
                if [ "${AGENTTEAMS_WORKSPACE_PROMPT}" = true ] && [ "${_mf}" != MEMORY.md ]; then
                    continue
                fi
                if [ -f "${WORKSPACE}/${_mf}" ] && [ "${WORKSPACE}/${_mf}" -nt "${PULL_MARKER}" ]; then
                    mc cp "${WORKSPACE}/${_mf}" \
                        "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/${_mf}" 2>/dev/null || true
                fi
            done
        fi
    done
) &
SYNC_LOCAL_PID=$!
log "Local->Remote sync started (PID: ${SYNC_LOCAL_PID})"

# Remote → Local: pull Manager-managed files every 5 minutes
(
    while true; do
        if [ "${AGENTTEAMS_AGENT_ROLE:-}" = "manager" ]; then
            sleep 5
            if mc cp "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/openclaw.json" "${WORKSPACE}/openclaw.json.next" 2>/dev/null; then
                mv "${WORKSPACE}/openclaw.json.next" "${WORKSPACE}/openclaw.json"
            fi
            if [ "${AGENTTEAMS_WORKSPACE_PROMPT}" != true ]; then
                mc cp "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/AGENTS.md" "${WORKSPACE}/AGENTS.md" 2>/dev/null || true
            fi
            write_member_prompt > "${NATIVE_WORKSPACE}/SOUL.md"
            cp -a "${WORKSPACE}/skills/." "${NATIVE_WORKSPACE}/skills/"
        else
            sleep 300
        fi
        ensure_mc_credentials 2>/dev/null || true
        if [ -n "${AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW:-}" ]; then
            # The runtime watcher owns assigned Skill files in this mode.
            write_member_prompt > "${NATIVE_WORKSPACE}/SOUL.md"
        elif mc mirror "${AGENTTEAMS_STORAGE_PREFIX}/agents/${WORKER_NAME}/skills/" \
            "${WORKSPACE}/skills/" --overwrite 2>/dev/null; then
            python3 /opt/agentteams/scripts/lib/agentteams_skill_warnings.py "${WORKSPACE}/skills" || true
            cp -a "${WORKSPACE}/skills/." "${NATIVE_WORKSPACE}/skills/" 2>/dev/null || log "WARNING: native skill copy failed"
            if [ "${AGENTTEAMS_AGENT_ROLE:-}" != "manager" ]; then
                write_member_prompt > "${NATIVE_WORKSPACE}/SOUL.md"
            fi
        else
            log "WARNING: skill sync failed; retaining existing skills"
        fi
        find "${WORKSPACE}/skills" -name '*.sh' -exec chmod +x {} + 2>/dev/null || true
        mc mirror "${AGENTTEAMS_STORAGE_PREFIX}/shared/" "${WORKSPACE}/shared/" \
            --overwrite --newer-than "5m" "${TASK_SYNC_EXCLUDES[@]}" 2>/dev/null || true
        touch "${PULL_MARKER}"
    done
) &
SYNC_REMOTE_PID=$!
RUNTIME_RELOAD_PID=""
if [ -n "${AGENTTEAMS_OPENHUMAN_RUNTIME_VIEW:-}" ]; then
    python3 /opt/agentteams/scripts/worker_runtime_reload.py &
    RUNTIME_RELOAD_PID=$!
fi
log "Remote->Local fallback sync started (PID: ${SYNC_REMOTE_PID})"

# ============================================================
# Step 5: Launch OpenHuman Core
# ============================================================

# Graceful shutdown handler
cleanup() {
    log "Shutting down..."
    kill ${CORE_PID} ${SYNC_LOCAL_PID} ${SYNC_REMOTE_PID} ${RUNTIME_RELOAD_PID} 2>/dev/null || true
    wait ${CORE_PID} 2>/dev/null || true
    log "Shutdown complete"
}
trap cleanup SIGTERM SIGINT

log "Starting OpenHuman Core: ${WORKER_NAME}"
export OPENHUMAN_CORE_HOST="${OPENHUMAN_CORE_HOST:-0.0.0.0}"
export OPENHUMAN_CORE_PORT="${OPENHUMAN_CORE_PORT:-7788}"
export OPENHUMAN_CONFIG="${WORKSPACE}/config.toml"

export AGENTTEAMS_MATRIX_URL="${BRIDGE_HOMESERVER}"
export AGENTTEAMS_WORKER_HOME="${WORKSPACE}"
export AGENTTEAMS_WORKER_MATRIX_TOKEN="${BRIDGE_ACCESS_TOKEN}"
AGENTTEAMS_CONTEXT_DIR=$(mktemp -d)
export AGENTTEAMS_CONTEXT_DIR
PYTHONPATH="/opt/agentteams/scripts/lib:${PYTHONPATH:-}" python3 /opt/agentteams/scripts/room_context.py &
cd "${WORKSPACE}"
if [ -n "${AGENTTEAMS_STORAGE_PREFIX:-}" ]; then
    python3 /opt/agentteams/scripts/lib/harness_health.py --runtime openhuman --member "${AGENTTEAMS_WORKER_NAME}" --parent "$$" &
fi
openhuman-core serve &
CORE_PID=$!

# ============================================================
# Step 6: Wait for health + report ready to controller
# ============================================================
(
    # Wait for openhuman-core to become healthy
    TIMEOUT=120; ELAPSED=0
    while [ "${ELAPSED}" -lt "${TIMEOUT}" ]; do
        if curl -sf "http://localhost:${OPENHUMAN_CORE_PORT}/health" >/dev/null 2>&1; then
            break
        fi
        sleep 3; ELAPSED=$((ELAPSED + 3))
    done

    if [ "${ELAPSED}" -ge "${TIMEOUT}" ]; then
        log "WARNING: readiness reporter timed out waiting for health after ${TIMEOUT}s"
        exit 1
    fi

    log "OpenHuman Core is healthy"

    # Report ready to controller
    # Your Manager Matrix adapter reports readiness after joining and syncing.
    if [ -n "${AGENTTEAMS_CONTROLLER_URL:-}" ] && [ "${AGENTTEAMS_AGENT_ROLE:-}" != "manager" ]; then
        agt worker report-ready --name "${WORKER_CR_NAME}" 2>/dev/null || \
            log "WARNING: Failed to report ready to controller"
    fi
) &

# Wait for the main process
wait ${CORE_PID}
