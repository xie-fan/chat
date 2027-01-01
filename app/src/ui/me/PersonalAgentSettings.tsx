import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ApiError, getServer, personalAgentApi, session } from "../../api";
import {
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setState,
  useAppSelector,
} from "../../store";
import { bindStyles } from "../../styles/cx";
import type {
  PersonalAgentDefaultHarness,
  PersonalAgentView,
  UpdatePersonalAgentReq,
  UserModelView,
} from "../../types";
import {
  applyPersonalAgentView,
  openPersonalAgentDm,
  refreshPersonalAgent,
} from "../../ws";
import { ChatBubbleIcon } from "../icons";
import { AvatarUploader } from "./AvatarSetting";
import styles from "./PersonalAgentSettings.module.css";

const cx = bindStyles(styles);

const MAX_NAME_CHARS = 50;
const MAX_PERSONA_CHARS = 8000;

export const DEFAULT_HARNESS_CHOICES: ReadonlyArray<{
  value: PersonalAgentDefaultHarness;
  label: string;
}> = [
  { value: "auto", label: "智能调度（默认）" },
  { value: "antigravity", label: "Antigravity" },
  { value: "codex", label: "Codex" },
  { value: "pi", label: "Pi" },
  { value: "deepseek", label: "DeepSeek Harness" },
  { value: "claude", label: "Claude Code" },
];

export type PersonalAgentField =
  | "display_name"
  | "persona"
  | "default_harness"
  | "primary_model_id"
  | "summary"
  | "stt_model_id";

const FIELD_LABELS: Record<PersonalAgentField, string> = {
  display_name: "显示名",
  persona: "性格与协作风格",
  default_harness: "全局默认 Harness",
  primary_model_id: "主模型",
  summary: "摘要与压缩模型",
  stt_model_id: "语音转写模型",
};

export interface PersonalAgentDraft {
  displayName: string;
  persona: string;
  defaultHarness: PersonalAgentDefaultHarness;
  primaryModelId: string;
  summaryFollowPrimary: boolean;
  summaryModelId: string;
  sttModelId: string;
}

function normalizeHarness(raw: string | undefined): PersonalAgentDefaultHarness {
  const found = DEFAULT_HARNESS_CHOICES.find((x) => x.value === raw);
  return found ? found.value : "auto";
}

export function draftFromPersonalAgent(view: PersonalAgentView | null): PersonalAgentDraft {
  return {
    displayName: view?.display_name ?? "个人 Agent",
    persona: view?.persona ?? "",
    defaultHarness: normalizeHarness(view?.default_harness),
    primaryModelId: view?.primary_model_id ?? "",
    summaryFollowPrimary: view ? view.summary_follows_primary : true,
    summaryModelId: view?.summary_model_id ?? "",
    sttModelId: view?.stt_model_id ?? "",
  };
}

/**
 * 仅输出用户实际修改且与当前服务端视图不同的字段；
 * 区分未提交（undefined，不进入 JSON）与显式清除（null），防止旧表单覆盖其他设备修改。
 */
export function buildPersonalAgentPatch(
  draft: PersonalAgentDraft,
  serverView: PersonalAgentView,
  dirty: ReadonlySet<PersonalAgentField>,
): UpdatePersonalAgentReq {
  const patch: UpdatePersonalAgentReq = {};
  if (dirty.has("display_name")) {
    const trimmed = draft.displayName.trim();
    if (trimmed !== serverView.display_name) patch.display_name = trimmed;
  }
  if (dirty.has("persona")) {
    const trimmed = draft.persona.trim();
    if (trimmed !== serverView.persona) patch.persona = trimmed;
  }
  if (dirty.has("default_harness")) {
    if (draft.defaultHarness !== serverView.default_harness) {
      patch.default_harness = draft.defaultHarness;
    }
  }
  if (dirty.has("primary_model_id")) {
    const nextPrimary = draft.primaryModelId || null;
    if (nextPrimary !== serverView.primary_model_id) {
      patch.primary_model_id = nextPrimary;
    }
  }
  if (dirty.has("summary")) {
    if (draft.summaryFollowPrimary) {
      if (!serverView.summary_follows_primary || serverView.summary_model_id !== null) {
        patch.summary_follow_primary = true;
        patch.summary_model_id = null;
      }
    } else {
      const nextSummary = draft.summaryModelId || null;
      if (
        serverView.summary_follows_primary ||
        nextSummary !== serverView.summary_model_id
      ) {
        patch.summary_follow_primary = false;
        if (nextSummary !== null) patch.summary_model_id = nextSummary;
      }
    }
  }
  if (dirty.has("stt_model_id")) {
    const nextStt = draft.sttModelId || null;
    if (nextStt !== serverView.stt_model_id) {
      patch.stt_model_id = nextStt;
    }
  }
  return patch;
}

