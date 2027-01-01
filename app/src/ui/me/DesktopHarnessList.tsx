import { useMemo } from "react";
import { bindStyles } from "../../styles/cx";
import type {
  AntigravitySidecarStatus,
  HarnessHookStatus,
  HookUpgradeResult,
  PersonalAgentDefaultHarness,
  PersonalAgentHarnessId,
  PersonalAgentLocalSettingsView,
} from "../../types";
import { RefreshIcon } from "../icons";
import {
  DEFAULT_HARNESS_OPTIONS,
  describeHarnessAccess,
  HARNESS_META,
  HARNESS_ORDER,
  harnessShortLabel,
  HOOK_STATUS_LABELS,
  normalizeHarnessList,
  SIDECAR_STATUS_LABELS,
} from "./localHarnessMeta";
import styles from "./LocalHarnessSettings.module.css";

const cx = bindStyles(styles);

export interface DesktopHarnessListProps {
  paired: boolean;
  settings: PersonalAgentLocalSettingsView | null;
  hooks: HarnessHookStatus[] | null;
  hooksError: string;
  sidecar: AntigravitySidecarStatus | null;
  sidecarError: string;
  hookUpgrades: HookUpgradeResult[];
  enableLocalOnFirstHarness: boolean;
  onChangeEnableLocalOnFirstHarness: (checked: boolean) => void;
  busy: boolean;
  onToggleHarness: (id: PersonalAgentHarnessId, enabled: boolean) => void;
  onChangeDefaultHarness: (value: PersonalAgentDefaultHarness) => void;
  onRedetectAll: () => void;
  onInstallHook: (id: HarnessHookStatus["id"] | "all") => void;
  onUninstallHook: (id: HarnessHookStatus["id"]) => void;
  onInstallSidecar: () => void;
  onUninstallSidecar: () => void;
}

