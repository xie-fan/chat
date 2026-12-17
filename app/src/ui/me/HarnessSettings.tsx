import { useEffect, useId, useMemo, useRef, useState } from "react";
import { getServer, harnessApi, harnessMcpUrl } from "../../api";
import { setState } from "../../store";
import { bindStyles } from "../../styles/cx";
import type { HarnessSettingsView, HarnessTokenView } from "../../types";
import { CheckIcon, CopyIcon, PlusIcon, TrashIcon } from "../icons";
import { confirmDialog } from "../Modal";
import styles from "./HarnessSettings.module.css";

const cx = bindStyles(styles);

const CLEANUP_OPTIONS: Array<{ days: number; label: string }> = [
  { days: 3, label: "3 天" },
  { days: 7, label: "7 天" },
  { days: 30, label: "30 天" },
  { days: 0, label: "仅手动" },
];

type GuideTab = "remote_mcp" | "local_mcp" | "cli";

const GUIDE_TABS: Array<{ id: GuideTab; label: string }> = [
  { id: "remote_mcp", label: "远程 MCP（零安装）" },
  { id: "local_mcp", label: "本地 MCP（chat-bridge）" },
  { id: "cli", label: "CLI 命令" },
];

function maskToken(token: string): string {
  if (token.length <= 16) return token;
  return `${token.slice(0, 12)}…${token.slice(-4)}`;
}

let lastCopyAnnounced = "";

async function copyWithFallback(text: string): Promise<boolean> {
  if (!text) return false;
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // fall through to legacy copy
  }
  const previousFocus = document.activeElement as HTMLElement | null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  field.style.cssText = "position:fixed;inset-block-start:0;opacity:0";
  document.body.append(field);
  field.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    previousFocus?.focus?.({ preventScroll: true });
  }
}

function CopyTextButton({
  text,
  label,
  ariaLabel,
  testId,
}: {
  text: string;
  label: string;
  ariaLabel?: string;
  testId?: string;
}) {
  const [state, setCopyState] = useState<"idle" | "ok" | "fail">("idle");
  const [liveText, setLiveText] = useState("");
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    },
    [],
  );

  const onCopy = async () => {
    if (timerRef.current) clearTimeout(timerRef.current);
    const ok = await copyWithFallback(text);
    setCopyState(ok ? "ok" : "fail");
    let msg = ok ? "已复制" : "复制失败";
    if (msg === lastCopyAnnounced) msg += "\u00A0";
    lastCopyAnnounced = msg;
    setLiveText("");
    requestAnimationFrame(() => setLiveText(msg));
    timerRef.current = setTimeout(() => {
      setCopyState("idle");
      setLiveText("");
    }, 2000);
  };

  return (
    <span className={cx("copy-wrap")}>
      <button
        type="button"
        className={cx("ghost-btn")}
        data-testid={testId}
        data-copied={state === "ok" ? "" : undefined}
        data-failed={state === "fail" ? "" : undefined}
        aria-label={ariaLabel}
        onClick={() => void onCopy()}
      >
        {state === "ok" ? <CheckIcon size={14} /> : <CopyIcon />}
        <span>{label}</span>
      </button>
      <span
        role="status"
        className={cx(
          `copy-tip${state !== "idle" ? " copy-tip-visible" : ""}${state === "fail" ? " copy-tip-failed" : ""}`,
        )}
      >
        {liveText}
      </span>
    </span>
  );
}

