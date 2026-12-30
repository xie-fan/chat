# syntax=docker/dockerfile:1

# ---------- 构建基础与可选本地已校验 SDK 代理上下文 ----------
FROM golang:1.26-bookworm AS builder-base
RUN mkdir -p /empty

# 默认空目录，保证正常 CI 无需额外 --build-context 即可直接 go mod download；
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
RUN --mount=type=bind,from=sdk_proxy,target=/sdk-proxy \
    if [ "$LOCAL_SDK_PROXY" = "true" ]; then \
      GOPROXY="file:///sdk-proxy,${GOPROXY:-https://proxy.golang.org,direct}" \
      GONOSUMDB="github.com/xie-fan/agent" \
      go mod download; \
    else \
      go mod download; \
    fi

COPY . .
RUN CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o /out/chat-agentd ./cmd/chat-agentd

# ---------- 运行时 ----------
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin agentd
WORKDIR /app
COPY --from=builder /out/chat-agentd ./chat-agentd
USER agentd
CMD ["./chat-agentd"]
