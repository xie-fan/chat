import { useEffect, useId, useMemo, useState } from "react";
import type { LocalAgent, ModelProfile, SubagentIdentity } from "../../types";
import { PlusIcon, RefreshIcon, TrashIcon } from "../icons";
import {
  hasProbedThinking,
  isPiPreset,
  resolveAgentThinkingOptions,
} from "./supervisorMeta";
import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";

const cx = bindStyles(styles);

export interface ModelProfileDraft {
  id?: string;
  name: string;
  description: string;
  agent_id: string;
  model: string;
  thinking_level: string;
}

export function emptyModelProfileDraft(defaultAgentId = ""): ModelProfileDraft {
  return {
    name: "",
    description: "",
    agent_id: defaultAgentId,
    model: "",
    thinking_level: "high",
  };
}

export interface ModelProfileFormProps {
  agents: LocalAgent[];
  initialDraft: ModelProfileDraft;
  busy?: boolean;
  refIdentityNames?: string[];
  compact?: boolean;
  submitLabel?: string;
  probingAgentId?: string | null;
  probeError?: string;
  onProbeAgent?: (agent: LocalAgent, opts?: { manual?: boolean }) => Promise<void>;
  onSave: (draft: ModelProfileDraft, saveAsNew: boolean) => Promise<void>;
  onCancel: () => void;
}