function fieldChangedBetween(
  a: PersonalAgentView,
  b: PersonalAgentView,
  field: PersonalAgentField,
): boolean {
  switch (field) {
    case "display_name":
      return a.display_name !== b.display_name;
    case "persona":
      return a.persona !== b.persona;
    case "default_harness":
      return a.default_harness !== b.default_harness;
    case "primary_model_id":
      return a.primary_model_id !== b.primary_model_id;
    case "summary":
      return (
        a.summary_follows_primary !== b.summary_follows_primary ||
        a.summary_model_id !== b.summary_model_id
      );
    case "stt_model_id":
      return a.stt_model_id !== b.stt_model_id;
  }
}

function formatCapabilities(m: UserModelView): string[] {
  const tags: string[] = [];
  if (m.capabilities.vision) tags.push("图文");
  if (m.capabilities.tools) tags.push("工具");
  if (m.capabilities.streaming) tags.push("流式");
  if (m.capabilities.thinking) tags.push("思考");
  if (m.capabilities.audio_input) tags.push("音频");
  return tags;
}

function fmtTokens(n: number): string {
  return n > 0 ? n.toLocaleString() : "不限";
}

function formatSaveError(e: unknown): { message: string; refreshModels: boolean; refreshView: boolean } {
  if (e instanceof ApiError) {
    if (e.code === "model_not_authorized" || e.status === 403) {
      return {
        message: "所选模型未授权或已被管理员撤销，已为你刷新可用模型列表，请重新选择。",
        refreshModels: true,
        refreshView: false,
      };
    }
    if (e.code === "model_disabled") {
      return {
        message: "所选模型或供应商已被停用，已刷新可用模型列表，请改选其他模型。",
        refreshModels: true,
        refreshView: false,
      };
    }
    if (e.status === 409) {
      return {
        message: "配置与其他设备的修改发生冲突，请核对最新配置后重试。",
        refreshModels: true,
        refreshView: true,
      };
    }
    if (e.status === 0 || e.status === 503) {
      return {
        message: "当前离线或服务器暂不可达，未保存的配置已保留，恢复连接后可重试。",
        refreshModels: false,
        refreshView: false,
      };
    }
    return { message: e.message || "保存失败", refreshModels: false, refreshView: false };
  }
  return {
    message: e instanceof Error ? e.message : "保存失败，请稍后重试",
    refreshModels: false,
    refreshView: false,
  };
}

// 合并 StrictMode 二次挂载时的同账号模型列表拉取，避免重复请求。
let modelsInflight: { key: string; promise: Promise<UserModelView[]> } | null = null;

function fetchAuthorizedModelsDedup(key: string, force = false): Promise<UserModelView[]> {
  if (!force && modelsInflight && modelsInflight.key === key) {
    return modelsInflight.promise;
  }
  const promise = personalAgentApi.models().finally(() => {
    if (modelsInflight?.promise === promise) modelsInflight = null;
  });
  modelsInflight = { key, promise };
  return promise;
}

/** 仅供测试清理模块级单飞缓存。 */
export function resetPersonalAgentModelsCacheForTest() {
  modelsInflight = null;
}