export default function DesktopHarnessList({
  paired,
  settings,
  hooks,
  hooksError,
  sidecar,
  sidecarError,
  hookUpgrades,
  enableLocalOnFirstHarness,
  onChangeEnableLocalOnFirstHarness,
  busy,
  onToggleHarness,
  onChangeDefaultHarness,
  onRedetectAll,
  onInstallHook,
  onUninstallHook,
  onInstallSidecar,
  onUninstallSidecar,
}: DesktopHarnessListProps) {
  const harnesses = useMemo(
    () => normalizeHarnessList(settings?.harnesses),
    [settings?.harnesses],
  );
  const hookById = useMemo(
    () => new Map((hooks ?? []).map((h) => [h.id, h])),
    [hooks],
  );

  const enabledCount = harnesses.filter((h) => h.enabled).length;
  const showFirstHarnessOptIn = Boolean(
    paired && settings && !settings.local_tools_explicitly_set && enabledCount === 0,
  );
  const canInstallAllHooks = Boolean(
    hooks?.some((h) => h.detected && (h.status === "not_installed" || h.status === "outdated")),
  );
  const upgradedHooks = hookUpgrades.filter((u) => u.action === "upgraded");
  const failedUpgrades = hookUpgrades.filter((u) => u.action === "error");

  return (
    <section className={cx("lh-card")} data-testid="desktop-harness-list">
      <div className={cx("lh-card-head")}>
        <div className={cx("lh-card-head-main")}>
          <h3 className={cx("lh-card-title")}>Harness 独立接入与 Hook</h3>
          <p className={cx("lh-card-sub")}>
            按探测结果如实展示各入口能力；开启时若检测到旧版 Chat 托管 Hook 会自动升级，防止子进程结束前抢跑重复回报。
          </p>
        </div>
        <div className={cx("lh-card-actions")}>
          <span className={cx("lh-pill lh-num")}>
            已启用 {enabledCount} / {HARNESS_ORDER.length}
          </span>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={busy}
            onClick={onRedetectAll}
          >
            <RefreshIcon size={14} />
            <span>重新检测</span>
          </button>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={busy || !canInstallAllHooks}
            onClick={() => onInstallHook("all")}
          >
            一键配置 Hook
          </button>
        </div>
      </div>

      {showFirstHarnessOptIn && (
        <div className={cx("lh-subbox")} data-testid="first-harness-local-optin">
          <label className={cx("lh-check-line")}>
            <input
              type="checkbox"
              checked={enableLocalOnFirstHarness}
              disabled={busy}
              onChange={(e) => onChangeEnableLocalOnFirstHarness(e.target.checked)}
            />
            <span>
              首次接入 Harness 时同时开启「允许个人 Agent 控制本机」（可取消；之后记住您的手动选择）
            </span>
          </label>
        </div>
      )}

      {upgradedHooks.length > 0 && (
        <div className={cx("lh-banner lh-banner-ok")} role="status" data-testid="hook-upgrade-ok">
          <span className={cx("lh-banner-text")}>
            已自动升级旧版 Chat 托管 Hook：
            {upgradedHooks.map((u) => harnessShortLabel(u.harness)).join("、")}
          </span>
        </div>
      )}

      {failedUpgrades.map((u) => (
        <div
          key={`upgrade-err-${u.harness}`}
          className={cx("lh-banner lh-banner-err")}
          role="alert"
          data-testid={`hook-upgrade-err-${u.harness}`}
        >
          <span className={cx("lh-banner-text")}>
            {harnessShortLabel(u.harness)} 旧版 Hook 自动升级失败：
            {u.error || "请检查配置文件权限或自定义内容后重试"}
          </span>
          <button
            type="button"
            className={cx("lh-btn-sm")}
            disabled={busy}
            onClick={() => onInstallHook(u.harness as HarnessHookStatus["id"])}
          >
            重试升级
          </button>
        </div>
      ))}

      {hooksError && (
        <div className={cx("lh-banner lh-banner-err")} role="alert">
          <span className={cx("lh-banner-text")}>Hook 检测异常：{hooksError}</span>
          <button type="button" className={cx("lh-btn-sm")} disabled={busy} onClick={onRedetectAll}>
            重试
          </button>
        </div>
      )}

      <div className={cx("lh-divider-list")}>
        {HARNESS_ORDER.map((id: PersonalAgentHarnessId) => {
          const item = harnesses.find((h) => h.id === id);
          const hook = hookById.get(id) ?? null;
          const agSidecar = id === "antigravity" ? sidecar ?? settings?.capabilities?.antigravity_sidecar ?? null : null;
          const summary = describeHarnessAccess(id, item, agSidecar, hook);
          const pillTone =
            summary.statusTone === "ok"
              ? " lh-pill-ok"
              : summary.statusTone === "warn"
                ? " lh-pill-warn"
                : summary.statusTone === "err"
                  ? " lh-pill-err"
                  : "";
          const hookInstalled = hook?.status === "installed";
          const hookOutdated = hook?.status === "outdated";
          const hookFailed = hook?.status === "error";
          const hookActionLabel = hookFailed ? "重试 Hook" : hookOutdated ? "升级 Hook" : "安装 Hook";
          const showHookInstall = Boolean(
            hook && (hookFailed || hookOutdated || (hook.detected && !hookInstalled)),
          );
          const showHookUninstall = Boolean(hook && (hookInstalled || hookOutdated));

          return (
            <div key={id} className={cx("lh-row")} data-testid={`harness-row-${id}`}>
              <div className={cx("lh-row-main")}>
                <div className={cx("lh-row-title")}>
                  <span>{HARNESS_META[id].label}</span>
                  <span className={cx(`lh-pill${pillTone}`)}>{summary.statusLabel}</span>
                  {item?.version && <span className={cx("lh-tag lh-tag-mono")}>{item.version}</span>}
                </div>

                {summary.chips.length > 0 && (
                  <div className={cx("lh-tags")}>
                    {summary.chips.map((chip) => (
                      <span key={chip} className={cx("lh-tag")}>
                        {chip}
                      </span>
                    ))}
                  </div>
                )}

                {summary.unavailableReason && (
                  <div className={cx("lh-muted")} role="status">
                    {summary.unavailableReason}
                  </div>
                )}

                {/* Antigravity Sidecar 安装与运行状态 */}
                {id === "antigravity" && (
                  <div className={cx("lh-subbox")} data-testid="antigravity-sidecar-box">
                    <div className={cx("lh-proj-head")}>
                      <div className={cx("lh-tags")}>
                        <span
                          className={cx(
                            `lh-pill${
                              sidecar?.supports_continue
                                ? " lh-pill-ok"
                                : sidecar?.install_status === "error"
                                  ? " lh-pill-err"
                                  : " lh-pill-warn"
                            }`,
                          )}
                        >
                          {sidecar
                            ? SIDECAR_STATUS_LABELS[sidecar.install_status] ?? sidecar.install_status
                            : "Sidecar 待检测"}
                        </span>
                        {sidecar && (
                          <>
                            <span className={cx("lh-tag")}>
                              {sidecar.bridge_running ? "桥接运行中" : "桥接未运行"}
                            </span>
                            <span className={cx("lh-tag")}>
                              {sidecar.connected ? "已连接" : "未连接"}
                            </span>
                            <span className={cx("lh-tag")}>
                              {sidecar.agentapi_available ? "agentapi 可用" : "agentapi 不可用"}
                            </span>
                          </>
                        )}
                      </div>
                      <div className={cx("lh-row-ctrl")}>
                        {(!sidecar || sidecar.install_status !== "installed") && (
                          <button
                            type="button"
                            className={cx("lh-btn-sm")}
                            disabled={busy}
                            onClick={onInstallSidecar}
                          >
                            {sidecar?.install_status === "outdated"
                              ? "更新 Sidecar"
                              : sidecar?.install_status === "error"
                                ? "重试安装 Sidecar"
                                : "安装 Sidecar"}
                          </button>
                        )}
                        {sidecar &&
                          (sidecar.install_status === "installed" ||
                            sidecar.install_status === "outdated") && (
                            <button
                              type="button"
                              className={cx("lh-btn-sm lh-btn-danger")}
                              disabled={busy}
                              onClick={onUninstallSidecar}
                            >
                              卸载 Sidecar
                            </button>
                          )}
                      </div>
                    </div>
                    {sidecarError && (
                      <div className={cx("lh-muted")} role="alert">
                        {sidecarError}
                      </div>
                    )}
                    {sidecar?.note && <div className={cx("lh-muted")}>{sidecar.note}</div>}
                    {sidecar?.agentapi_error && (
                      <div className={cx("lh-muted")}>
                        agentapi 状态：{sidecar.agentapi_error}
                      </div>
                    )}
                    {!sidecar?.note?.includes("新建") && (
                      <div className={cx("lh-muted")}>
                        实际限制：仅支持接续 Antigravity 桌面已有会话，新建到已有项目暂未获支持。
                      </div>
                    )}
                  </div>
                )}

                {/* Chat 托管 Hook 状态与操作 */}
                {hook && (
                  <div className={cx("lh-subbox")}>
                    <div className={cx("lh-proj-head")}>
                      <div className={cx("lh-tags")}>
                        <span
                          className={cx(
                            `lh-pill${
                              hookInstalled
                                ? " lh-pill-ok"
                                : hookOutdated
                                  ? " lh-pill-warn"
                                  : hookFailed
                                    ? " lh-pill-err"
                                    : ""
                            }`,
                          )}
                        >
                          {!hook.detected && hook.status === "not_installed"
                            ? "未检测到配置目录"
                            : HOOK_STATUS_LABELS[hook.status]}
                        </span>
                        <span className={cx("lh-tag lh-tag-mono")}>
                          {hook.events.join(" · ")}
                        </span>
                      </div>
                      <div className={cx("lh-row-ctrl")}>
                        {showHookInstall && (
                          <button
                            type="button"
                            className={cx("lh-btn-sm")}
                            aria-label={`${hookActionLabel} ${HARNESS_META[id].shortLabel}`}
                            disabled={busy}
                            onClick={() => onInstallHook(id)}
                          >
                            {hookActionLabel}
                          </button>
                        )}
                        {showHookUninstall && (
                          <button
                            type="button"
                            className={cx("lh-btn-sm lh-btn-danger")}
                            aria-label={`卸载 Hook ${HARNESS_META[id].shortLabel}`}
                            disabled={busy}
                            onClick={() => onUninstallHook(id)}
                          >
                            卸载 Hook
                          </button>
                        )}
                      </div>
                    </div>
                    <div className={cx("lh-mono")} title={hook.config_path}>
                      {hook.config_path}
                    </div>
                    {hook.note && (
                      <div className={cx("lh-muted")} role={hookFailed ? "alert" : undefined}>
                        {hook.note}
                      </div>
                    )}
                  </div>
                )}
              </div>

              <div className={cx("lh-row-ctrl")}>
                <input
                  type="checkbox"
                  role="switch"
                  className={cx("lh-switch")}
                  aria-label={`启用 ${HARNESS_META[id].label}`}
                  checked={Boolean(item?.enabled)}
                  disabled={busy || !paired || !settings}
                  onChange={(e) => onToggleHarness(id, e.target.checked)}
                />
              </div>
            </div>
          );
        })}
      </div>

      {paired && settings && (
        <div className={cx("lh-foot-row")}>
          <label className={cx("lh-label")} htmlFor="lh-machine-default-harness">
            机器默认调度策略
          </label>
          <select
            id="lh-machine-default-harness"
            className={cx("lh-select")}
            style={{ width: "auto" }}
            value={settings.default_harness}
            disabled={busy}
            onChange={(e) =>
              onChangeDefaultHarness(e.target.value as PersonalAgentDefaultHarness)
            }
          >
            {DEFAULT_HARNESS_OPTIONS.map((opt) => (
              <option key={opt.value} value={opt.value}>
                {opt.label}
              </option>
            ))}
          </select>
        </div>
      )}
    </section>
  );
}
