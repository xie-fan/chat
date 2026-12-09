import { useMemo, useRef, useState } from "react";
import type {
  IdentityProfileBinding,
  LocalAgent,
  ModelProfile,
  SubagentIdentity,
} from "../../types";
import { PlusIcon, TrashIcon } from "../icons";
import {
  emptyModelProfileDraft,
  ModelProfileForm,
  type ModelProfileDraft,
} from "./ModelProfileManager";
import { isPiPreset } from "./supervisorMeta";
import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";

const cx = bindStyles(styles);

const MAX_AUTO_FALLBACK_ATTEMPTS = 5;

export function reorderBindings(
  list: IdentityProfileBinding[],
  fromIdx: number,
  toIdx: number,
): IdentityProfileBinding[] {
  if (
    fromIdx === toIdx ||
    fromIdx < 0 ||
    toIdx < 0 ||
    fromIdx >= list.length ||
    toIdx >= list.length
  ) {
    return list;
  }
  const next = list.slice();
  const [moved] = next.splice(fromIdx, 1);
  next.splice(toIdx, 0, moved);
  return next;
}

export interface IdentityProfileBinderProps {
  agents: LocalAgent[];
  profiles: ModelProfile[];
  otherIdentities: SubagentIdentity[];
  bindings: IdentityProfileBinding[];
  hasCustomMcp: boolean;
  busy?: boolean;
  onChange: (next: IdentityProfileBinding[]) => void;
  onCreateInlineProfile: (draft: ModelProfileDraft) => Promise<ModelProfile>;
}