export default function PersonalAgentSettings() {
  const me = useAppSelector((s) => s.me);
  const wsReady = useAppSelector((s) => s.wsReady);
  const status = useAppSelector((s) => s.personalAgentStatus);
  const storeError = useAppSelector((s) => s.personalAgentError);
  const revision = useAppSelector((s) => s.personalAgentRevision);
  const accountKey = personalAgentAccountKeyOf(getServer(), me?.id);
  const view = useAppSelector((s) => selectPersonalAgent(s, accountKey));

  const [draft, setDraft] = useState<PersonalAgentDraft>(() => draftFromPersonalAgent(view));
  const [dirtyFields, setDirtyFields] = useState<Set<PersonalAgentField>>(() => new Set());
  const [conflictFields, setConflictFields] = useState<PersonalAgentField[]>([]);
  const draftRef = useRef<PersonalAgentDraft>(draft);
  const dirtyRef = useRef<Set<PersonalAgentField>>(dirtyFields);
  draftRef.current = draft;
  dirtyRef.current = dirtyFields;
  const prevViewRef = useRef<PersonalAgentView | null>(view);
  const prevAccountRef = useRef<string | null>(accountKey);

  const [models, setModels] = useState<UserModelView[]>([]);
  const [modelsLoaded, setModelsLoaded] = useState(false);
  const [modelsLoading, setModelsLoading] = useState(false);
  const [modelsErr, setModelsErr] = useState("");
  const modelsReqRef = useRef(0);

  const [toggleBusy, setToggleBusy] = useState(false);
  const [saveBusy, setSaveBusy] = useState(false);
  const [feedback, setFeedback] = useState<{ kind: "ok" | "err"; text: string } | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // 账号切换：立即清空草稿、冲突和模型缓存，防止串号。
  useEffect(() => {
    if (prevAccountRef.current === accountKey) return;
    prevAccountRef.current = accountKey;
    prevViewRef.current = view;
    setDraft(draftFromPersonalAgent(view));
    setDirtyFields(new Set());
    setConflictFields([]);
    setModels([]);
    setModelsLoaded(false);
    setModelsErr("");
    setFeedback(null);
  }, [accountKey, view]);

  // 初次进入且状态为空闲时拉取一次个人 Agent 状态（内部单飞合并 StrictMode 二次挂载）。
  useEffect(() => {
    if (!accountKey || status !== "idle") return;
    void refreshPersonalAgent();
  }, [accountKey, status]);

  const isReady = status === "ready";

  const loadModels = useCallback(
    async (force = false) => {
      if (!accountKey || !isReady) return;
      const sess = session();
      const reqId = ++modelsReqRef.current;
      setModelsLoading(true);
      setModelsErr("");
      try {
        const list = await fetchAuthorizedModelsDedup(`${sess}|${accountKey}|${revision}`, force);
        if (!mountedRef.current || sess !== session() || reqId !== modelsReqRef.current) return;
        setModels(list);
        setModelsLoaded(true);
      } catch (e) {
        if (!mountedRef.current || sess !== session() || reqId !== modelsReqRef.current) return;
        if (e instanceof ApiError && e.status === 404) {
          setModels([]);
          setModelsLoaded(false);
          return;
        }
        setModelsErr(e instanceof Error ? e.message : "加载已授权模型失败");
      } finally {
        if (mountedRef.current && reqId === modelsReqRef.current) setModelsLoading(false);
      }
    },
    [accountKey, revision, isReady],
  );

  // 个人 Agent 就绪后拉取一次获准模型列表；WS invalidate('personal_agent') 推进 revision 时刷新。
  useEffect(() => {
    if (!accountKey || !isReady) return;
    void loadModels(revision > 0);
  }, [accountKey, isReady, revision, loadModels]);

  // 收到其他设备/窗口更新时：未编辑字段自动同步，正在编辑且发生同字段修改时给出冲突提示而不丢失输入。
  useEffect(() => {
    const prev = prevViewRef.current;
    prevViewRef.current = view;
    if (!view) {
      if (prev) {
        setDraft(draftFromPersonalAgent(null));
        setDirtyFields(new Set());
        setConflictFields([]);
      }
      return;
    }
    if (!prev) {
      setDraft(draftFromPersonalAgent(view));
      setDirtyFields(new Set());
      setConflictFields([]);
      return;
    }
    const dirty = dirtyRef.current;
    const nextRemote = draftFromPersonalAgent(view);
    setDraft((cur) => ({
      displayName: dirty.has("display_name") ? cur.displayName : nextRemote.displayName,
      persona: dirty.has("persona") ? cur.persona : nextRemote.persona,
      defaultHarness: dirty.has("default_harness") ? cur.defaultHarness : nextRemote.defaultHarness,
      primaryModelId: dirty.has("primary_model_id") ? cur.primaryModelId : nextRemote.primaryModelId,
      summaryFollowPrimary: dirty.has("summary")
        ? cur.summaryFollowPrimary
        : nextRemote.summaryFollowPrimary,
      summaryModelId: dirty.has("summary") ? cur.summaryModelId : nextRemote.summaryModelId,
      sttModelId: dirty.has("stt_model_id") ? cur.sttModelId : nextRemote.sttModelId,
    }));
    const conflicts: PersonalAgentField[] = [];
    for (const f of dirty) {
      if (fieldChangedBetween(prev, view, f)) conflicts.push(f);
    }
    if (conflicts.length > 0) {
      setConflictFields((existing) => [...new Set([...existing, ...conflicts])]);
    }
  }, [view]);

  const markDirty = (field: PersonalAgentField) => {
    setDirtyFields((prev) => {
      if (prev.has(field)) return prev;
      const next = new Set(prev);
      next.add(field);
      return next;
    });
    setFeedback(null);
  };

  const resetToLatest = () => {
    setDraft(draftFromPersonalAgent(view));
    setDirtyFields(new Set());
    setConflictFields([]);
    setFeedback(null);
  };

  const llmModels = useMemo(() => models.filter((m) => m.model_kind === "llm"), [models]);
  const sttModels = useMemo(() => models.filter((m) => m.model_kind === "stt"), [models]);

  const selectedPrimary = llmModels.find((m) => m.id === draft.primaryModelId) ?? null;
  const selectedSummary = llmModels.find((m) => m.id === draft.summaryModelId) ?? null;
  const selectedStt = sttModels.find((m) => m.id === draft.sttModelId) ?? null;

  const primaryInvalid = Boolean(
    modelsLoaded && draft.primaryModelId && !selectedPrimary,
  );
  const summaryInvalid = Boolean(
    modelsLoaded && !draft.summaryFollowPrimary && draft.summaryModelId && !selectedSummary,
  );
  const sttInvalid = Boolean(modelsLoaded && draft.sttModelId && !selectedStt);

  const provisioned = Boolean(view?.agent_user_id);
  const enabled = Boolean(view?.enabled);

  const pendingPatch = useMemo(
    () => (view && provisioned ? buildPersonalAgentPatch(draft, view, dirtyFields) : {}),
    [draft, view, provisioned, dirtyFields],
  );
  const hasChanges = Object.keys(pendingPatch).length > 0;

  const validationError = useMemo(() => {
    if (!provisioned) return "";
    if (dirtyFields.has("display_name")) {
      const len = [...draft.displayName.trim()].length;
      if (len === 0 || len > MAX_NAME_CHARS) return "显示名需为 1-50 个字符";
    }
    if (dirtyFields.has("persona") && [...draft.persona.trim()].length > MAX_PERSONA_CHARS) {
      return `性格描述不能超过 ${MAX_PERSONA_CHARS} 字`;
    }
    if (dirtyFields.has("primary_model_id") && draft.primaryModelId && primaryInvalid) {
      return "所选主模型不可用，请改选已授权的对话模型或清除选择";
    }
    if (dirtyFields.has("summary") && !draft.summaryFollowPrimary) {
      if (!draft.summaryModelId) return "单独指定摘要模型时请选择一个已授权的对话模型";
      if (summaryInvalid) return "所选摘要模型不可用，请切回跟随主模型或改选已授权模型";
    }
    if (dirtyFields.has("stt_model_id") && draft.sttModelId && sttInvalid) {
      return "所选语音转写模型不可用，请改选已授权模型或选择不启用";
    }
    return "";
  }, [provisioned, dirtyFields, draft, primaryInvalid, summaryInvalid, sttInvalid]);

  const onToggleEnabled = async () => {
    if (toggleBusy || status === "unsupported" || status === "loading") return;
    const sess = session();
    const nextEnabled = !enabled;
    setToggleBusy(true);
    setFeedback(null);
    try {
      const updated = await personalAgentApi.update({ enabled: nextEnabled });
      if (!mountedRef.current || sess !== session()) return;
      applyPersonalAgentView(updated);
      setFeedback({
        kind: "ok",
        text: nextEnabled
          ? provisioned
            ? "个人 Agent 已重新启用，并复用原有私聊。"
            : "个人 Agent 已启用，已为你创建唯一私聊。"
          : "个人 Agent 已停用，重新启用时将保留历史私聊与配置。",
      });
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      const errInfo = formatSaveError(e);
      setFeedback({ kind: "err", text: errInfo.message });
    } finally {
      if (mountedRef.current) setToggleBusy(false);
    }
  };

  const onSave = async () => {
    if (!view || !provisioned || saveBusy || !hasChanges || validationError) return;
    const sess = session();
    const submitted = { ...pendingPatch };
    const submittedDraft = { ...draft };
    setSaveBusy(true);
    setFeedback(null);
    try {
      const updated = await personalAgentApi.update(submitted);
      if (!mountedRef.current || sess !== session()) return;
      // 同步 ref，避免随后的 store effect 把本次自己提交的结果当成“其他设备冲突”。
      prevViewRef.current = updated;
      applyPersonalAgentView(updated);
      const latestDraft = draftRef.current;
      setDirtyFields((curDirty) => {
        const next = new Set(curDirty);
        if (submitted.display_name !== undefined && latestDraft.displayName === submittedDraft.displayName) {
          next.delete("display_name");
        }
        if (submitted.persona !== undefined && latestDraft.persona === submittedDraft.persona) {
          next.delete("persona");
        }
        if (
          submitted.default_harness !== undefined &&
          latestDraft.defaultHarness === submittedDraft.defaultHarness
        ) {
          next.delete("default_harness");
        }
        if (
          "primary_model_id" in submitted &&
          latestDraft.primaryModelId === submittedDraft.primaryModelId
        ) {
          next.delete("primary_model_id");
        }
        if (
          ("summary_follow_primary" in submitted || "summary_model_id" in submitted) &&
          latestDraft.summaryFollowPrimary === submittedDraft.summaryFollowPrimary &&
          latestDraft.summaryModelId === submittedDraft.summaryModelId
        ) {
          next.delete("summary");
        }
        if ("stt_model_id" in submitted && latestDraft.sttModelId === submittedDraft.sttModelId) {
          next.delete("stt_model_id");
        }
        return next;
      });
      setConflictFields([]);
      setFeedback({ kind: "ok", text: "个人配置已保存，已同步到其他设备。" });
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      const errInfo = formatSaveError(e);
      setFeedback({ kind: "err", text: errInfo.message });
      if (errInfo.refreshModels) void loadModels(true);
      if (errInfo.refreshView) void refreshPersonalAgent({ force: true });
    } finally {
      if (mountedRef.current) setSaveBusy(false);
    }
  };

  if (status === "unsupported") {
    return (
      <div className={cx("pa-wrap")} data-testid="personal-agent-unsupported">
        <section className={cx("pa-card")}>
          <div className={cx("pa-card-head")}>
            <h3 className={cx("pa-card-title")}>当前服务器暂不支持个人 Agent</h3>
            <p className={cx("pa-card-sub")}>
              所连服务端尚未启用个人 Agent 接口，升级服务端后即可跨设备同步身份、私聊与模型配置。现有内置 Agent、本机 MCP 与历史消息不受影响。
            </p>
          </div>
          <div>
            <button
              type="button"
              onClick={() => void refreshPersonalAgent({ force: true, retryUnsupported: true })}
            >
              重新检测
            </button>
          </div>
        </section>
      </div>
    );
  }

  if (status === "error" && !view) {
    return (
      <div className={cx("pa-wrap")} data-testid="personal-agent-error">
        <section className={cx("pa-card")}>
          <div className={cx("pa-banner pa-banner-err")} role="alert">
            <span className={cx("pa-banner-text")}>{storeError || "加载个人 Agent 状态失败"}</span>
            <button type="button" onClick={() => void refreshPersonalAgent({ force: true })}>
              重试
            </button>
          </div>
        </section>
      </div>
    );
  }

  const personaLen = [...draft.persona].length;
  const statusText =
    status === "loading" && !view
      ? "正在同步状态…"
      : enabled
        ? "已启用 · 跨设备同步"
        : provisioned
          ? "已停用 · 重开复用原私聊"
          : "未启用 · 首次启用创建唯一私聊";

  return (
    <div className={cx("pa-wrap")} data-testid="personal-agent-settings">
      <header className={cx("pa-top")}>
        <div className={cx("pa-top-info")}>
          <div className={cx(`pa-status${enabled ? " pa-status-on" : !wsReady ? " pa-status-warn" : ""}`)}>
            <span className={cx("pa-status-dot")} aria-hidden="true" />
            <span>{statusText}</span>
          </div>
          {!wsReady && (
            <span className={cx("pa-chip")} data-testid="pa-offline-badge">
              离线
            </span>
          )}
        </div>
        <div className={cx("pa-top-actions")}>
          {enabled && view?.dm_id && (
            <button
              type="button"
              className={cx("pa-btn-open")}
              data-testid="pa-open-dm"
              onClick={() => openPersonalAgentDm(view.dm_id)}
            >
              <ChatBubbleIcon />
              <span>打开私聊</span>
            </button>
          )}
          <label className={cx("pa-toggle-label")}>
            {toggleBusy && <span>切换中…</span>}
            <input
              type="checkbox"
              role="switch"
              aria-label="启用个人 Agent"
              className={cx("pa-switch")}
              checked={enabled}
              disabled={toggleBusy || (status === "loading" && !view)}
              onChange={() => void onToggleEnabled()}
            />
          </label>
        </div>
      </header>

      {!wsReady && (
        <div className={cx("pa-banner pa-banner-warn")} role="status">
          <span className={cx("pa-banner-text")}>
            当前与服务器断开连接，保存或切换开关可能失败；恢复连接后会自动同步最新配置。
          </span>
        </div>
      )}

      {conflictFields.length > 0 && (
        <div className={cx("pa-banner pa-banner-warn")} role="alert" data-testid="pa-conflict-banner">
          <span className={cx("pa-banner-text")}>
            其他设备刚刚修改了：{conflictFields.map((f) => FIELD_LABELS[f]).join("、")}。继续保存将覆盖对方修改，或点击加载最新配置放弃本地草稿。
          </span>
          <button type="button" onClick={resetToLatest}>
            加载最新配置
          </button>
        </div>
      )}

      {/* 卡片 1：身份与性格 */}
      <section className={cx("pa-card")}>
        <div className={cx("pa-card-head")}>
          <h3 className={cx("pa-card-title")}>身份与性格</h3>
        </div>

        <div className={cx("pa-identity-grid")}>
          <div className={cx("pa-avatar-col")}>
            <AvatarUploader
              userId={view?.agent_user_id}
              name={draft.displayName || view?.display_name || "个人 Agent"}
              avatarVersion={view?.avatar_version}
              hasAvatar={view?.has_avatar}
              disabled={!provisioned || toggleBusy || saveBusy}
              disabledHint={!provisioned ? "启用后可设头像" : undefined}
              changeLabel="更换头像"
              onUpload={async (blob) => {
                const updated = await personalAgentApi.uploadAvatar(blob);
                prevViewRef.current = updated;
                applyPersonalAgentView(updated);
              }}
              onRemove={async () => {
                const updated = await personalAgentApi.removeAvatar();
                prevViewRef.current = updated;
                applyPersonalAgentView(updated);
              }}
            />
          </div>

          <div className={cx("pa-field pa-area-name")}>
            <label className={cx("pa-label")} htmlFor="pa-display-name">
              显示名
            </label>
            <input
              id="pa-display-name"
              type="text"
              className={cx("pa-input")}
              maxLength={MAX_NAME_CHARS}
              value={draft.displayName}
              disabled={!provisioned || saveBusy}
              placeholder="例如：个人 Agent"
              onChange={(e) => {
                setDraft((d) => ({ ...d, displayName: e.target.value }));
                markDirty("display_name");
              }}
            />
          </div>

          <div className={cx("pa-field pa-area-harness")}>
            <label className={cx("pa-label")} htmlFor="pa-default-harness">
              全局默认 Harness
            </label>
            <select
              id="pa-default-harness"
              className={cx("pa-select")}
              value={draft.defaultHarness}
              disabled={!provisioned || saveBusy}
              onChange={(e) => {
                setDraft((d) => ({
                  ...d,
                  defaultHarness: normalizeHarness(e.target.value),
                }));
                markDirty("default_harness");
              }}
            >
              {DEFAULT_HARNESS_CHOICES.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
          </div>

          <div className={cx("pa-field pa-area-persona")}>
            <div className={cx("pa-field-head")}>
              <label className={cx("pa-label")} htmlFor="pa-persona">
                性格与协作风格
              </label>
              <span className={cx("pa-counter")}>
                {personaLen} / {MAX_PERSONA_CHARS}
              </span>
            </div>
            <textarea
              id="pa-persona"
              className={cx("pa-textarea")}
              rows={3}
              maxLength={MAX_PERSONA_CHARS}
              value={draft.persona}
              disabled={!provisioned || saveBusy}
              placeholder="描述回复风格、汇报粒度与协作约束（可选，最多 8000 字）"
              onChange={(e) => {
                setDraft((d) => ({ ...d, persona: e.target.value }));
                markDirty("persona");
              }}
            />
          </div>
        </div>
      </section>

      {/* 卡片 2：模型选择 */}
      <section className={cx("pa-card")}>
        <div className={cx("pa-card-head")}>
          <h3 className={cx("pa-card-title")}>模型选择</h3>
          <p className={cx("pa-card-sub")}>
            经 Chat 服务端中转调用已授权模型；外部 Harness 沿用各自额度。
          </p>
        </div>

        {modelsErr && (
          <div className={cx("pa-banner pa-banner-err")} role="alert">
            <span className={cx("pa-banner-text")}>{modelsErr}</span>
            <button type="button" disabled={modelsLoading} onClick={() => void loadModels(true)}>
              {modelsLoading ? "刷新中…" : "重试"}
            </button>
          </div>
        )}

        {modelsLoaded && llmModels.length === 0 && !modelsErr && (
          <div className={cx("pa-banner pa-banner-warn")} role="status" data-testid="pa-no-llm">
            <span className={cx("pa-banner-text")}>
              当前账号暂无已授权的对话模型，请联系管理员在「管理 → 模型与权限」为您分配模型。
            </span>
            {me?.role === "admin" && (
              <button type="button" onClick={() => setState({ tab: "admin" })}>
                前往管理
              </button>
            )}
          </div>
        )}

        <div className={cx("pa-model-list")}>
          {/* 主模型 */}
          <div className={cx("pa-model-row")}>
            <div className={cx("pa-model-top")}>
              <div className={cx("pa-model-label-col")}>
                <div className={cx("pa-model-title-line")}>
                  <label className={cx("pa-label")} htmlFor="pa-primary-model">
                    主模型
                  </label>
                  {selectedPrimary && (
                    <span className={cx("pa-chips")}>
                      {formatCapabilities(selectedPrimary).map((tag) => (
                        <span key={tag} className={cx("pa-chip pa-chip-accent")}>
                          {tag}
                        </span>
                      ))}
                    </span>
                  )}
                </div>
                {selectedPrimary && (
                  <div className={cx("pa-model-meta")}>
                    <span className={cx("pa-mono")}>
                      {selectedPrimary.provider_name} · {selectedPrimary.model_id}
                    </span>
                    <span>
                      上下文 {fmtTokens(selectedPrimary.context_limit)} · 输出{" "}
                      {fmtTokens(selectedPrimary.max_output_tokens)}
                    </span>
                  </div>
                )}
              </div>

              <select
                id="pa-primary-model"
                className={cx("pa-select")}
                value={draft.primaryModelId}
                disabled={!provisioned || saveBusy}
                onChange={(e) => {
                  setDraft((d) => ({ ...d, primaryModelId: e.target.value }));
                  markDirty("primary_model_id");
                }}
              >
                <option value="">未选择（清除主模型）</option>
                {primaryInvalid && (
                  <option value={draft.primaryModelId} disabled>
                    当前已选模型不可用（未授权或已停用）
                  </option>
                )}
                {llmModels.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.display_name} · {m.provider_name}
                  </option>
                ))}
              </select>
            </div>
            {primaryInvalid && (
              <div className={cx("pa-banner pa-banner-warn")} role="alert" data-testid="pa-primary-revoked">
                <span className={cx("pa-banner-text")}>
                  当前已选主模型已失效（未授权、已被撤销或已停用），请改选其他已授权对话模型或清除选择。
                </span>
              </div>
            )}
          </div>

          {/* 摘要与压缩模型 */}
          <div className={cx("pa-model-row")}>
            <div className={cx("pa-model-top")}>
              <div className={cx("pa-model-label-col")}>
                <span className={cx("pa-label")}>摘要与压缩模型</span>
                {!draft.summaryFollowPrimary && (
                  selectedSummary ? (
                    <span className={cx("pa-mono")}>
                      {selectedSummary.provider_name} · {selectedSummary.model_id}
                    </span>
                  ) : (
                    <span className={cx("pa-hint")}>请从已授权对话模型中指定。</span>
                  )
                )}
              </div>

              <div className={cx("pa-summary-ctrl")}>
                <div className={cx("pa-radios")} role="radiogroup" aria-label="摘要与压缩模型模式">
                  <label className={cx("pa-radio")}>
                    <input
                      type="radio"
                      name="pa-summary-mode"
                      checked={draft.summaryFollowPrimary}
                      disabled={!provisioned || saveBusy}
                      onChange={() => {
                        setDraft((d) => ({ ...d, summaryFollowPrimary: true }));
                        markDirty("summary");
                      }}
                    />
                    <span>跟随主模型（默认）</span>
                  </label>
                  <label className={cx("pa-radio")}>
                    <input
                      type="radio"
                      name="pa-summary-mode"
                      checked={!draft.summaryFollowPrimary}
                      disabled={!provisioned || saveBusy}
                      onChange={() => {
                        setDraft((d) => ({
                          ...d,
                          summaryFollowPrimary: false,
                          summaryModelId:
                            d.summaryModelId ||
                            (selectedPrimary ? selectedPrimary.id : llmModels[0]?.id ?? ""),
                        }));
                        markDirty("summary");
                      }}
                    />
                    <span>单独指定模型</span>
                  </label>
                </div>

                {!draft.summaryFollowPrimary && (
                  <select
                    aria-label="选择摘要与压缩模型"
                    className={cx("pa-select")}
                    value={draft.summaryModelId}
                    disabled={!provisioned || saveBusy}
                    onChange={(e) => {
                      setDraft((d) => ({ ...d, summaryModelId: e.target.value }));
                      markDirty("summary");
                    }}
                  >
                    <option value="">请选择对话模型</option>
                    {summaryInvalid && (
                      <option value={draft.summaryModelId} disabled>
                        当前指定模型不可用（未授权或已停用）
                      </option>
                    )}
                    {llmModels.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.display_name} · {m.provider_name}
                      </option>
                    ))}
                  </select>
                )}
              </div>
            </div>
            {summaryInvalid && (
              <div className={cx("pa-banner pa-banner-warn")} role="alert" data-testid="pa-summary-revoked">
                <span className={cx("pa-banner-text")}>
                  当前指定的摘要模型已失效，请切回「跟随主模型」或改选其他已授权对话模型。
                </span>
              </div>
            )}
          </div>

          {/* 语音转写（STT） */}
          <div className={cx("pa-model-row")}>
            <div className={cx("pa-model-top")}>
              <div className={cx("pa-model-label-col")}>
                <label className={cx("pa-label")} htmlFor="pa-stt-model">
                  语音转写（STT，可选）
                </label>
                {selectedStt ? (
                  <span className={cx("pa-mono")}>
                    {selectedStt.provider_name} · {selectedStt.model_id}
                  </span>
                ) : modelsLoaded && sttModels.length === 0 ? (
                  <span className={cx("pa-hint")}>暂无已授权的语音转写模型。</span>
                ) : null}
              </div>

              <select
                id="pa-stt-model"
                className={cx("pa-select")}
                value={draft.sttModelId}
                disabled={!provisioned || saveBusy}
                onChange={(e) => {
                  setDraft((d) => ({ ...d, sttModelId: e.target.value }));
                  markDirty("stt_model_id");
                }}
              >
                <option value="">不启用语音转写（可选）</option>
                {sttInvalid && (
                  <option value={draft.sttModelId} disabled>
                    当前转写模型不可用（未授权或已停用）
                  </option>
                )}
                {sttModels.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.display_name} · {m.provider_name}
                  </option>
                ))}
              </select>
            </div>
            {sttInvalid && (
              <div className={cx("pa-banner pa-banner-warn")} role="alert" data-testid="pa-stt-revoked">
                <span className={cx("pa-banner-text")}>
                  当前语音转写模型已失效，请改选其他已授权转写模型或选择不启用。
                </span>
              </div>
            )}
          </div>
        </div>

        <div className={cx("pa-footer")}>
          <div className={cx("pa-footer-msg")}>
            {!provisioned ? (
              <span className={cx("muted")}>请先开启上方「启用个人 Agent」开关，再编辑并保存配置。</span>
            ) : validationError ? (
              <span className={cx("auth-err")} role="alert">
                {validationError}
              </span>
            ) : feedback ? (
              <span
                className={cx(feedback.kind === "ok" ? "ok-hint" : "auth-err")}
                role={feedback.kind === "err" ? "alert" : "status"}
              >
                {feedback.text}
              </span>
            ) : null}
          </div>
          <div className={cx("pa-footer-actions")}>
            {hasChanges && (
              <button type="button" disabled={saveBusy} onClick={resetToLatest}>
                撤销修改
              </button>
            )}
            <button
              type="button"
              className={cx("primary")}
              data-testid="pa-save-btn"
              disabled={!provisioned || !hasChanges || saveBusy || Boolean(validationError)}
              onClick={() => void onSave()}
            >
              {saveBusy ? "保存中…" : "保存个人配置"}
            </button>
          </div>
        </div>
      </section>
    </div>
  );
}
