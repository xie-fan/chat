import { useCallback, useEffect, useId, useMemo, useRef, useState } from "react";
import { admin, ApiError, session } from "../../api";
import { useAppSelector } from "../../store";
import { bindStyles } from "../../styles/cx";
import type {
  AdminModelView,
  AdminProviderView,
  AdminUserView,
  CreateModelReq,
  CreateProviderReq,
  ModelCapabilities,
  ModelKind,
  ModelProtocol,
  UpdateModelReq,
  UpdateProviderReq,
} from "../../types";
import Avatar from "../Avatar";
import { confirmDialog } from "../Modal";
import ModalDialog from "../ModalDialog";
import { adminPersonalAgentApi } from "./personalAgentAdminApi";
import styles from "./AdminModelsPanel.module.css";

const cx = bindStyles(styles);

const USER_PAGE = 50;

const PROTOCOLS: ReadonlyArray<{ value: ModelProtocol; label: string }> = [
  { value: "openai_chat", label: "OpenAI Chat" },
  { value: "openai_responses", label: "OpenAI Responses" },
  { value: "gemini", label: "Google Gemini" },
  { value: "openai_stt", label: "OpenAI STT" },
];

const PROTOCOL_LABEL: Record<string, string> = Object.fromEntries(
  PROTOCOLS.map((p) => [p.value, p.label]),
);

const CAPABILITY_ITEMS: ReadonlyArray<{ key: keyof ModelCapabilities; label: string }> = [
  { key: "vision", label: "图文" },
  { key: "tools", label: "工具" },
  { key: "streaming", label: "流式" },
  { key: "thinking", label: "思考" },
  { key: "audio_input", label: "音频" },
];

const FORBIDDEN_EXTRA_KEYS = new Set(["api_key", "apikey", "secret", "token", "authorization"]);

function defaultCaps(kind: ModelKind): ModelCapabilities {
  return kind === "stt"
    ? { vision: false, tools: false, streaming: false, thinking: false, audio_input: true }
    : { vision: false, tools: true, streaming: true, thinking: false, audio_input: false };
}

function compatibleModelProtocols(
  providerProtocol: string,
  modelKind: ModelKind,
): ModelProtocol[] {
  if (providerProtocol === "gemini") return ["gemini"];
  return modelKind === "stt" ? ["openai_stt"] : ["openai_chat", "openai_responses"];
}

function protocolLabel(p: string): string {
  return PROTOCOL_LABEL[p] ?? p;
}

function formatAdminError(e: unknown, fallback: string): string {
  if (e instanceof ApiError) {
    if (e.message === "cannot switch provider protocol family while models exist") {
      return "该供应商下已有模型，无法跨协议族切换，请先删除其下模型后再改协议。";
    }
    if (e.message === "model already exists for this provider and protocol") {
      return "该供应商与协议下已存在相同的模型标识。";
    }
    if (e.message === "model grants can only be assigned to human users") {
      return "仅普通用户账号可分配模型权限（机器人或个人 Agent 账号不支持授权）。";
    }
    return e.message || fallback;
  }
  return e instanceof Error ? e.message : fallback;
}

function isUnsupportedErr(e: unknown): boolean {
  return (
    e instanceof ApiError &&
    e.status === 404 &&
    (e.code === "unknown_api" || e.hasErrorField === false)
  );
}

function parseExtraConfig(raw: string): { ok: true; value: Record<string, unknown> } | { ok: false; error: string } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: true, value: {} };
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return { ok: false, error: "扩展配置必须是合法 JSON 对象" };
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    return { ok: false, error: "扩展配置必须是 JSON 对象（例如 {}）" };
  }
  for (const key of Object.keys(parsed as Record<string, unknown>)) {
    if (FORBIDDEN_EXTRA_KEYS.has(key.toLowerCase())) {
      return { ok: false, error: `扩展配置中不能包含密钥字段 "${key}"` };
    }
  }
  return { ok: true, value: parsed as Record<string, unknown> };
}