export function ModelProfileForm({
  agents,
  initialDraft,
  busy = false,
  refIdentityNames = [],
  compact = false,
  submitLabel,
  probingAgentId = null,
  probeError = "",
  onProbeAgent,
  onSave,
  onCancel,
}: ModelProfileFormProps) {
  const rawId = useId();
  const idPrefix = rawId.replace(/[^a-zA-Z0-9_-]/g, "");
  const [draft, setDraft] = useState<ModelProfileDraft>(initialDraft);
  const [modelCustom, setModelCustom] = useState(false);
  const [thinkCustom, setThinkCustom] = useState(false);
  const [localErr, setLocalErr] = useState("");

  const chosenAgent = useMemo(
    () => agents.find((a) => a.id === draft.agent_id) ?? null,
    [agents, draft.agent_id],
  );
  const thinkingCatalog = useMemo(
    () => resolveAgentThinkingOptions(chosenAgent, draft.model),
    [chosenAgent, draft.model],
  );
  const thinkValues = useMemo(
    () => new Set(thinkingCatalog.options.map((o) => o.value)),
    [thinkingCatalog.options],
  );
  const modelOpts = chosenAgent?.model_options ?? [];
  const chosenIsPi = chosenAgent ? isPiPreset(chosenAgent.preset, chosenAgent.cmd) : false;
  const isProbingChosen = Boolean(chosenAgent && probingAgentId === chosenAgent.id);

  useEffect(() => {
    if (!chosenAgent || !onProbeAgent) return;
    if (hasProbedThinking(chosenAgent)) return;
    void onProbeAgent(chosenAgent, { manual: false });
  }, [chosenAgent, onProbeAgent]);

  const triggerSave = async (saveAsNew: boolean) => {
    const name = draft.name.trim();
    if (!name) {
      setLocalErr("请填写模型档位名称（如：Codex 深度）");
      return;
    }
    if (!draft.agent_id.trim()) {
      setLocalErr("请选择底层本机 Agent");
      return;
    }
    setLocalErr("");
    try {
      await onSave(
        {
          ...draft,
          id: saveAsNew ? undefined : draft.id,
          name,
          description: draft.description.trim(),
          model: draft.model.trim(),
          thinking_level: draft.thinking_level.trim(),
        },
        saveAsNew,
      );
    } catch (e) {
      setLocalErr(e instanceof Error ? e.message : "保存模型档位失败");
    }
  };

  const isEditingExisting = Boolean(draft.id);
  const sharedWarning = isEditingExisting && refIdentityNames.length > 0;

  return (
    <div
      className={cx(compact ? "sup-inline-profile-form" : "sup-fieldset")}
      data-testid={compact ? "inline-model-profile-form" : "model-profile-form"}
    >
      {sharedWarning && (
        <div className={cx("sup-offline-banner")} role="status" style={{ marginBottom: 8 }}>
          此档位正被 <strong>{refIdentityNames.length}</strong> 个子代理共用（
          {refIdentityNames.join("、")}），直接保存会同步生效；如需单独调整，请点「另存为新档位」。
        </div>
      )}
      {localErr && (
        <div className={cx("auth-err")} role="alert" style={{ marginBottom: 8 }}>
          {localErr}
        </div>
      )}
      <div className={cx("sup-form-grid")}>
        <div className={cx("sup-field")}>
          <label htmlFor={`${idPrefix}-pname`}>档位名称 *</label>
          <input
            id={`${idPrefix}-pname`}
            value={draft.name}
            onChange={(e) => setDraft({ ...draft, name: e.target.value })}
            placeholder="如：Codex 深度 / Antigravity"
          />
        </div>
        <div className={cx("sup-field")}>
          <label htmlFor={`${idPrefix}-pdesc`}>简介（可选）</label>
          <input
            id={`${idPrefix}-pdesc`}
            value={draft.description}
            onChange={(e) => setDraft({ ...draft, description: e.target.value })}
            placeholder="如：主力高推理档位"
          />
        </div>
      </div>
      <div className={cx("sup-profile-row-3")}>
        <div className={cx("sup-field")}>
          <label htmlFor={`${idPrefix}-pagent`}>底层 Agent (Harness) *</label>
          <select
            id={`${idPrefix}-pagent`}
            value={draft.agent_id}
            onChange={(e) => {
              const ag = agents.find((x) => x.id === e.target.value);
              setModelCustom(false);
              setDraft({
                ...draft,
                agent_id: e.target.value,
                model: ag?.default_model || "",
              });
            }}
          >
            <option value="">（请选择本机 Agent）</option>
            {agents.map((a) => (
              <option key={a.id} value={a.id}>
                {a.name} ({a.preset})
                {isPiPreset(a.preset, a.cmd) ? " · 不支持 MCP" : ""}
              </option>
            ))}
          </select>
        </div>
        <div className={cx("sup-field")}>
          <label htmlFor={`${idPrefix}-pmodel`}>模型</label>
          {modelOpts.length > 0 ? (
            <>
              <select
                id={`${idPrefix}-pmodel`}
                value={
                  modelCustom || (draft.model && !modelOpts.includes(draft.model))
                    ? "__custom__"
                    : draft.model
                }
                onChange={(e) => {
                  if (e.target.value === "__custom__") {
                    setModelCustom(true);
                  } else {
                    setModelCustom(false);
                    setDraft({ ...draft, model: e.target.value });
                  }
                }}
              >
                <option value="">
                  （跟随 Agent 默认
                  {chosenAgent?.default_model ? `：${chosenAgent.default_model}` : ""}）
                </option>
                {modelOpts.map((m) => (
                  <option key={m} value={m}>
                    {m}
                  </option>
                ))}
                <option value="__custom__">自定义模型…</option>
              </select>
              {(modelCustom || (draft.model && !modelOpts.includes(draft.model))) && (
                <input
                  aria-label="自定义档位模型"
                  value={draft.model}
                  onChange={(e) => setDraft({ ...draft, model: e.target.value })}
                  placeholder="输入模型 ID…"
                />
              )}
            </>
          ) : (
            <input
              id={`${idPrefix}-pmodel`}
              value={draft.model}
              onChange={(e) => setDraft({ ...draft, model: e.target.value })}
              placeholder={chosenAgent?.default_model || "留空则跟随 Agent 默认"}
            />
          )}
        </div>
        <div className={cx("sup-field")}>
          <label htmlFor={`${idPrefix}-pthink`}>思考强度</label>
          <div className={cx("row")} style={{ gap: 6 }}>
            <select
              id={`${idPrefix}-pthink`}
              style={{ flex: 1, minWidth: 0 }}
              aria-describedby={
                probeError || isProbingChosen || thinkingCatalog.probed || thinkingCatalog.probedEmpty
                  ? `${idPrefix}-pthink-hint`
                  : undefined
              }
              value={
                thinkCustom || (draft.thinking_level && !thinkValues.has(draft.thinking_level))
                  ? "__custom__"
                  : draft.thinking_level
              }
              onChange={(e) => {
                if (e.target.value === "__custom__") {
                  setThinkCustom(true);
                } else {
                  setThinkCustom(false);
                  setDraft({ ...draft, thinking_level: e.target.value });
                }
              }}
            >
              <option value="">
                {thinkingCatalog.unsupportedForModel
                  ? "（当前模型不支持思考）"
                  : `（跟随默认${thinkingCatalog.defaultThinking ? `：${thinkingCatalog.defaultThinking}` : ""}）`}
              </option>
              {thinkingCatalog.options.map((o) => (
                <option key={o.value} value={o.value}>
                  {o.label}
                </option>
              ))}
              <option value="__custom__">自定义…</option>
            </select>
            {chosenAgent && onProbeAgent && (
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                data-testid="probe-profile-thinking-btn"
                disabled={isProbingChosen}
                aria-label={isProbingChosen ? "探测中…" : "探测思考档位"}
                onClick={() => void onProbeAgent(chosenAgent, { manual: true })}
              >
                <RefreshIcon size={12} />
                {isProbingChosen ? "探测中…" : "探测"}
              </button>
            )}
          </div>
          {(thinkCustom || (draft.thinking_level && !thinkValues.has(draft.thinking_level))) && (
            <input
              aria-label="自定义档位思考强度"
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              value={draft.thinking_level}
              onChange={(e) => setDraft({ ...draft, thinking_level: e.target.value })}
              placeholder="输入自定义思考档位…"
            />
          )}
          {probeError ? (
            <div
              id={`${idPrefix}-pthink-hint`}
              className={cx("sup-field-err")}
              role="alert"
            >
              {probeError}
            </div>
          ) : isProbingChosen ? (
            <div id={`${idPrefix}-pthink-hint`} className={cx("sup-field-hint")}>
              正在探测 CLI 模型与思考档位…
            </div>
          ) : thinkingCatalog.unsupportedForModel ? (
            <div id={`${idPrefix}-pthink-hint`} className={cx("sup-field-hint")} role="status">
              已探测：当前模型未提供可调思考档位
            </div>
          ) : thinkingCatalog.probed ? (
            <div id={`${idPrefix}-pthink-hint`} className={cx("sup-field-hint")} role="status">
              已从 CLI 获取 {thinkingCatalog.options.length} 个真实思考档位
            </div>
          ) : thinkingCatalog.probedEmpty ? (
            <div id={`${idPrefix}-pthink-hint`} className={cx("sup-field-hint")}>
              该 CLI 未上报思考档位，已显示通用预设
            </div>
          ) : null}
        </div>
      </div>
      {chosenIsPi && (
        <div className={cx("muted")} style={{ fontSize: 11.5, marginTop: 6 }}>
          提示：Pi (RPC) 协议不支持 MCP 注入；子代理绑定此档位时不会清空自定义 MCP，运行时命中此档位会自动跳过 MCP。
        </div>
      )}
      <div className={cx("row between")} style={{ gap: 8, marginTop: 10, flexWrap: "wrap" }}>
        <div>
          {isEditingExisting && !compact && (
            <button
              type="button"
              className={cx("btn-ghost sup-mini-btn")}
              disabled={busy}
              data-testid="save-as-new-profile-btn"
              onClick={() => void triggerSave(true)}
            >
              另存为新档位
            </button>
          )}
        </div>
        <div className={cx("row")} style={{ gap: 6 }}>
          <button
            type="button"
            className={cx("btn-ghost sup-mini-btn")}
            disabled={busy}
            onClick={onCancel}
          >
            取消
          </button>
          <button
            type="button"
            className={cx("btn-primary sup-mini-btn")}
            disabled={busy}
            data-testid={compact ? "inline-save-profile-btn" : "save-model-profile-btn"}
            onClick={() => void triggerSave(false)}
          >
            {busy ? "保存中…" : submitLabel ?? (isEditingExisting ? "保存档位" : "创建档位")}
          </button>
        </div>
      </div>
    </div>
  );
}

