# syntax=docker/dockerfile:1

# ---------- 构建基础与可选本地已校验 SDK 代理上下文 ----------
FROM golang:1.26-bookworm AS builder-base
RUN mkdir -p /empty

# 默认空目录，保证正常 CI/公网构建无需额外 --build-context 即可直接 go mod download；
# 本地未发布 SDK 时可显式传入：
#   --build-arg LOCAL_SDK_PROXY=true --build-context sdk_proxy=<GOMODCACHE>/cache/download
FROM scratch AS sdk_proxy
COPY --from=builder-base /empty /

# ---------- 编译 ----------
FROM builder-base AS builder
WORKDIR /src
COPY go.mod go.sum ./

ARG LOCAL_SDK_PROXY=false
ARG GOPROXY
# 仅在依赖拉取阶段按需挂载只读 Deploy Key（BuildKit secret: agent_sdk_deploy_key），
# 沿用 CI 固定 GitHub 主机指纹，拉取后立即清理并执行 go mod verify；
# 未提供 secret 且未启用 LOCAL_SDK_PROXY 时保留默认公开路径。
RUN --mount=type=bind,from=sdk_proxy,target=/sdk-proxy \
    --mount=type=secret,id=agent_sdk_deploy_key,target=/run/secrets/agent_sdk_deploy_key,mode=0400,required=false \
    set -eu; \
    if [ -z "${GOPROXY:-}" ]; then unset GOPROXY; fi; \
    if [ "$LOCAL_SDK_PROXY" = "true" ]; then \
      GOPROXY="file:///sdk-proxy,${GOPROXY:-https://proxy.golang.org,direct}" \
      GONOSUMDB="github.com/xie-fan/agent" \
      go mod download; \
      go mod verify; \
    elif [ -s /run/secrets/agent_sdk_deploy_key ]; then \
      tmp_ssh=$(mktemp -d /tmp/agent-sdk-ssh.XXXXXX); \
      trap 'rm -rf "$tmp_ssh"' EXIT; \
      chmod 700 "$tmp_ssh"; \
      key_file="$tmp_ssh/deploy_key"; \
      known_hosts="$tmp_ssh/known_hosts"; \
      ( umask 077; tr -d '\r' < /run/secrets/agent_sdk_deploy_key | awk '{print}' > "$key_file" ); \
      printf '%s\n' 'github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl' > "$known_hosts"; \
      chmod 600 "$key_file" "$known_hosts"; \
      GOPRIVATE="github.com/xie-fan/agent" \
      GIT_TERMINAL_PROMPT=0 \
      GIT_SSH_COMMAND="ssh -i '$key_file' -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes -o HostKeyAlgorithms=ssh-ed25519 -o UserKnownHostsFile='$known_hosts' -o GlobalKnownHostsFile=/dev/null" \
      GIT_CONFIG_COUNT=1 \
      GIT_CONFIG_KEY_0="url.ssh://git@github.com/xie-fan/agent.insteadOf" \
      GIT_CONFIG_VALUE_0="https://github.com/xie-fan/agent" \
      go mod download; \
      rm -rf "$tmp_ssh"; \
      go mod verify; \
    else \
      go mod download; \
      go mod verify; \
    fi

COPY . .
RUN CGO_ENABLED=0 GOPROXY=off go build -trimpath -ldflags="-s -w" -o /out/chat-agentd ./cmd/chat-agentd

# ---------- 运行时 ----------
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin agentd
WORKDIR /app
COPY --from=builder /out/chat-agentd ./chat-agentd
USER agentd
CMD ["./chat-agentd"]
