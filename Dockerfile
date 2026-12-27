# ---------------------------------------------------------------------------
# OpenHuman Worker — AgentTeams-integrated multi-stage Docker build
#
# Based on the upstream OpenHuman Dockerfile with the following changes:
#   - Enables `channel-matrix` feature flag for native Matrix support
#   - Installs mc (MinIO Client) for file sync with AgentTeams centralized storage
#   - Installs jq for JSON processing in entrypoint scripts
#   - Copies AgentTeams shared scripts and OpenHuman worker entrypoint
#   - Copies OpenHuman worker agent template (AGENTS.md, skills)
#
# License notice:
#   This image contains openhuman-core, licensed under GPL-3.0.
#   Source: https://github.com/tinyhumansai/openhuman (see OPENHUMAN_GIT_REF).
#   The GPL-3.0 license text is preserved at /usr/share/licenses/openhuman/LICENSE
#   inside the built image.
#
# Build context: this Harness repository. Shared AgentTeams contracts are
# supplied through the explicit `agentteams` named build context.
# Build: make build VERSION=local-YYYYmmddHHMMSS
# Run:     docker run --env-file .env agentteams/openhuman-worker:latest
# ---------------------------------------------------------------------------

# Top-level build args (must be declared before any FROM that references them).
ARG HIGRESS_REGISTRY=higress-registry.cn-hangzhou.cr.aliyuncs.com
ARG AGENTTEAMS_CONTROLLER_IMAGE=agentteams/agentteams-controller:latest

# ==========================================================================
# Stage 0: mc (MinIO Client) — pulled from internal image instead of dl.min.io
# Aligned with hermes / copaw / worker Dockerfiles to avoid public CDN latency.
# ==========================================================================
FROM ${HIGRESS_REGISTRY}/higress/mc:20260216 AS mc

# ==========================================================================
# Stage 1: agt CLI (from controller image)
# ==========================================================================
FROM ${AGENTTEAMS_CONTROLLER_IMAGE} AS agentteams-controller

# ==========================================================================
# Stage 2: Build the Rust binary with channel-matrix enabled
# ==========================================================================
FROM rust:1.93-bookworm AS builder

ENV DEBIAN_FRONTEND=noninteractive

# Optional Debian mirror for environments where deb.debian.org is slow / blocked.
# Pass `--build-arg APT_MIRROR=mirrors.aliyun.com` (or any working mirror host)
# to redirect apt to that mirror. Default empty = use the image's original source.
ARG APT_MIRROR=

# System dependencies required for compilation.
# ALSA / X11 / input headers are needed because cpal, enigo, arboard,
# and rdev are unconditional dependencies. matrix-sdk requires libssl-dev.
RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" \
            /etc/apt/sources.list.d/debian.sources 2>/dev/null || true; \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" \
            /etc/apt/sources.list 2>/dev/null || true; \
    fi && \
    apt-get update && apt-get install -y --no-install-recommends \
    build-essential \
    cmake \
    pkg-config \
    libssl-dev \
    libasound2-dev \
    libxdo-dev \
    libxtst-dev \
    libx11-dev \
    libevdev-dev \
    clang \
    mold \
    ca-certificates \
    git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# OpenHuman upstream source.
# Override via `docker --build-arg OPENHUMAN_REPO_URL=... OPENHUMAN_GIT_REF=...`
# to use a fork or a different release tag / commit.
#
# Pin the released native RunQueue integration; keep versions.env aligned.
ARG OPENHUMAN_REPO_URL=https://github.com/tinyhumansai/openhuman.git
ARG OPENHUMAN_GIT_REF=v0.57.18

# Pre-fetch openhuman source via git so the build is self-contained
# (no requirement for an `openhuman-src/` directory in the build context).
# Pinning to a tag / commit makes builds reproducible.
RUN git clone --depth 1 --branch "${OPENHUMAN_GIT_REF}" "${OPENHUMAN_REPO_URL}" /build/openhuman-src