function ProviderModal({
  initial,
  onClose,
  onSaved,
}: {
  initial: AdminProviderView | null;
  onClose: () => void;
  onSaved: (saved: AdminProviderView, isNew: boolean) => void;
}) {
  const titleId = useId();
  const [name, setName] = useState(initial?.name ?? "");
  const [protocol, setProtocol] = useState<ModelProtocol>(
    (initial?.protocol as ModelProtocol) || "openai_chat",
  );
  const [baseUrl, setBaseUrl] = useState(initial?.base_url ?? "");
  // API Key 仅用于输入覆盖，绝不回填明文或写入任何本地存储。
  const [apiKey, setApiKey] = useState("");
  const [clearApiKey, setClearApiKey] = useState(false);
  const [enabled, setEnabled] = useState(initial?.enabled ?? true);
  const [extraText, setExtraText] = useState(() =>
    initial?.extra_config && Object.keys(initial.extra_config).length > 0
      ? JSON.stringify(initial.extra_config, null, 2)
      : "",
  );
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      setApiKey("");
    };
  }, []);

  const closeClean = () => {
    if (busy) return;
    setApiKey("");
    setClearApiKey(false);
    onClose();
  };

  const onSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const cleanName = name.trim();
    if (!cleanName || [...cleanName].length > 80) {
      setErr("供应商名称需为 1-80 个字符");
      return;
    }
    const extra = parseExtraConfig(extraText);
    if (!extra.ok) {
      setErr(extra.error);
      return;
    }
    const sess = session();
    setBusy(true);
    setErr("");
    try {
      const cleanKey = apiKey.trim();
      let saved: AdminProviderView;
      if (initial) {
        const body: UpdateProviderReq = {
          name: cleanName,
          protocol,
          base_url: baseUrl.trim(),
          enabled,
          extra_config: extra.value,
        };
        if (clearApiKey) {
          body.clear_api_key = true;
        } else if (cleanKey) {
          body.api_key = cleanKey;
        }
        saved = await adminPersonalAgentApi.updateProvider(initial.id, body);
      } else {
        const body: CreateProviderReq = {
          name: cleanName,
          protocol,
          base_url: baseUrl.trim(),
          enabled,
          extra_config: extra.value,
          ...(cleanKey ? { api_key: cleanKey } : {}),
        };
        saved = await adminPersonalAgentApi.createProvider(body);
      }
      setApiKey("");
      setClearApiKey(false);
      if (!mountedRef.current || sess !== session()) return;
      onSaved(saved, !initial);
    } catch (ex) {
      if (!mountedRef.current || sess !== session()) return;
      setErr(formatAdminError(ex, "保存供应商失败"));
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <ModalDialog labelledBy={titleId} onClose={closeClean} data-testid="admin-provider-modal">
      <div className={cx("am-modal")}>
        <div className={cx("am-modal-head")}>
          <h3 id={titleId}>{initial ? "编辑供应商" : "添加供应商"}</h3>
          <button type="button" disabled={busy} onClick={closeClean}>
            关闭
          </button>
        </div>
        <form className={cx("am-form")} onSubmit={(e) => void onSubmit(e)}>
          <div className={cx("am-form-grid")}>
            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-prov-name">
                供应商名称
              </label>
              <input
                id="am-prov-name"
                type="text"
                maxLength={80}
                value={name}
                disabled={busy}
                placeholder="例如：OpenAI 兼容网关"
                onChange={(e) => setName(e.target.value)}
              />
            </div>

            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-prov-protocol">
                服务端协议
              </label>
              <select
                id="am-prov-protocol"
                value={protocol}
                disabled={busy}
                onChange={(e) => setProtocol(e.target.value as ModelProtocol)}
              >
                {PROTOCOLS.map((p) => (
                  <option key={p.value} value={p.value}>
                    {p.label}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className={cx("am-field")}>
            <label className={cx("am-field-label")} htmlFor="am-prov-url">
              接口地址（Base URL，可选）
            </label>
            <input
              id="am-prov-url"
              type="url"
              maxLength={512}
              value={baseUrl}
              disabled={busy}
              placeholder="留空使用官方默认地址，或填写 https://..."
              onChange={(e) => setBaseUrl(e.target.value)}
            />
          </div>

          <div className={cx("am-field")}>
            <label className={cx("am-field-label")} htmlFor="am-prov-key">
              API 密钥
            </label>
            <input
              id="am-prov-key"
              type="password"
              autoComplete="new-password"
              spellCheck={false}
              value={apiKey}
              disabled={busy || clearApiKey}
              placeholder={
                initial?.has_api_key
                  ? "已配置密钥，留空保持不变；输入新密钥将覆盖"
                  : "输入 API 密钥（仅服务端加密保存）"
              }
              onChange={(e) => {
                setApiKey(e.target.value);
                if (e.target.value) setClearApiKey(false);
              }}
            />
            {initial?.has_api_key && (
              <label className={cx("am-check-inline")}>
                <input
                  type="checkbox"
                  checked={clearApiKey}
                  disabled={busy}
                  onChange={(e) => {
                    const checked = e.target.checked;
                    setClearApiKey(checked);
                    if (checked) setApiKey("");
                  }}
                />
                <span>清除已保存的 API 密钥</span>
              </label>
            )}
          </div>

          <div className={cx("am-field")}>
            <label className={cx("am-field-label")} htmlFor="am-prov-extra">
              扩展配置（JSON 对象，可选，禁止放密钥）
            </label>
            <textarea
              id="am-prov-extra"
              value={extraText}
              disabled={busy}
              placeholder='例如：{"thinking_style": "standard"}'
              onChange={(e) => setExtraText(e.target.value)}
            />
          </div>

          <label className={cx("am-check-inline")}>
            <input
              type="checkbox"
              checked={enabled}
              disabled={busy}
              onChange={(e) => setEnabled(e.target.checked)}
            />
            <span>启用该供应商</span>
          </label>

          {err && (
            <div className={cx("am-banner am-banner-err")} role="alert">
              {err}
            </div>
          )}

          <div className={cx("am-modal-actions")}>
            <button type="button" disabled={busy} onClick={closeClean}>
              取消
            </button>
            <button type="submit" className={cx("primary")} disabled={busy}>
              {busy ? "保存中…" : initial ? "保存供应商" : "创建供应商"}
            </button>
          </div>
        </form>
      </div>
    </ModalDialog>
  );
}

function ModelModal({
  initial,
  providers,
  onClose,
  onSaved,
}: {
  initial: AdminModelView | null;
  providers: AdminProviderView[];
  onClose: () => void;
  onSaved: (saved: AdminModelView, isNew: boolean) => void;
}) {
  const titleId = useId();
  const initialProvider = initial
    ? providers.find((p) => p.id === initial.provider_id) ?? null
    : providers[0] ?? null;

  const [providerId, setProviderId] = useState(initial?.provider_id ?? providers[0]?.id ?? "");
  const [modelId, setModelId] = useState(initial?.model_id ?? "");
  const [displayName, setDisplayName] = useState(initial?.display_name ?? "");
  const [modelKind, setModelKind] = useState<ModelKind>(initial?.model_kind ?? "llm");

  const activeProviderProtocol = useMemo(() => {
    if (initial) return initial.provider_protocol;
    return providers.find((p) => p.id === providerId)?.protocol ?? initialProvider?.protocol ?? "openai_chat";
  }, [initial, providers, providerId, initialProvider]);

  const allowedProtocols = useMemo(
    () => compatibleModelProtocols(activeProviderProtocol, modelKind),
    [activeProviderProtocol, modelKind],
  );

  const [protocol, setProtocol] = useState<ModelProtocol>(() => {
    if (initial && allowedProtocols.includes(initial.protocol as ModelProtocol)) {
      return initial.protocol as ModelProtocol;
    }
    return allowedProtocols[0] ?? "openai_chat";
  });

  const [caps, setCaps] = useState<ModelCapabilities>(() =>
    initial ? { ...initial.capabilities } : defaultCaps("llm"),
  );
  const [contextLimit, setContextLimit] = useState(
    String(initial ? initial.context_limit : 128000),
  );
  const [maxOutputTokens, setMaxOutputTokens] = useState(
    String(initial ? initial.max_output_tokens : 8192),
  );
  const [enabled, setEnabled] = useState(initial?.enabled ?? true);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    if (!allowedProtocols.includes(protocol)) {
      setProtocol(allowedProtocols[0]);
    }
  }, [allowedProtocols, protocol]);

  const onKindChange = (nextKind: ModelKind) => {
    setModelKind(nextKind);
    const nextAllowed = compatibleModelProtocols(activeProviderProtocol, nextKind);
    if (!nextAllowed.includes(protocol)) setProtocol(nextAllowed[0]);
    if (!initial) {
      setCaps(defaultCaps(nextKind));
      if (nextKind === "stt") {
        setContextLimit("0");
        setMaxOutputTokens("0");
      } else if (Number(contextLimit) <= 0) {
        setContextLimit("128000");
        setMaxOutputTokens("8192");
      }
    }
  };

  const onSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;
    const cleanModelId = modelId.trim();
    if (!cleanModelId || /\s/.test(cleanModelId) || [...cleanModelId].length > 160) {
      setErr("模型标识需为 1-160 个不含空白的字符");
      return;
    }
    const ctxNum = Number(contextLimit);
    const outNum = Number(maxOutputTokens);
    if (!Number.isInteger(ctxNum) || ctxNum < 0 || !Number.isInteger(outNum) || outNum < 0) {
      setErr("上下文与最大输出上限必须为非负整数");
      return;
    }
    if (modelKind === "llm" && ctxNum <= 0) {
      setErr("对话模型（LLM）的上下文上限必须大于 0");
      return;
    }
    const sess = session();
    setBusy(true);
    setErr("");
    try {
      let saved: AdminModelView;
      if (initial) {
        const body: UpdateModelReq = {
          model_id: cleanModelId,
          display_name: displayName.trim() || cleanModelId,
          model_kind: modelKind,
          protocol,
          capabilities: caps,
          context_limit: ctxNum,
          max_output_tokens: outNum,
          enabled,
        };
        saved = await adminPersonalAgentApi.updateModel(initial.id, body);
      } else {
        if (!providerId) {
          setErr("请选择所属供应商");
          setBusy(false);
          return;
        }
        const body: CreateModelReq = {
          provider_id: providerId,
          model_id: cleanModelId,
          display_name: displayName.trim() || undefined,
          model_kind: modelKind,
          protocol,
          capabilities: caps,
          context_limit: ctxNum,
          max_output_tokens: outNum,
          enabled,
        };
        saved = await adminPersonalAgentApi.createModel(body);
      }
      if (!mountedRef.current || sess !== session()) return;
      onSaved(saved, !initial);
    } catch (ex) {
      if (!mountedRef.current || sess !== session()) return;
      setErr(formatAdminError(ex, "保存模型失败"));
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  return (
    <ModalDialog
      labelledBy={titleId}
      onClose={() => {
        if (!busy) onClose();
      }}
      data-testid="admin-model-modal"
    >
      <div className={cx("am-modal")}>
        <div className={cx("am-modal-head")}>
          <h3 id={titleId}>{initial ? "编辑模型" : "添加模型"}</h3>
          <button type="button" disabled={busy} onClick={onClose}>
            关闭
          </button>
        </div>
        <form className={cx("am-form")} onSubmit={(e) => void onSubmit(e)}>
          {!initial ? (
            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-provider">
                所属供应商
              </label>
              <select
                id="am-model-provider"
                value={providerId}
                disabled={busy}
                onChange={(e) => setProviderId(e.target.value)}
              >
                {providers.map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name}（{protocolLabel(p.protocol)}）
                  </option>
                ))}
              </select>
            </div>
          ) : (
            <div className={cx("am-meta")}>
              <span>所属供应商：{initial.provider_name}</span>
              <span>协议族：{protocolLabel(initial.provider_protocol)}</span>
            </div>
          )}

          <div className={cx("am-form-grid")}>
            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-id">
                模型标识（model_id）
              </label>
              <input
                id="am-model-id"
                type="text"
                maxLength={160}
                value={modelId}
                disabled={busy}
                placeholder="例如：gemini-2.5-pro"
                onChange={(e) => setModelId(e.target.value)}
              />
            </div>

            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-display">
                展示名称（可选）
              </label>
              <input
                id="am-model-display"
                type="text"
                maxLength={120}
                value={displayName}
                disabled={busy}
                placeholder="留空默认使用模型标识"
                onChange={(e) => setDisplayName(e.target.value)}
              />
            </div>
          </div>

          <div className={cx("am-form-grid")}>
            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-kind">
                模型类型
              </label>
              <select
                id="am-model-kind"
                value={modelKind}
                disabled={busy}
                onChange={(e) => onKindChange(e.target.value as ModelKind)}
              >
                <option value="llm">对话模型（LLM）</option>
                <option value="stt">语音转写（STT）</option>
              </select>
            </div>

            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-proto">
                调用协议
              </label>
              <select
                id="am-model-proto"
                value={protocol}
                disabled={busy}
                onChange={(e) => setProtocol(e.target.value as ModelProtocol)}
              >
                {allowedProtocols.map((p) => (
                  <option key={p} value={p}>
                    {protocolLabel(p)}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className={cx("am-form-grid")}>
            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-ctx">
                上下文上限（tokens）
              </label>
              <input
                id="am-model-ctx"
                type="number"
                min={modelKind === "llm" ? 1 : 0}
                step={1}
                value={contextLimit}
                disabled={busy}
                onChange={(e) => setContextLimit(e.target.value)}
              />
            </div>

            <div className={cx("am-field")}>
              <label className={cx("am-field-label")} htmlFor="am-model-out">
                最大输出上限（tokens，0=默认）
              </label>
              <input
                id="am-model-out"
                type="number"
                min={0}
                step={1}
                value={maxOutputTokens}
                disabled={busy}
                onChange={(e) => setMaxOutputTokens(e.target.value)}
              />
            </div>
          </div>

          <div className={cx("am-field")}>
            <span className={cx("am-field-label")}>模型能力</span>
            <div className={cx("am-cap-grid")}>
              {CAPABILITY_ITEMS.map((item) => (
                <label key={item.key} className={cx("am-check-inline")}>
                  <input
                    type="checkbox"
                    checked={caps[item.key]}
                    disabled={busy}
                    onChange={(e) =>
                      setCaps((cur) => ({ ...cur, [item.key]: e.target.checked }))
                    }
                  />
                  <span>{item.label}</span>
                </label>
              ))}
            </div>
          </div>

          <label className={cx("am-check-inline")}>
            <input
              type="checkbox"
              checked={enabled}
              disabled={busy}
              onChange={(e) => setEnabled(e.target.checked)}
            />
            <span>启用该模型</span>
          </label>

          {err && (
            <div className={cx("am-banner am-banner-err")} role="alert">
              {err}
            </div>
          )}

          <div className={cx("am-modal-actions")}>
            <button type="button" disabled={busy} onClick={onClose}>
              取消
            </button>
            <button type="submit" className={cx("primary")} disabled={busy}>
              {busy ? "保存中…" : initial ? "保存模型" : "创建模型"}
            </button>
          </div>
        </form>
      </div>
    </ModalDialog>
  );
}

export default function AdminModelsPanel() {
  const me = useAppSelector((s) => s.me);
  const isAdmin = me?.role === "admin";

  const [providers, setProviders] = useState<AdminProviderView[]>([]);
  const [models, setModels] = useState<AdminModelView[]>([]);
  const [loading, setLoading] = useState(false);
  const [unsupported, setUnsupported] = useState(false);
  const [loadErr, setLoadErr] = useState("");

  const [providerFilter, setProviderFilter] = useState("");
  const [kindFilter, setKindFilter] = useState("");

  const [providerModal, setProviderModal] = useState<{ open: boolean; target: AdminProviderView | null }>({
    open: false,
    target: null,
  });
  const [modelModal, setModelModal] = useState<{ open: boolean; target: AdminModelView | null }>({
    open: false,
    target: null,
  });

  const [busyProviders, setBusyProviders] = useState<Set<string>>(() => new Set());
  const [providerErrors, setProviderErrors] = useState<Record<string, string>>({});
  const [busyModels, setBusyModels] = useState<Set<string>>(() => new Set());
  const [modelErrors, setModelErrors] = useState<Record<string, string>>({});

  // 用户查询与多模型授权（复用 admin.users）
  const [userQuery, setUserQuery] = useState("");
  const [userOffset, setUserOffset] = useState(0);
  const [users, setUsers] = useState<AdminUserView[]>([]);
  const [usersLoading, setUsersLoading] = useState(false);
  const [usersErr, setUsersErr] = useState("");
  const [selectedUser, setSelectedUser] = useState<AdminUserView | null>(null);
  const [savedGrantIds, setSavedGrantIds] = useState<string[]>([]);
  const [checkedGrantIds, setCheckedGrantIds] = useState<Set<string>>(() => new Set());
  const [grantsLoading, setGrantsLoading] = useState(false);
  const [grantsSaving, setGrantsSaving] = useState(false);
  const [grantsErr, setGrantsErr] = useState("");
  const [grantsSavedMsg, setGrantsSavedMsg] = useState("");

  const mountedRef = useRef(true);
  const selectedUserIdRef = useRef<string | null>(null);
  selectedUserIdRef.current = selectedUser?.id ?? null;
  const dataReqRef = useRef(0);
  const usersReqRef = useRef(0);
  const grantsReqRef = useRef(0);
  const grantsSaveReqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadConfig = useCallback(async () => {
    if (!isAdmin) return;
    const sess = session();
    const reqId = ++dataReqRef.current;
    setLoading(true);
    setLoadErr("");
    setUnsupported(false);
    try {
      const [provList, modelList] = await Promise.all([
        adminPersonalAgentApi.listProviders(),
        adminPersonalAgentApi.listModels(),
      ]);
      if (!mountedRef.current || sess !== session() || reqId !== dataReqRef.current) return;
      setProviders(provList);
      setModels(modelList);
    } catch (e) {
      if (!mountedRef.current || sess !== session() || reqId !== dataReqRef.current) return;
      if (isUnsupportedErr(e)) {
        setUnsupported(true);
      } else {
        setLoadErr(formatAdminError(e, "加载供应商与模型配置失败"));
      }
    } finally {
      if (mountedRef.current && reqId === dataReqRef.current) setLoading(false);
    }
  }, [isAdmin]);

  const loadUsers = useCallback(async () => {
    if (!isAdmin) return;
    const sess = session();
    const reqId = ++usersReqRef.current;
    setUsersLoading(true);
    setUsersErr("");
    try {
      const list = await admin.users(userQuery, userOffset, { humanOnly: true });
      if (!mountedRef.current || sess !== session() || reqId !== usersReqRef.current) return;
      setUsers(list);
    } catch (e) {
      if (!mountedRef.current || sess !== session() || reqId !== usersReqRef.current) return;
      setUsersErr(formatAdminError(e, "加载用户列表失败"));
    } finally {
      if (mountedRef.current && reqId === usersReqRef.current) setUsersLoading(false);
    }
  }, [isAdmin, userQuery, userOffset]);

  useEffect(() => {
    void loadConfig();
  }, [loadConfig]);

  useEffect(() => {
    if (unsupported) return;
    void loadUsers();
  }, [loadUsers, unsupported]);

  const loadUserGrants = useCallback(async (u: AdminUserView) => {
    const sess = session();
    const reqId = ++grantsReqRef.current;
    setSelectedUser(u);
    setGrantsLoading(true);
    setGrantsErr("");
    setGrantsSavedMsg("");
    try {
      const view = await adminPersonalAgentApi.getUserGrants(u.id);
      if (!mountedRef.current || sess !== session() || reqId !== grantsReqRef.current) return;
      setSavedGrantIds(view.model_ids);
      setCheckedGrantIds(new Set(view.model_ids));
    } catch (e) {
      if (!mountedRef.current || sess !== session() || reqId !== grantsReqRef.current) return;
      setSavedGrantIds([]);
      setCheckedGrantIds(new Set());
      setGrantsErr(formatAdminError(e, "读取用户模型授权失败"));
    } finally {
      if (mountedRef.current && reqId === grantsReqRef.current) setGrantsLoading(false);
    }
  }, []);

  const toggleProvider = async (p: AdminProviderView) => {
    if (busyProviders.has(p.id)) return;
    const sess = session();
    setBusyProviders((prev) => new Set(prev).add(p.id));
    setProviderErrors((prev) => ({ ...prev, [p.id]: "" }));
    try {
      const updated = await adminPersonalAgentApi.updateProvider(p.id, { enabled: !p.enabled });
      if (!mountedRef.current || sess !== session()) return;
      setProviders((list) => list.map((x) => (x.id === updated.id ? updated : x)));
      setModels((list) =>
        list.map((m) =>
          m.provider_id === updated.id
            ? { ...m, provider_enabled: updated.enabled, provider_name: updated.name, has_api_key: updated.has_api_key }
            : m,
        ),
      );
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      setProviderErrors((prev) => ({
        ...prev,
        [p.id]: formatAdminError(e, "更新供应商状态失败"),
      }));
    } finally {
      if (mountedRef.current) {
        setBusyProviders((prev) => {
          const next = new Set(prev);
          next.delete(p.id);
          return next;
        });
      }
    }
  };

  const removeProvider = async (p: AdminProviderView) => {
    if (busyProviders.has(p.id)) return;
    const ok = await confirmDialog(
      `删除供应商「${p.name}」？该供应商下的所有模型与用户授权也会一并移除。`,
      { title: "删除供应商", okText: "删除", danger: true },
    );
    if (!ok || !mountedRef.current) return;
    const sess = session();
    setBusyProviders((prev) => new Set(prev).add(p.id));
    setProviderErrors((prev) => ({ ...prev, [p.id]: "" }));
    try {
      await adminPersonalAgentApi.deleteProvider(p.id);
      if (!mountedRef.current || sess !== session()) return;
      const removedModelIds = new Set(
        models.filter((m) => m.provider_id === p.id).map((m) => m.id),
      );
      setProviders((list) => list.filter((x) => x.id !== p.id));
      setModels((list) => list.filter((m) => m.provider_id !== p.id));
      if (providerFilter === p.id) setProviderFilter("");
      if (removedModelIds.size > 0) {
        setSavedGrantIds((ids) => ids.filter((id) => !removedModelIds.has(id)));
        setCheckedGrantIds((cur) => new Set([...cur].filter((id) => !removedModelIds.has(id))));
      }
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      setProviderErrors((prev) => ({
        ...prev,
        [p.id]: formatAdminError(e, "删除供应商失败"),
      }));
    } finally {
      if (mountedRef.current) {
        setBusyProviders((prev) => {
          const next = new Set(prev);
          next.delete(p.id);
          return next;
        });
      }
    }
  };

  const toggleModel = async (m: AdminModelView) => {
    if (busyModels.has(m.id)) return;
    const sess = session();
    setBusyModels((prev) => new Set(prev).add(m.id));
    setModelErrors((prev) => ({ ...prev, [m.id]: "" }));
    try {
      const updated = await adminPersonalAgentApi.updateModel(m.id, { enabled: !m.enabled });
      if (!mountedRef.current || sess !== session()) return;
      setModels((list) => list.map((x) => (x.id === updated.id ? updated : x)));
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      setModelErrors((prev) => ({
        ...prev,
        [m.id]: formatAdminError(e, "更新模型状态失败"),
      }));
    } finally {
      if (mountedRef.current) {
        setBusyModels((prev) => {
          const next = new Set(prev);
          next.delete(m.id);
          return next;
        });
      }
    }
  };

  const removeModel = async (m: AdminModelView) => {
    if (busyModels.has(m.id)) return;
    const ok = await confirmDialog(
      `删除模型「${m.display_name}」（${m.model_id}）？已授权用户的访问权将同时收回。`,
      { title: "删除模型", okText: "删除", danger: true },
    );
    if (!ok || !mountedRef.current) return;
    const sess = session();
    setBusyModels((prev) => new Set(prev).add(m.id));
    setModelErrors((prev) => ({ ...prev, [m.id]: "" }));
    try {
      await adminPersonalAgentApi.deleteModel(m.id);
      if (!mountedRef.current || sess !== session()) return;
      setModels((list) => list.filter((x) => x.id !== m.id));
      setSavedGrantIds((ids) => ids.filter((id) => id !== m.id));
      setCheckedGrantIds((cur) => {
        const next = new Set(cur);
        next.delete(m.id);
        return next;
      });
    } catch (e) {
      if (!mountedRef.current || sess !== session()) return;
      setModelErrors((prev) => ({
        ...prev,
        [m.id]: formatAdminError(e, "删除模型失败"),
      }));
    } finally {
      if (mountedRef.current) {
        setBusyModels((prev) => {
          const next = new Set(prev);
          next.delete(m.id);
          return next;
        });
      }
    }
  };

  const filteredModels = useMemo(
    () =>
      models.filter(
        (m) =>
          (!providerFilter || m.provider_id === providerFilter) &&
          (!kindFilter || m.model_kind === kindFilter),
      ),
    [models, providerFilter, kindFilter],
  );

  const modelCountByProvider = useMemo(() => {
    const map = new Map<string, number>();
    for (const m of models) map.set(m.provider_id, (map.get(m.provider_id) ?? 0) + 1);
    return map;
  }, [models]);

  const grantsDirty = useMemo(() => {
    if (savedGrantIds.length !== checkedGrantIds.size) return true;
    return savedGrantIds.some((id) => !checkedGrantIds.has(id));
  }, [savedGrantIds, checkedGrantIds]);

  const saveUserGrants = async () => {
    if (!selectedUser || grantsSaving || grantsLoading) return;
    const targetUserId = selectedUser.id;
    const sess = session();
    const saveId = ++grantsSaveReqRef.current;
    setGrantsSaving(true);
    setGrantsErr("");
    setGrantsSavedMsg("");
    try {
      const updated = await adminPersonalAgentApi.replaceUserGrants(targetUserId, [
        ...checkedGrantIds,
      ]);
      if (
        !mountedRef.current ||
        sess !== session() ||
        selectedUserIdRef.current !== targetUserId ||
        saveId !== grantsSaveReqRef.current
      ) {
        return;
      }
      setSavedGrantIds(updated.model_ids);
      setCheckedGrantIds(new Set(updated.model_ids));
      setGrantsSavedMsg(
        updated.model_ids.length > 0
          ? `已保存，共授权 ${updated.model_ids.length} 个模型。`
          : "已收回该用户的全部模型授权。",
      );
    } catch (e) {
      if (
        !mountedRef.current ||
        sess !== session() ||
        selectedUserIdRef.current !== targetUserId ||
        saveId !== grantsSaveReqRef.current
      ) {
        return;
      }
      setGrantsErr(formatAdminError(e, "保存用户授权失败"));
    } finally {
      if (mountedRef.current && saveId === grantsSaveReqRef.current) setGrantsSaving(false);
    }
  };

  if (!isAdmin) {
    return (
      <div className={cx("am-wrap")}>
        <div className={cx("am-banner am-banner-err")} role="alert">
          仅管理员可维护模型供应商与用户授权。
        </div>
      </div>
    );
  }

  if (unsupported) {
    return (
      <div className={cx("am-wrap")} data-testid="admin-models-unsupported">
        <section className={cx("am-card")}>
          <h3 className={cx("am-card-title")}>当前服务器暂不支持模型与权限管理</h3>
          <p className={cx("am-top-sub")}>
            服务端未提供 /v1/admin/personal-agent 接口，请升级服务端后重试。
          </p>
          <div>
            <button type="button" onClick={() => void loadConfig()}>
              重新检测
            </button>
          </div>
        </section>
      </div>
    );
  }

  return (
    <div className={cx("am-wrap")} data-testid="admin-models-panel">
      <header className={cx("am-top")}>
        <p className={cx("am-top-sub")}>
          API 密钥仅在服务端加密保存，永不回显明文；客户端只获取已授权模型。
        </p>
        <button type="button" disabled={loading} onClick={() => void loadConfig()}>
          {loading ? "刷新中…" : "刷新配置"}
        </button>
      </header>

      {loadErr && (
        <div className={cx("am-banner am-banner-err")} role="alert">
          <span>{loadErr}</span>
          <button type="button" disabled={loading} onClick={() => void loadConfig()}>
            重试
          </button>
        </div>
      )}

      {/* 卡片 1：模型供应商 */}
      <section className={cx("am-card")} data-testid="admin-providers-section">
        <div className={cx("am-card-head")}>
          <div className={cx("am-card-title-wrap")}>
            <h3 className={cx("am-card-title")}>模型供应商</h3>
            <span className={cx("am-pill")}>{providers.length} 个</span>
          </div>
          <button
            type="button"
            className={cx("primary")}
            data-testid="am-add-provider"
            onClick={() => setProviderModal({ open: true, target: null })}
          >
            添加供应商
          </button>
        </div>

        <div className={cx("am-list")}>
          {providers.map((p) => {
            const busy = busyProviders.has(p.id);
            const rowErr = providerErrors[p.id];
            const count = modelCountByProvider.get(p.id) ?? 0;
            return (
              <div key={p.id} className={cx("am-item")} data-testid={`provider-row-${p.id}`}>
                <div className={cx("am-item-main")}>
                  <div className={cx("am-item-title-row")}>
                    <span className={cx("am-item-name")}>{p.name}</span>
                    <span className={cx(`am-pill${p.enabled ? " am-pill-ok" : ""}`)}>
                      {p.enabled ? "已启用" : "已停用"}
                    </span>
                    <span className={cx("am-pill am-pill-accent")}>{protocolLabel(p.protocol)}</span>
                    <span className={cx(`am-pill${p.has_api_key ? "" : " am-pill-warn"}`)}>
                      {p.has_api_key ? "已配置密钥" : "未配置密钥"}
                    </span>
                  </div>
                  <div className={cx("am-meta")}>
                    <span className={cx("am-mono")}>{p.base_url || "使用协议默认接口地址"}</span>
                    <span>{count} 个模型</span>
                  </div>
                  {rowErr && (
                    <div className={cx("am-banner am-banner-err")} role="alert">
                      {rowErr}
                    </div>
                  )}
                </div>

                <div className={cx("am-item-actions")}>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => setProviderModal({ open: true, target: p })}
                  >
                    编辑
                  </button>
                  <input
                    type="checkbox"
                    role="switch"
                    aria-label={`启用供应商 ${p.name}`}
                    className={cx("am-switch")}
                    checked={p.enabled}
                    disabled={busy}
                    onChange={() => void toggleProvider(p)}
                  />
                  <button
                    type="button"
                    className={cx("danger")}
                    disabled={busy}
                    onClick={() => void removeProvider(p)}
                  >
                    {busy ? "处理中…" : "删除"}
                  </button>
                </div>
              </div>
            );
          })}
          {!loading && providers.length === 0 && (
            <div className={cx("am-empty")}>尚未配置模型供应商，点击「添加供应商」开始配置。</div>
          )}
        </div>
      </section>

      {/* 卡片 2：模型清单 */}
      <section className={cx("am-card")} data-testid="admin-models-section">
        <div className={cx("am-card-head")}>
          <div className={cx("am-card-title-wrap")}>
            <h3 className={cx("am-card-title")}>模型清单</h3>
            <span className={cx("am-pill")}>{filteredModels.length} / {models.length}</span>
          </div>
          <button
            type="button"
            className={cx("primary")}
            data-testid="am-add-model"
            disabled={providers.length === 0}
            onClick={() => setModelModal({ open: true, target: null })}
          >
            添加模型
          </button>
        </div>

        <div className={cx("am-filter-row")}>
          <select
            aria-label="按供应商筛选模型"
            value={providerFilter}
            onChange={(e) => setProviderFilter(e.target.value)}
          >
            <option value="">全部供应商</option>
            {providers.map((p) => (
              <option key={p.id} value={p.id}>
                {p.name}
              </option>
            ))}
          </select>
          <select
            aria-label="按类型筛选模型"
            value={kindFilter}
            onChange={(e) => setKindFilter(e.target.value)}
          >
            <option value="">全部类型</option>
            <option value="llm">对话模型（LLM）</option>
            <option value="stt">语音转写（STT）</option>
          </select>
        </div>

        <div className={cx("am-list")}>
          {filteredModels.map((m) => {
            const busy = busyModels.has(m.id);
            const rowErr = modelErrors[m.id];
            const activeCaps = CAPABILITY_ITEMS.filter((c) => m.capabilities[c.key]).map((c) => c.label);
            return (
              <div key={m.id} className={cx("am-item")} data-testid={`model-row-${m.id}`}>
                <div className={cx("am-item-main")}>
                  <div className={cx("am-item-title-row")}>
                    <span className={cx("am-item-name")}>{m.display_name}</span>
                    <span className={cx(`am-pill${m.enabled ? " am-pill-ok" : ""}`)}>
                      {m.enabled ? "已启用" : "已停用"}
                    </span>
                    <span className={cx("am-pill am-pill-accent")}>
                      {m.model_kind === "stt" ? "STT" : "LLM"} · {protocolLabel(m.protocol)}
                    </span>
                    {!m.provider_enabled && (
                      <span className={cx("am-pill am-pill-warn")}>供应商已停用</span>
                    )}
                    {!m.has_api_key && (
                      <span className={cx("am-pill am-pill-warn")}>供应商未配密钥</span>
                    )}
                  </div>
                  <div className={cx("am-meta")}>
                    <span className={cx("am-mono")}>
                      {m.provider_name} · {m.model_id}
                    </span>
                    {(m.context_limit > 0 || m.max_output_tokens > 0) && (
                      <span>
                        上下文 {m.context_limit > 0 ? m.context_limit.toLocaleString() : "—"} · 最大输出{" "}
                        {m.max_output_tokens > 0 ? m.max_output_tokens.toLocaleString() : "默认"}
                      </span>
                    )}
                  </div>
                  {activeCaps.length > 0 && (
                    <div className={cx("am-meta")}>
                      {activeCaps.map((cap) => (
                        <span key={cap} className={cx("am-pill")}>
                          {cap}
                        </span>
                      ))}
                    </div>
                  )}
                  {rowErr && (
                    <div className={cx("am-banner am-banner-err")} role="alert">
                      {rowErr}
                    </div>
                  )}
                </div>

                <div className={cx("am-item-actions")}>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => setModelModal({ open: true, target: m })}
                  >
                    编辑
                  </button>
                  <input
                    type="checkbox"
                    role="switch"
                    aria-label={`启用模型 ${m.display_name}`}
                    className={cx("am-switch")}
                    checked={m.enabled}
                    disabled={busy}
                    onChange={() => void toggleModel(m)}
                  />
                  <button
                    type="button"
                    className={cx("danger")}
                    disabled={busy}
                    onClick={() => void removeModel(m)}
                  >
                    {busy ? "处理中…" : "删除"}
                  </button>
                </div>
              </div>
            );
          })}
          {!loading && filteredModels.length === 0 && (
            <div className={cx("am-empty")}>
              {providers.length === 0
                ? "请先添加供应商后再创建模型。"
                : "当前筛选条件下没有模型。"}
            </div>
          )}
        </div>
      </section>

      {/* 卡片 3：用户模型授权 */}
      <section className={cx("am-card")} data-testid="admin-grants-section">
        <div className={cx("am-card-head")}>
          <div className={cx("am-card-title-wrap")}>
            <h3 className={cx("am-card-title")}>用户模型授权</h3>
          </div>
        </div>

        <div className={cx("am-grants-grid")}>
          <div className={cx("am-user-pane")}>
            <div className={cx("am-toolbar")}>
              <input
                type="search"
                aria-label="搜索授权用户"
                placeholder="搜索用户名或昵称"
                value={userQuery}
                onChange={(e) => {
                  setUserQuery(e.target.value);
                  setUserOffset(0);
                }}
                style={{ flex: 1 }}
              />
              <button type="button" disabled={usersLoading} onClick={() => void loadUsers()}>
                {usersLoading ? "加载中…" : "刷新"}
              </button>
            </div>

            {usersErr && (
              <div className={cx("am-banner am-banner-err")} role="alert">
                {usersErr}
              </div>
            )}

            <div className={cx("am-user-list")} role="listbox" aria-label="用户列表">
              {users.map((u) => {
                const active = selectedUser?.id === u.id;
                return (
                  <button
                    key={u.id}
                    type="button"
                    role="option"
                    aria-selected={active}
                    className={cx(`am-user-btn${active ? " am-user-active" : ""}`)}
                    onClick={() => void loadUserGrants(u)}
                  >
                    <Avatar
                      userId={u.id}
                      name={u.display_name}
                      avatarVersion={u.avatar_version}
                      hasAvatar={u.has_avatar}
                      size="sm"
                    />
                    <span className={cx("am-user-meta")}>
                      <b>{u.display_name}</b>
                      <small>
                        @{u.username}
                        {u.role === "admin" ? " · 管理员" : ""}
                        {u.disabled_at ? " · 已禁用" : ""}
                      </small>
                    </span>
                  </button>
                );
              })}
              {!usersLoading && users.length === 0 && (
                <div className={cx("am-empty")}>没有匹配的用户</div>
              )}
            </div>

            <div className={cx("am-pager")}>
              <button
                type="button"
                disabled={userOffset === 0 || usersLoading}
                onClick={() => setUserOffset(Math.max(0, userOffset - USER_PAGE))}
              >
                上一页
              </button>
              <span>
                {users.length > 0
                  ? `${userOffset + 1}-${userOffset + users.length}`
                  : `${userOffset}-${userOffset}`}
              </span>
              <button
                type="button"
                disabled={users.length < USER_PAGE || usersLoading}
                onClick={() => setUserOffset(userOffset + USER_PAGE)}
              >
                下一页
              </button>
            </div>
          </div>

          <div className={cx("am-grant-pane")} data-testid="admin-grant-editor">
            {!selectedUser ? (
              <div className={cx("am-empty")}>请先从左侧选择一位用户，查看并分配可用模型。</div>
            ) : (
              <>
                <div className={cx("am-grant-head")}>
                  <div className={cx("am-grant-user")}>
                    <b>{selectedUser.display_name}</b>
                    <span className={cx("am-mono")}>
                      @{selectedUser.username} · 已勾选 {checkedGrantIds.size} 个模型
                    </span>
                  </div>
                  <div className={cx("am-toolbar")}>
                    <button
                      type="button"
                      disabled={grantsLoading || grantsSaving || models.length === 0}
                      onClick={() => {
                        setCheckedGrantIds(
                          new Set(
                            models.filter((m) => m.enabled && m.provider_enabled).map((m) => m.id),
                          ),
                        );
                        setGrantsSavedMsg("");
                      }}
                    >
                      全选可用
                    </button>
                    <button
                      type="button"
                      disabled={grantsLoading || grantsSaving || checkedGrantIds.size === 0}
                      onClick={() => {
                        setCheckedGrantIds(new Set());
                        setGrantsSavedMsg("");
                      }}
                    >
                      清空勾选
                    </button>
                  </div>
                </div>

                {grantsLoading ? (
                  <div className={cx("am-empty")}>正在读取该用户的授权列表…</div>
                ) : grantsErr ? (
                  <div className={cx("am-banner am-banner-err")} role="alert">
                    <span>{grantsErr}</span>
                    <button type="button" onClick={() => void loadUserGrants(selectedUser)}>
                      重试
                    </button>
                  </div>
                ) : models.length === 0 ? (
                  <div className={cx("am-empty")}>暂无可分配的模型，请先在上方创建模型。</div>
                ) : (
                  <>
                    <div className={cx("am-grant-checks")}>
                      {models.map((m) => {
                        const checked = checkedGrantIds.has(m.id);
                        return (
                          <label key={m.id} className={cx("am-grant-check")}>
                            <input
                              type="checkbox"
                              checked={checked}
                              disabled={grantsSaving}
                              onChange={(e) => {
                                const on = e.target.checked;
                                setCheckedGrantIds((prev) => {
                                  const next = new Set(prev);
                                  if (on) next.add(m.id);
                                  else next.delete(m.id);
                                  return next;
                                });
                                setGrantsSavedMsg("");
                              }}
                            />
                            <span className={cx("am-grant-check-body")}>
                              <span className={cx("am-item-title-row")}>
                                <span className={cx("am-item-name")}>{m.display_name}</span>
                                <span className={cx("am-pill am-pill-accent")}>
                                  {m.model_kind === "stt" ? "STT" : "LLM"}
                                </span>
                                {(!m.enabled || !m.provider_enabled) && (
                                  <span className={cx("am-pill am-pill-warn")}>
                                    {!m.provider_enabled ? "供应商已停用" : "模型已停用"}
                                  </span>
                                )}
                              </span>
                              <span className={cx("am-mono")}>
                                {m.provider_name} · {m.model_id}
                              </span>
                            </span>
                          </label>
                        );
                      })}
                    </div>

                    <div className={cx("am-grant-foot")}>
                      <span className={cx(grantsSavedMsg ? "ok-hint" : "muted")} role="status">
                        {grantsSavedMsg ||
                          (grantsDirty ? "有未保存的授权变更" : "当前勾选与服务端一致")}
                      </span>
                      <button
                        type="button"
                        className={cx("primary")}
                        data-testid="am-save-grants"
                        disabled={!grantsDirty || grantsSaving}
                        onClick={() => void saveUserGrants()}
                      >
                        {grantsSaving ? "保存中…" : "保存授权"}
                      </button>
                    </div>
                  </>
                )}
              </>
            )}
          </div>
        </div>
      </section>

      {providerModal.open && (
        <ProviderModal
          key={providerModal.target?.id ?? "new"}
          initial={providerModal.target}
          onClose={() => setProviderModal({ open: false, target: null })}
          onSaved={(saved, isNew) => {
            setProviders((list) =>
              isNew ? [...list, saved] : list.map((x) => (x.id === saved.id ? saved : x)),
            );
            if (!isNew) {
              setModels((list) =>
                list.map((m) =>
                  m.provider_id === saved.id
                    ? {
                        ...m,
                        provider_name: saved.name,
                        provider_protocol: saved.protocol,
                        provider_enabled: saved.enabled,
                        has_api_key: saved.has_api_key,
                      }
                    : m,
                ),
              );
            }
            setProviderModal({ open: false, target: null });
          }}
        />
      )}

      {modelModal.open && (
        <ModelModal
          key={modelModal.target?.id ?? "new"}
          initial={modelModal.target}
          providers={providers}
          onClose={() => setModelModal({ open: false, target: null })}
          onSaved={(saved, isNew) => {
            setModels((list) =>
              isNew ? [...list, saved] : list.map((x) => (x.id === saved.id ? saved : x)),
            );
            setModelModal({ open: false, target: null });
          }}
        />
      )}
    </div>
  );
}