export default function IdentityProfileBinder({
  agents,
  profiles,
  otherIdentities,
  bindings,
  hasCustomMcp,
  busy = false,
  onChange,
  onCreateInlineProfile,
}: IdentityProfileBinderProps) {
  const [pickProfileId, setPickProfileId] = useState("");
  const [copyFromId, setCopyFromId] = useState("");
  const [showInlineCreate, setShowInlineCreate] = useState(false);
  const [inlineBusy, setInlineBusy] = useState(false);
  const [dragIdx, setDragIdx] = useState<number | null>(null);
  const [overIdx, setOverIdx] = useState<number | null>(null);
  const rowRefs = useRef<Array<HTMLLIElement | null>>([]);
  const activePointerIdRef = useRef<number | null>(null);
  const bindingsRef = useRef(bindings);
  bindingsRef.current = bindings;

  const profileMap = useMemo(
    () => new Map(profiles.map((p) => [p.id, p])),
    [profiles],
  );
  const agentMap = useMemo(
    () => new Map(agents.map((a) => [a.id, a])),
    [agents],
  );
  const boundIds = useMemo(
    () => new Set(bindings.map((b) => b.profile_id)),
    [bindings],
  );
  const availableProfiles = useMemo(
    () => profiles.filter((p) => !boundIds.has(p.id)),
    [profiles, boundIds],
  );
  const copyableIdentities = useMemo(
    () => otherIdentities.filter((it) => (it.profiles?.length ?? 0) > 0),
    [otherIdentities],
  );

  const nonMcpBoundNames = useMemo(() => {
    const names: string[] = [];
    for (const b of bindings) {
      const p = profileMap.get(b.profile_id);
      if (!p) continue;
      const ag = agentMap.get(p.agent_id);
      if (ag && (!ag.supports_mcp || isPiPreset(ag.preset, ag.cmd))) {
        names.push(p.name);
      }
    }
    return names;
  }, [bindings, profileMap, agentMap]);

  const effectivePickId =
    pickProfileId && availableProfiles.some((p) => p.id === pickProfileId)
      ? pickProfileId
      : availableProfiles[0]?.id ?? "";

  const handleAddExisting = () => {
    if (!effectivePickId || boundIds.has(effectivePickId)) return;
    onChange([...bindings, { profile_id: effectivePickId, preference: "" }]);
    setPickProfileId("");
  };

  const handleCopyFromIdentity = () => {
    const src = copyableIdentities.find((it) => it.id === copyFromId);
    if (!src || !src.profiles?.length) return;
    const valid = src.profiles
      .filter((b) => profileMap.has(b.profile_id))
      .map((b) => ({ profile_id: b.profile_id, preference: b.preference ?? "" }));
    if (valid.length > 0) {
      onChange(valid);
    }
    setCopyFromId("");
  };

  const handleInlineSave = async (draft: ModelProfileDraft) => {
    setInlineBusy(true);
    try {
      const created = await onCreateInlineProfile(draft);
      // 异步创建返回后从 ref 读取最新绑定列表，避免覆盖等待期间用户的增删/改序/偏好编辑。
      const latest = bindingsRef.current;
      if (!latest.some((b) => b.profile_id === created.id)) {
        const next = [...latest, { profile_id: created.id, preference: "" }];
        bindingsRef.current = next;
        onChange(next);
      }
      setShowInlineCreate(false);
    } finally {
      setInlineBusy(false);
    }
  };

  const findHoverIndex = (clientY: number, fallback: number): number => {
    for (let i = 0; i < bindings.length; i++) {
      const el = rowRefs.current[i];
      if (!el) continue;
      const rect = el.getBoundingClientRect();
      if (clientY < rect.top + rect.height / 2) return i;
    }
    return bindings.length > 0 ? bindings.length - 1 : fallback;
  };

  const handleGripPointerDown = (idx: number, e: React.PointerEvent<HTMLButtonElement>) => {
    if (e.button !== 0 && e.pointerType === "mouse") return;
    e.preventDefault();
    e.stopPropagation();
    activePointerIdRef.current = e.pointerId;
    setDragIdx(idx);
    setOverIdx(idx);
    try {
      e.currentTarget.setPointerCapture(e.pointerId);
    } catch {}
  };

  const handleGripPointerMove = (e: React.PointerEvent<HTMLButtonElement>) => {
    if (dragIdx === null || activePointerIdRef.current !== e.pointerId) return;
    setOverIdx(findHoverIndex(e.clientY, dragIdx));
  };

  const finishDrag = (e: React.PointerEvent<HTMLButtonElement>, commit: boolean) => {
    if (dragIdx === null || activePointerIdRef.current !== e.pointerId) return;
    try {
      if (e.currentTarget.hasPointerCapture(e.pointerId)) {
        e.currentTarget.releasePointerCapture(e.pointerId);
      }
    } catch {}
    if (commit && overIdx !== null && overIdx !== dragIdx) {
      onChange(reorderBindings(bindings, dragIdx, overIdx));
    }
    activePointerIdRef.current = null;
    setDragIdx(null);
    setOverIdx(null);
  };

  return (
    <div className={cx("sup-field sup-form-section")} data-testid="identity-profile-binder">
      <div className={cx("sup-binder-head")}>
        <span className={cx("sup-label-txt")}>绑定模型档位（按从上到下顺序主备回退）*</span>
        <div className={cx("sup-binder-tools")}>
          {copyableIdentities.length > 0 && (
            <div className={cx("row")} style={{ gap: 4 }}>
              <select
                className={cx("sup-copy-select")}
                aria-label="从已有子代理复制档位列表"
                value={copyFromId}
                onChange={(e) => setCopyFromId(e.target.value)}
              >
                <option value="">复制其他子代理…</option>
                {copyableIdentities.map((it) => (
                  <option key={it.id} value={it.id}>
                    {it.name} ({it.profiles?.length ?? 0} 档)
                  </option>
                ))}
              </select>
              {copyFromId && (
                <button
                  type="button"
                  className={cx("btn-ghost sup-mini-btn")}
                  data-testid="copy-identity-profiles-btn"
                  onClick={handleCopyFromIdentity}
                >
                  套用
                </button>
              )}
            </div>
          )}
          <button
            type="button"
            className={cx("btn-ghost sup-mini-btn")}
            data-testid="toggle-inline-profile-btn"
            disabled={busy || inlineBusy || agents.length === 0}
            onClick={() => setShowInlineCreate((v) => !v)}
          >
            <PlusIcon size={12} /> {showInlineCreate ? "收起新建" : "新建档位"}
          </button>
        </div>
      </div>

      <span className={cx("muted")} style={{ fontSize: 11.5 }}>
        拖动左侧手柄或点击 ↑/↓ 调整主备顺序。每条可写一句选用偏好（如「负责后端开发」「负责前端开发」），主管会实时查询并按任务类型自动挑选；未指定时按序灾备。
      </span>

      {bindings.length === 0 ? (
        <div className={cx("muted sup-empty-pad")} style={{ padding: "12px 10px" }}>
          请至少添加 1 个模型档位（可直接从下方选择，或点右上角「+ 新建档位」）。
        </div>
      ) : (
        <ul className={cx("sup-bind-list")} role="list">
          {bindings.map((b, idx) => {
            const prof = profileMap.get(b.profile_id);
            const ag = prof ? agentMap.get(prof.agent_id) : undefined;
            const isPi = ag ? !ag.supports_mcp || isPiPreset(ag.preset, ag.cmd) : false;
            const effectiveModel = prof?.model.trim() || ag?.default_model || "默认";
            const label = prof?.name ?? `已删除档位 (${b.profile_id.slice(0, 8)})`;
            const isDragging = dragIdx === idx;
            const isOver = dragIdx !== null && overIdx === idx && dragIdx !== idx;
            return (
              <li
                key={b.profile_id}
                ref={(el) => {
                  rowRefs.current[idx] = el;
                }}
                className={cx(`sup-bind-row${isDragging ? " is-dragging" : ""}${isOver ? " is-over" : ""}`)}
                data-testid={`bound-profile-row-${idx}`}
              >
                <div className={cx("sup-bind-top")}>
                  <button
                    type="button"
                    className={cx("sup-drag-handle")}
                    aria-label={`拖动排序 ${label}`}
                    title="按住上下拖动调整主备顺序"
                    onPointerDown={(e) => handleGripPointerDown(idx, e)}
                    onPointerMove={handleGripPointerMove}
                    onPointerUp={(e) => finishDrag(e, true)}
                    onPointerCancel={(e) => finishDrag(e, false)}
                  >
                    <svg width="10" height="14" viewBox="0 0 10 14" fill="currentColor" aria-hidden="true">
                      <circle cx="2.5" cy="2.5" r="1.2" />
                      <circle cx="7.5" cy="2.5" r="1.2" />
                      <circle cx="2.5" cy="7" r="1.2" />
                      <circle cx="7.5" cy="7" r="1.2" />
                      <circle cx="2.5" cy="11.5" r="1.2" />
                      <circle cx="7.5" cy="11.5" r="1.2" />
                    </svg>
                  </button>
                  <span
                    className={cx(`sup-rank-badge${idx === 0 ? " is-primary" : ""}`)}
                    data-testid={`bound-rank-${idx}`}
                  >
                    {idx === 0 ? "主" : `备${idx}`}
                  </span>
                  <div className={cx("sup-bind-meta")}>
                    <strong className={cx(!prof ? "is-missing" : undefined)}>{label}</strong>
                    {prof && (
                      <span className={cx("muted")} style={{ fontSize: 11.5 }}>
                        {ag ? ag.name : "Agent 缺失"} · {effectiveModel} ·{" "}
                        {prof.thinking_level || "默认"}
                      </span>
                    )}
                    {isPi && <span className={cx("acp-chip is-warn")}>不支持 MCP</span>}
                  </div>
                  <div className={cx("sup-bind-actions")}>
                    <button
                      type="button"
                      className={cx("icon-btn sup-order-btn")}
                      aria-label={`上移档位 ${label}`}
                      title="上移"
                      disabled={idx === 0}
                      onClick={() => onChange(reorderBindings(bindings, idx, idx - 1))}
                    >
                      ↑
                    </button>
                    <button
                      type="button"
                      className={cx("icon-btn sup-order-btn")}
                      aria-label={`下移档位 ${label}`}
                      title="下移"
                      disabled={idx === bindings.length - 1}
                      onClick={() => onChange(reorderBindings(bindings, idx, idx + 1))}
                    >
                      ↓
                    </button>
                    <button
                      type="button"
                      className={cx("icon-btn sup-order-btn")}
                      aria-label={`移除档位 ${label}`}
                      title="移除"
                      onClick={() =>
                        onChange(bindings.filter((x) => x.profile_id !== b.profile_id))
                      }
                    >
                      <TrashIcon size={13} />
                    </button>
                  </div>
                </div>
                <input
                  className={cx("sup-bind-pref")}
                  aria-label={`档位 ${label} 偏好描述`}
                  value={b.preference}
                  onChange={(e) => {
                    const val = e.target.value;
                    onChange(
                      bindings.map((x, i) => (i === idx ? { ...x, preference: val } : x)),
                    );
                  }}
                  placeholder="选用偏好（可选），如：负责后端开发 / 复杂重构 / 简单排查"
                />
              </li>
            );
          })}
        </ul>
      )}

      {bindings.length > MAX_AUTO_FALLBACK_ATTEMPTS && (
        <div className={cx("muted")} style={{ fontSize: 11.5 }}>
          注：单次派发最多自动回退前 {MAX_AUTO_FALLBACK_ATTEMPTS} 个候选档位（靠后的档位仍可通过偏好或点名优先使用）。
        </div>
      )}

      {availableProfiles.length > 0 && (
        <div className={cx("sup-inline-add")} style={{ marginTop: 4 }}>
          <select
            aria-label="选择要绑定的模型档位"
            value={effectivePickId}
            onChange={(e) => setPickProfileId(e.target.value)}
            style={{ flex: 1 }}
          >
            {availableProfiles.map((p) => {
              const ag = agentMap.get(p.agent_id);
              const modelLabel = p.model.trim() || ag?.default_model || "默认";
              return (
                <option key={p.id} value={p.id}>
                  {p.name} — {ag?.name ?? "Agent 缺失"} · {modelLabel} ·{" "}
                  {p.thinking_level || "默认"}
                </option>
              );
            })}
          </select>
          <button
            type="button"
            className={cx("btn-ghost sup-mini-btn")}
            data-testid="add-bound-profile-btn"
            onClick={handleAddExisting}
          >
            添加档位
          </button>
        </div>
      )}

      {showInlineCreate && (
        <ModelProfileForm
          agents={agents}
          initialDraft={emptyModelProfileDraft(agents[0]?.id ?? "")}
          busy={busy || inlineBusy}
          compact
          submitLabel="创建并绑定"
          onSave={handleInlineSave}
          onCancel={() => setShowInlineCreate(false)}
        />
      )}

      {nonMcpBoundNames.length > 0 && (
        <div className={cx("sup-offline-banner")} data-testid="pi-mcp-disabled-hint" role="status">
          已绑定不支持 MCP 的档位（<strong>{nonMcpBoundNames.join("、")}</strong>）。
          {hasCustomMcp
            ? "下方自定义 MCP 会完整保留，运行时若命中这些档位将自动跳过 MCP 注入并在日志中提示。"
            : "运行时若命中这些档位将自动跳过 MCP 工具注入。"}
        </div>
      )}
    </div>
  );
}