export default function HarnessSettings() {
  const idPrefix = useId().replace(/[^a-zA-Z0-9_-]/g, "");
  const [tokens, setTokens] = useState<HarnessTokenView[]>([]);
  const [settings, setSettings] = useState<HarnessSettingsView>({
    auto_cleanup_days: 7,
    done_sessions: 0,
  });
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const [machineName, setMachineName] = useState("");
  const [freshTokenId, setFreshTokenId] = useState<string | null>(null);
  const [selectedTokenId, setSelectedTokenId] = useState<string>("");
  const [guideTab, setGuideTab] = useState<GuideTab>("remote_mcp");
  const [cleanupNotice, setCleanupNotice] = useState("");

  const tabRefs = useRef<Array<HTMLButtonElement | null>>([]);

  useEffect(() => {
    let alive = true;
    setLoading(true);
    void Promise.all([harnessApi.listTokens(), harnessApi.getSettings()])
      .then(([toks, cfg]) => {
        if (!alive) return;
        setTokens(toks);
        setSettings(cfg);
        if (toks.length > 0) setSelectedTokenId((prev) => prev || toks[0].id);
      })
      .catch((e) => {
        if (!alive) return;
        setErr(e instanceof Error ? e.message : "加载 Harness 配置失败");
      })
      .finally(() => {
        if (alive) setLoading(false);
      });
    return () => {
      alive = false;
    };
  }, []);

  const activeToken = useMemo(() => {
    return (
      tokens.find((t) => t.id === selectedTokenId)?.token ??
      tokens[0]?.token ??
      "<YOUR_HARNESS_TOKEN>"
    );
  }, [tokens, selectedTokenId]);

  const activeMachine = useMemo(() => {
    return (
      tokens.find((t) => t.id === selectedTokenId)?.name ??
      tokens[0]?.name ??
      "gpu-box"
    );
  }, [tokens, selectedTokenId]);

  const serverUrl = getServer() || (typeof location !== "undefined" ? location.origin : "https://chat.example.com");
  const mcpUrl = harnessMcpUrl();

  const snippets = useMemo<Record<GuideTab, string>>(() => {
    return {
      remote_mcp: JSON.stringify(
        {
          mcpServers: {
            chat: {
              url: mcpUrl,
              headers: {
                Authorization: `Bearer ${activeToken}`,
              },
            },
          },
        },
        null,
        2,
      ),
      local_mcp: JSON.stringify(
        {
          mcpServers: {
            chat: {
              command: "chat-bridge",
              args: ["mcp"],
              env: {
                CHAT_URL: serverUrl,
                CHAT_HARNESS_TOKEN: activeToken,
              },
            },
          },
        },
        null,
        2,
      ),
      cli: [
        `# 1. 初始化一次即可（机器标签自动取令牌名：${activeMachine}）`,
        `chat-bridge init --url "${serverUrl}" --token "${activeToken}"`,
        ``,
        `# 2. 创建任务会话（返回 session_id）`,
        `SID=$(chat-bridge open --project "my-repo" --name "夜间回归排查" --harness "Codex")`,
        ``,
        `# 3. 发送进度 / 附件，并阻塞等待你的回复`,
        `chat-bridge send --session "$SID" "发现 2 个边界分支，选方案 A 还是方案 B？" --wait`,
        ``,
        `# 4. 或单独等待回复（支持无限等待，服务端按每会话游标严格隔离）`,
        `chat-bridge wait --session "$SID" --timeout 0`,
      ].join("\n"),
    };
  }, [mcpUrl, serverUrl, activeToken, activeMachine]);

  const onCreateToken = async () => {
    const name = machineName.trim();
    if (!name || busy) return;
    setBusy(true);
    setErr("");
    try {
      const created = await harnessApi.createToken(name);
      setTokens((prev) => [created, ...prev]);
      setMachineName("");
      setFreshTokenId(created.id);
      setSelectedTokenId(created.id);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "生成令牌失败");
    } finally {
      setBusy(false);
    }
  };

  const onRevokeToken = async (tok: HarnessTokenView) => {
    const ok = await confirmDialog(
      `撤销机器「${tok.name}」的访问令牌？该机器上所有正在运行的 Harness 将立即失去连接权限（已有任务记录会保留直至清理）。`,
      { title: "撤销访问令牌", okText: "确认撤销", danger: true },
    );
    if (!ok) return;
    setBusy(true);
    setErr("");
    try {
      await harnessApi.deleteToken(tok.id);
      setTokens((prev) => prev.filter((x) => x.id !== tok.id));
      if (selectedTokenId === tok.id) setSelectedTokenId("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "撤销失败");
    } finally {
      setBusy(false);
    }
  };

  const onSelectCleanupDays = async (days: number) => {
    if (busy || settings.auto_cleanup_days === days) return;
    setBusy(true);
    setErr("");
    try {
      const next = await harnessApi.updateSettings(days);
      setSettings(next);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "更新自动清理策略失败");
    } finally {
      setBusy(false);
    }
  };

  const onCleanupNow = async () => {
    if (busy || settings.done_sessions === 0) return;
    setBusy(true);
    setErr("");
    setCleanupNotice("");
    try {
      const res = await harnessApi.cleanupSessions({ scope: "done" });
      setSettings((prev) => ({
        ...prev,
        done_sessions: Math.max(0, prev.done_sessions - res.deleted_count),
      }));
      if (res.deleted_ids.length > 0) {
        const rm = new Set(res.deleted_ids);
        setState((cur) => ({
          harnessSessions: cur.harnessSessions.filter((x) => !rm.has(x.id)),
          activeHarnessSessionId:
            cur.activeHarnessSessionId && rm.has(cur.activeHarnessSessionId)
              ? null
              : cur.activeHarnessSessionId,
        }));
      }
      setCleanupNotice(`已清理 ${res.deleted_count} 个已完成会话`);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "清理失败");
    } finally {
      setBusy(false);
    }
  };

  const onTabKeyDown = (idx: number, e: React.KeyboardEvent<HTMLButtonElement>) => {
    let nextIdx: number | null = null;
    if (e.key === "ArrowRight") nextIdx = (idx + 1) % GUIDE_TABS.length;
    else if (e.key === "ArrowLeft") nextIdx = (idx - 1 + GUIDE_TABS.length) % GUIDE_TABS.length;
    else if (e.key === "Home") nextIdx = 0;
    else if (e.key === "End") nextIdx = GUIDE_TABS.length - 1;
    if (nextIdx !== null) {
      e.preventDefault();
      setGuideTab(GUIDE_TABS[nextIdx].id);
      tabRefs.current[nextIdx]?.focus();
    }
  };

  return (
    <div className={cx("stack")} data-testid="harness-settings">
      {err && (
        <div className={cx("err-banner")} role="alert">
          {err}
        </div>
      )}

      {/* 1. Machine Access Tokens */}
      <section className={cx("card")}>
        <div className={cx("card-head")}>
          <div>
            <h3 className={cx("card-title")}>机器访问令牌</h3>
            <p className={cx("card-desc")}>
              无需创建持久机器人账号：给每台无人值守电脑发一把独立令牌，令牌名称自动作为任务列表里的「机器」标签。同一台电脑的多个并行 Harness 会话共用同一把令牌且互不串线。
            </p>
          </div>
        </div>

        <div className={cx("create-row")}>
          <input
            type="text"
            className={cx("text-input")}
            data-testid="harness-token-name-input"
            value={machineName}
            maxLength={64}
            onChange={(e) => setMachineName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Enter") void onCreateToken();
            }}
            placeholder="机器名称（如 gpu-box、mac-mini、home-pc）"
          />
          <button
            type="button"
            className={cx("primary-btn")}
            data-testid="harness-token-create-btn"
            disabled={busy || !machineName.trim()}
            onClick={() => void onCreateToken()}
          >
            <PlusIcon size={15} />
            <span>生成令牌</span>
          </button>
        </div>

        {loading ? (
          <div className={cx("token-meta")}>正在加载令牌…</div>
        ) : tokens.length === 0 ? (
          <div className={cx("token-meta")}>
            尚未生成任何机器令牌。先在上方输入电脑名称生成一把，即可复制下方 MCP / CLI 配置直接使用。
          </div>
        ) : (
          <div className={cx("token-list")}>
            {tokens.map((t) => (
              <div
                key={t.id}
                className={cx(`token-row${freshTokenId === t.id ? " token-row-fresh" : ""}`)}
                data-testid={`harness-token-row-${t.name}`}
              >
                <div className={cx("token-info")}>
                  <div className={cx("token-name-line")}>
                    <span className={cx("token-name")}>{t.name}</span>
                    <code className={cx("token-code")} title={t.token}>
                      {maskToken(t.token)}
                    </code>
                  </div>
                  <div className={cx("token-meta")}>
                    活跃任务 {t.active_sessions} · 等待回复 {t.waiting_sessions}
                    {t.last_used_at
                      ? ` · 最近使用 ${new Date(t.last_used_at).toLocaleString()}`
                      : " · 尚未使用"}
                  </div>
                </div>
                <div className={cx("token-actions")}>
                  <CopyTextButton
                    text={t.token}
                    label="复制令牌"
                    ariaLabel={`复制机器 ${t.name} 的访问令牌`}
                  />
                  <button
                    type="button"
                    className={cx("ghost-btn danger-btn")}
                    disabled={busy}
                    onClick={() => void onRevokeToken(t)}
                  >
                    <TrashIcon size={14} />
                    <span>撤销</span>
                  </button>
                </div>
              </div>
            ))}
          </div>
        )}
      </section>

      {/* 2. Auto-cleanup Policy */}
      <section className={cx("card")}>
        <div className={cx("card-head")}>
          <div>
            <h3 className={cx("card-title")}>已完成任务自动清理</h3>
            <p className={cx("card-desc")}>
              外部 Harness 会话默认按轻量临时任务管理；标记完成超过保留天数后自动连同附件一起清理，避免列表堆积。
            </p>
          </div>
        </div>
        <div className={cx("policy-row")}>
          <div className={cx("seg-group")} role="group" aria-label="已完成任务保留天数">
            {CLEANUP_OPTIONS.map((opt) => (
              <button
                key={opt.days}
                type="button"
                aria-pressed={settings.auto_cleanup_days === opt.days}
                className={cx(
                  `seg-btn${settings.auto_cleanup_days === opt.days ? " seg-btn-active" : ""}`,
                )}
                disabled={busy}
                onClick={() => void onSelectCleanupDays(opt.days)}
              >
                {opt.label}
              </button>
            ))}
          </div>
          <div style={{ display: "flex", alignItems: "center", gap: 8 }}>
            {cleanupNotice && <span className={cx("token-meta")}>{cleanupNotice}</span>}
            <button
              type="button"
              className={cx("ghost-btn")}
              disabled={busy || settings.done_sessions === 0}
              onClick={() => void onCleanupNow()}
            >
              <TrashIcon size={14} />
              <span>立即清理已完成 ({settings.done_sessions})</span>
            </button>
          </div>
        </div>
      </section>

      {/* 3. Quick-Connect Snippets */}
      <section className={cx("card")}>
        <div className={cx("card-head")}>
          <div>
            <h3 className={cx("card-title")}>快速接入（MCP / CLI）</h3>
            <p className={cx("card-desc")}>
              推荐先用零安装的远程 MCP；若需要上传本地文件或单次无限阻塞等待，可使用本地 <code>chat-bridge</code>。
            </p>
          </div>
          {tokens.length > 0 && (
            <select
              aria-label="选择填入示例配置的机器令牌"
              className={cx("snippet-select")}
              value={selectedTokenId || tokens[0].id}
              onChange={(e) => setSelectedTokenId(e.target.value)}
            >
              {tokens.map((t) => (
                <option key={t.id} value={t.id}>
                  填入令牌：{t.name}
                </option>
              ))}
            </select>
          )}
        </div>

        <div className={cx("tablist")} role="tablist" aria-label="Harness 接入方式">
          {GUIDE_TABS.map((t, idx) => {
            const selected = guideTab === t.id;
            return (
              <button
                key={t.id}
                ref={(el) => {
                  tabRefs.current[idx] = el;
                }}
                id={`${idPrefix}-tab-${t.id}`}
                type="button"
                role="tab"
                tabIndex={selected ? 0 : -1}
                aria-selected={selected}
                className={cx("tab-btn")}
                onClick={() => setGuideTab(t.id)}
                onKeyDown={(e) => onTabKeyDown(idx, e)}
              >
                {t.label}
              </button>
            );
          })}
        </div>

        {GUIDE_TABS.map((t) => {
          const active = guideTab === t.id;
          return (
            <div
              key={t.id}
              role="tabpanel"
              aria-labelledby={`${idPrefix}-tab-${t.id}`}
              hidden={!active}
            >
              <div className={cx("tab-panel-inner")}>
                <div className={cx("snippet-bar")}>
                  <span className={cx("token-meta")}>
                    {t.id === "remote_mcp"
                      ? "直接粘贴到支持 Streamable HTTP MCP 的 Harness 配置中（零安装）"
                      : t.id === "local_mcp"
                        ? "通过本机 chat-bridge stdio MCP 接入，支持本地 file_path 附件上传与无限等待"
                        : "在任意 Shell 脚本或无 MCP 工具的 Harness 中直接调用"}
                  </span>
                  <CopyTextButton
                    text={snippets[t.id]}
                    label="复制配置"
                    ariaLabel={`复制${t.label}配置`}
                    testId={`harness-copy-${t.id}`}
                  />
                </div>
                <pre className={cx("code-block")}>
                  <code>{snippets[t.id]}</code>
                </pre>
              </div>
            </div>
          );
        })}

        <div className={cx("tools-grid")}>
          <div className={cx("tool-card")}>
            <code>chat_create_session</code>
            <span>传入项目名称（project）与对话名称（name），可选 harness 名称与幂等 session_key，返回 session_id。</span>
          </div>
          <div className={cx("tool-card")}>
            <code>chat_send</code>
            <span>按 session_id 发送进度、提问或附件，可选一步附加等待超时或直接标记完成（status=&quot;done&quot;）。</span>
          </div>
          <div className={cx("tool-card")}>
            <code>chat_wait</code>
            <span>按每会话独立游标等待你的回复；支持同一机器多任务并发互不干扰，不漏接提前发出的回复。</span>
          </div>
        </div>
      </section>
    </div>
  );
}