COPY patches/session_receipts.rs /build/openhuman-src/src/openhuman/channels/session_receipts.rs
COPY patches/task_coordination.rs /build/openhuman-src/src/openhuman/channels/task_coordination.rs
COPY patches/task_recovery.rs /build/openhuman-src/src/openhuman/channels/task_recovery.rs
COPY patches/worker_matrix.rs /build/openhuman-src/src/openhuman/channels/providers/matrix/worker_sync.rs
COPY patches/group_controls.rs /build/openhuman-src/src/openhuman/channels/matrix_group_controls.rs
COPY patches/task_protocol.rs /build/openhuman-src/src/openhuman/channels/task_protocol.rs
COPY patches/task_telemetry.rs /build/openhuman-src/src/openhuman/channels/task_telemetry.rs
COPY patches/agentteams.patch /tmp/agentteams.patch
RUN git -C /build/openhuman-src apply /tmp/agentteams.patch
COPY patches/hitl.rs /build/openhuman-src/src/openhuman/approval/hitl.rs
COPY patches/unified-hitl.patch /tmp/unified-hitl.patch
RUN git -C /build/openhuman-src apply /tmp/unified-hitl.patch
COPY patches/task_progress.rs /build/openhuman-src/src/openhuman/channels/task_progress.rs
COPY patches/matrix-progress.patch /tmp/matrix-progress.patch
RUN git -C /build/openhuman-src apply /tmp/matrix-progress.patch
COPY patches/workspace-prompt.patch /tmp/workspace-prompt.patch
RUN git -C /build/openhuman-src apply /tmp/workspace-prompt.patch
COPY patches/prompt_origin.rs /build/openhuman-src/src/openhuman/channels/prompt_origin.rs
COPY patches/prompt-shell.patch /tmp/prompt-shell.patch
RUN git -C /build/openhuman-src apply /tmp/prompt-shell.patch
COPY patches/worker-runtime-hot-reload.patch /tmp/worker-runtime-hot-reload.patch
COPY patches/matrix-media.patch /tmp/matrix-media.patch
RUN git -C /build/openhuman-src apply /tmp/worker-runtime-hot-reload.patch
RUN git -C /build/openhuman-src apply /tmp/matrix-media.patch
COPY patches/matrix-child.patch /tmp/matrix-child.patch
RUN git -C /build/openhuman-src apply /tmp/matrix-child.patch

COPY patches/assistant-topics.patch /tmp/assistant-topics.patch
RUN git -C /build/openhuman-src apply /tmp/assistant-topics.patch

WORKDIR /build/openhuman-src

# Build with channel-matrix feature enabled (native Matrix support).
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=agentteams-openhuman-target-${TARGETARCH},target=/build/openhuman-src/target,sharing=locked \
    GGML_NATIVE=OFF cargo build --locked --release --bin openhuman-core --features channel-matrix \
    && cp target/release/openhuman-core /usr/local/bin/openhuman-core

# ==========================================================================
# Stage 3: Minimal runtime image with AgentTeams integration
# ==========================================================================
# Build the public CLI from the same pinned Core as the protocol assets.
FROM higress-registry.cn-hangzhou.cr.aliyuncs.com/higress/golang:1.26-alpine AS public-cli
WORKDIR /build
COPY --from=agentteams /agentteams-controller/ ./
RUN --mount=type=cache,target=/go/pkg/mod --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 go build -o /out/agt ./cmd/agt && /out/agt assistant --help > /dev/null && /out/agt time --help > /dev/null

FROM debian:bookworm-slim AS runtime

ENV DEBIAN_FRONTEND=noninteractive

# Re-declare APT_MIRROR for this stage (ARGs do not cross stages).
ARG APT_MIRROR=

RUN if [ -n "${APT_MIRROR}" ]; then \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" \
            /etc/apt/sources.list.d/debian.sources 2>/dev/null || true; \
        sed -i "s|deb.debian.org|${APT_MIRROR}|g; s|security.debian.org|${APT_MIRROR}|g" \
            /etc/apt/sources.list 2>/dev/null || true; \
    fi && \
    apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    python3 \
    python3-yaml \
    python3-venv \
    libssl3 \
    libasound2 \
    libxdo3 \
    libxtst6 \
    libx11-6 \
    libevdev2 \
    git \
    curl \
    jq \
    openssl \
    gosu \
    bash \
    && rm -rf /var/lib/apt/lists/*

# Install mc (MinIO Client) — pulled from the internal mc stage so the
# build does not depend on dl.min.io public CDN reachability.
COPY --from=mc /usr/bin/mc /usr/local/bin/mc.bin
RUN chmod +x /usr/local/bin/mc.bin