export interface ModelProfileManagerProps {
  agents: LocalAgent[];
  profiles: ModelProfile[];
  identities: SubagentIdentity[];
  busy: boolean;
  probingAgentId?: string | null;
  probeError?: string;
  onProbeAgent?: (agent: LocalAgent, opts?: { manual?: boolean }) => Promise<void>;
  onSaveProfile: (draft: ModelProfileDraft, saveAsNew: boolean) => Promise<void>;
  onDeleteProfile: (profile: ModelProfile, refNames: string[]) => Promise<void>;
}

export default function ModelProfileManager({
  agents,
  profiles,
  identities,
  busy,
  probingAgentId = null,
  probeError = "",
  onProbeAgent,
  onSaveProfile,
  onDeleteProfile,
}: ModelProfileManagerProps) {
  const [editing, setEditing] = useState<ModelProfileDraft | null>(null);

  const refsByProfile = useMemo(() => {
    const map = new Map<string, string[]>();
    for (const ident of identities) {
      for (const b of ident.profiles ?? []) {
        const list = map.get(b.profile_id) ?? [];
        if (!list.includes(ident.name)) list.push(ident.name);
        map.set(b.profile_id, list);
      }
    }
    return map;
  }, [identities]);

  const handleSave = async (draft: ModelProfileDraft, saveAsNew: boolean) => {
    await onSaveProfile(draft, saveAsNew);
    setEditing(null);
  };

  return (
    <div className={cx("sup-form-stack")}>
      <div className={cx("row between")} style={{ gap: 8 }}>
        <span className={cx("muted")} style={{ fontSize: 12.5 }}>
          将 <strong>Agent (Harness) + 模型 + 思考强度</strong> 抽成可复用档位；多个子代理可共用同一档位，改一处全部生效。
        </span>
        {!editing && (
          <button
            type="button"
            className={cx("btn-primary sup-mini-btn")}
            data-testid="new-model-profile-btn"
            disabled={agents.length === 0}
            title={agents.length === 0 ? "请先在「我 → Agent 设置」添加本机 Agent" : undefined}
            onClick={() => setEditing(emptyModelProfileDraft(agents[0]?.id ?? ""))}
          >
            <PlusIcon size={13} /> 新建档位
          </button>
        )}
      </div>

      {agents.length === 0 && (
        <div className={cx("sup-offline-banner")} role="status">
          尚未配置任何本机 Agent。请先到「我 → Agent 设置」添加 Codex CLI / Antigravity / Claude Code 等执行器。
        </div>
      )}

      {editing ? (
        <ModelProfileForm
          key={editing.id ?? "__new__"}
          agents={agents}
          initialDraft={editing}
          busy={busy}
          probingAgentId={probingAgentId}
          probeError={probeError}
          onProbeAgent={onProbeAgent}
          refIdentityNames={editing.id ? refsByProfile.get(editing.id) ?? [] : []}
          onSave={handleSave}
          onCancel={() => setEditing(null)}
        />
      ) : profiles.length === 0 ? (
        <div className={cx("muted sup-empty-pad")}>
          还没有模型档位。点击「新建档位」创建例如「Codex 深度」「Antigravity 标准」，然后在「子代理」中按主备顺序挂载。
        </div>
      ) : (
        <ul className={cx("sup-task-list")} role="list">
          {profiles.map((prof) => {
            const ag = agents.find((a) => a.id === prof.agent_id);
            const refs = refsByProfile.get(prof.id) ?? [];
            const isPi = ag ? isPiPreset(ag.preset, ag.cmd) : false;
            const effectiveModel = prof.model.trim() || ag?.default_model || "";
            return (
              <li key={prof.id} className={cx("sup-brain-item")} data-testid={`profile-item-${prof.id}`}>
                <div className={cx("row between")} style={{ gap: 8 }}>
                  <div>
                    <strong>{prof.name}</strong>
                    {prof.description && (
                      <span className={cx("muted")} style={{ marginLeft: 8, fontSize: 12 }}>
                        {prof.description}
                      </span>
                    )}
                  </div>
                  <div className={cx("sup-card-actions")}>
                    <button
                      type="button"
                      className={cx("btn-ghost sup-mini-btn")}
                      onClick={() =>
                        setEditing({
                          id: prof.id,
                          name: prof.name,
                          description: prof.description,
                          agent_id: prof.agent_id,
                          model: prof.model,
                          thinking_level: prof.thinking_level,
                        })
                      }
                    >
                      编辑
                    </button>
                    <button
                      type="button"
                      className={cx("icon-btn")}
                      aria-label={`删除档位 ${prof.name}`}
                      title={
                        refs.length > 0
                          ? `正被 ${refs.join("、")} 引用，无法删除`
                          : `删除档位 ${prof.name}`
                      }
                      disabled={busy}
                      onClick={() => void onDeleteProfile(prof, refs)}
                    >
                      <TrashIcon size={13} />
                    </button>
                  </div>
                </div>
                <div className={cx("row")} style={{ gap: 6, marginTop: 6, flexWrap: "wrap" }}>
                  <span className={cx(`acp-chip${!ag ? " is-warn" : ""}`)}>
                    {ag ? `${ag.name} (${ag.preset})` : `Agent 缺失 (${prof.agent_id.slice(0, 8)})`}
                  </span>
                  <span className={cx("acp-chip")}>
                    {effectiveModel ? `模型: ${effectiveModel}` : "模型: 默认"}
                  </span>
                  <span className={cx("acp-chip")}>思考: {prof.thinking_level || "默认"}</span>
                  {isPi && <span className={cx("acp-chip is-warn")}>不支持 MCP</span>}
                  <span
                    className={cx(`acp-chip${refs.length > 0 ? " is-accent" : " is-muted"}`)}
                    title={refs.length > 0 ? `引用子代理：${refs.join("、")}` : "暂未被子代理引用"}
                  >
                    {refs.length > 0 ? `被 ${refs.length} 个子代理共用` : "未引用"}
                  </span>
                </div>
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