# Non-root user — fixed UID/GID for stable volume ownership
RUN groupadd --gid 10001 openhuman \
 && useradd --uid 10001 --gid 10001 --create-home --shell /bin/bash openhuman

ENV HOME=/home/openhuman

# Pre-create workspace directory
RUN mkdir -p /home/openhuman/.openhuman/skills \
             /home/openhuman/.openhuman/memory \
             /home/openhuman/.openhuman/shared \
             /home/openhuman/.openhuman/config \
             /home/openhuman/.openhuman/agent-config \
 && chown -R openhuman:openhuman /home/openhuman

# Copy AgentTeams shared scripts
COPY --from=agentteams shared/lib/ /opt/agentteams/scripts/lib/
RUN python3 -m venv /opt/venv/agentteams \
    && /opt/venv/agentteams/bin/pip install --no-cache-dir -r /opt/agentteams/scripts/lib/telemetry/requirements.txt
ENV PATH="/opt/venv/agentteams/bin:${PATH}"
RUN chmod +x /opt/agentteams/scripts/lib/*.sh 2>/dev/null || true

# Install mc-wrapper as /usr/local/bin/mc (STS credential refresh proxy)
RUN cp /opt/agentteams/scripts/lib/mc-wrapper.sh /usr/local/bin/mc \
 && chmod +x /usr/local/bin/mc

# Copy OpenHuman worker entrypoint
COPY scripts/openhuman-worker-entrypoint.sh /usr/local/bin/
COPY scripts/openhuman-prompt-shell.py /opt/agentteams/scripts/
COPY scripts/agent-tools-path.sh /etc/profile.d/agent-tools-path.sh
COPY scripts/configure-teamharness.py scripts/room_context.py scripts/worker_runtime_reload.py /opt/agentteams/scripts/
COPY --from=agentteams plugins/teamharness/ /opt/agentteams/plugins/teamharness/
RUN chmod +x /usr/local/bin/openhuman-worker-entrypoint.sh

# Copy OpenHuman worker agent template (AGENTS.md + skills)
COPY --from=agentteams manager/agent/openhuman-worker-agent/ /opt/agentteams/agent/openhuman-worker-agent/

# AgentTeams CLI — for worker lifecycle management via controller REST API
COPY --from=public-cli /out/agt /usr/local/bin/agt.bin
COPY --chmod=755 scripts/agt /usr/local/bin/agt

# Copy the built binary and upstream license (GPL-3.0 compliance: recipients
# must be able to identify the license of the included GPL component).
COPY --from=builder /usr/local/bin/openhuman-core /usr/local/bin/openhuman-core
COPY --from=builder /build/openhuman-src/LICENSE /usr/share/licenses/openhuman/LICENSE

# The entrypoint runs as root to set up mc credentials and volumes,
# then runs openhuman-core as the main process.
USER root

# Default environment
ENV OPENHUMAN_CORE_HOST=0.0.0.0
ENV OPENHUMAN_CORE_PORT=7788
# AgentTeams upgrades this managed runtime by replacing the image.
ENV OPENHUMAN_AUTO_UPDATE_ENABLED=false
ENV RUST_LOG=info

EXPOSE 7788

HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD curl -sf http://localhost:7788/health || exit 1

COPY --from=agentteams-controller \
    /opt/agentteams/agent/skills/worker-management/scripts/safe-extract-worker-skill.py \
    /opt/agentteams/agent/skills/worker-management/scripts/push-worker-skills.sh \
    /opt/agentteams/agent/skills/worker-management/scripts/
COPY --from=agentteams-controller /opt/agentteams/agent/skills/worker-management/references/skills-management.md /opt/agentteams/agent/skills/worker-management/references/

COPY health_adapter.py /opt/agentteams/health_adapter.py
RUN printf '#!/bin/sh\nexec python3 /opt/agentteams/health_adapter.py "$@"\n' > /opt/agentteams/harness-health \
    && chmod 0755 /opt/agentteams/harness-health

ENV AGENTTEAMS_WORKER_SKILL_HOT_RELOAD=1
LABEL io.agentteams.harness.prompt-source="workspace-v1"
ENTRYPOINT ["/usr/local/bin/openhuman-worker-entrypoint.sh"]
