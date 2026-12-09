// ===== V2 P1-3 =====
// 按会话草稿的本地持久化：localStorage 键 chat_drafts:<enc(server)>:<userId>，
// JSON 对象 {convId: entry}。读写都吞异常（隐私模式/损坏数据按空处理），
// 换服务器/换账号天然隔离。
//
// MM2：entry 从纯文本扩为 { text, reuse? }——reuse 是撤回重编辑挂上的
// 「复用附件」chip，随草稿一起持久化（服务端 TTL 内都能复用）。
// 旧格式（convId → 纯字符串）读入时自动升级；无 reuse 的条目仍按旧格式
// 写回纯字符串，降级到旧客户端不会丢草稿。

export interface DraftStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
}

/** 「复用附件」chip（撤回重编辑带出）：再次发送时带 reuse_attachment_id 而不是重新上传 */
export interface DraftReuse {
  attachment_id: string;
  file_name: string;
  mime: string;
  size: number;
  kind: string; // "image" | "file" | ...（语音/投票不留 re-edit，不会出现 audio/poll）
  conversation_id: string;
  /** 本次复用发送在途的 client_msg_id：用于把 WS ack/error 关联回 chip */
  pendingClientMsgId?: string;
  /** 复用被服务端拒收（attachment_expired/forbidden）：chip 停留「附件已过期」，不再参与发送 */
  expired?: boolean;
}

export interface DraftAiRefMsg {
  id: string;
  sender_name: string;
  content: string;
}

export interface DraftAiContext {
  project_id?: string;
  identity_id?: string;
  model_override?: string;
  thinking_level?: string;
  permission_policy?: "ask" | "auto_read" | "allow_all";
  referenced_messages?: DraftAiRefMsg[];
}

export interface DraftEntry {
  text: string;
  reuse?: DraftReuse;
  ai?: DraftAiContext;
}

export function draftsKey(scope: string, userId: string): string {
  return `chat_drafts:${scope}:${userId}`;
}

function parseReuse(v: unknown): DraftReuse | undefined {
  const o = v as Partial<DraftReuse> | null;
  if (
    !o ||
    typeof o !== "object" ||
    typeof o.attachment_id !== "string" ||
    typeof o.file_name !== "string" ||
    typeof o.mime !== "string" ||
    typeof o.size !== "number" ||
    typeof o.kind !== "string" ||
    typeof o.conversation_id !== "string"
  ) {
    return undefined;
  }
  return {
    attachment_id: o.attachment_id,
    file_name: o.file_name,
    mime: o.mime,
    size: o.size,
    kind: o.kind,
    conversation_id: o.conversation_id,
    ...(typeof o.pendingClientMsgId === "string"
      ? { pendingClientMsgId: o.pendingClientMsgId }
      : {}),
    ...(o.expired === true ? { expired: true } : {}),
  };
}

function parseDraftAi(v: unknown): DraftAiContext | undefined {
  const o = v as Partial<DraftAiContext> | null;
  if (!o || typeof o !== "object" || Array.isArray(o)) return undefined;
  const project_id = typeof o.project_id === "string" && o.project_id.trim() ? o.project_id.trim() : undefined;
  const identity_id = typeof o.identity_id === "string" && o.identity_id.trim() ? o.identity_id.trim() : undefined;
  const model_override = typeof o.model_override === "string" && o.model_override.trim() ? o.model_override.trim() : undefined;
  const thinking_level = typeof o.thinking_level === "string" && o.thinking_level.trim() ? o.thinking_level.trim() : undefined;
  const permission_policy =
    o.permission_policy === "ask" ||
    o.permission_policy === "auto_read" ||
    o.permission_policy === "allow_all"
      ? o.permission_policy
      : undefined;
  const seen = new Set<string>();
  const referenced_messages = Array.isArray(o.referenced_messages)
    ? o.referenced_messages
        .filter(
          (m): m is DraftAiRefMsg =>
            Boolean(m) &&
            typeof m === "object" &&
            typeof (m as DraftAiRefMsg).id === "string" &&
            (m as DraftAiRefMsg).id.trim().length > 0 &&
            !seen.has((m as DraftAiRefMsg).id.trim()) &&
            (seen.add((m as DraftAiRefMsg).id.trim()), true),
        )
        .slice(0, 20)
        .map((m) => ({
          id: m.id.trim(),
          sender_name: typeof m.sender_name === "string" ? m.sender_name : "",
          content: typeof m.content === "string" ? m.content.slice(0, 400) : "",
        }))
    : undefined;
  const out: DraftAiContext = {};
  if (project_id) out.project_id = project_id;
  if (identity_id) out.identity_id = identity_id;
  if (model_override) out.model_override = model_override;
  if (thinking_level) out.thinking_level = thinking_level;
  if (permission_policy) out.permission_policy = permission_policy;
  if (referenced_messages && referenced_messages.length > 0) {
    out.referenced_messages = referenced_messages;
  }
  return Object.keys(out).length > 0 ? out : undefined;
}

function parseEntry(v: unknown): DraftEntry | null {
  if (typeof v === "string" && v) return { text: v }; // 旧格式：convId → 纯文本
  if (!v || typeof v !== "object" || Array.isArray(v)) return null;
  const o = v as Partial<DraftEntry>;
  const text = typeof o.text === "string" ? o.text : "";
  const reuse = parseReuse(o.reuse);
  const ai = parseDraftAi(o.ai);
  if (!text && !reuse && !ai) return null;
  return { text, ...(reuse ? { reuse } : {}), ...(ai ? { ai } : {}) };
}

/** 读取某用户在某服务器上的草稿表；缺失/损坏/类型不对一律返回 {} */
export function readDrafts(
  storage: DraftStorage,
  scope: string,
  userId: string,
): Record<string, DraftEntry> {
  try {
    const raw = storage.getItem(draftsKey(scope, userId));
    if (!raw) return {};
    const v: unknown = JSON.parse(raw);
    if (!v || typeof v !== "object" || Array.isArray(v)) return {};
    const out: Record<string, DraftEntry> = {};
    for (const [k, val] of Object.entries(v)) {
      const e = parseEntry(val);
      if (e) out[k] = e;
    }
    return out;
  } catch {
    return {};
  }
}

/** 覆写某用户在某服务器上的草稿表（失败静默，不阻塞输入）。无 reuse/ai 的条目写回旧格式纯文本。 */
export function writeDrafts(
  storage: DraftStorage,
  scope: string,
  userId: string,
  drafts: Record<string, DraftEntry>,
): void {
  try {
    const obj = Object.fromEntries(
      Object.entries(drafts).map(([k, e]) => [k, e.reuse || e.ai ? e : e.text]),
    );
    storage.setItem(draftsKey(scope, userId), JSON.stringify(obj));
  } catch {}
}

/**
 * 复用发送被服务端拒收（attachment_expired/forbidden/bad_request）：
 * chip 标为「附件已过期」（摘掉在途标记，不再参与发送），已发出的文字退回草稿。
 */
export function failReuseSend(
  drafts: Record<string, DraftEntry>,
  convId: string,
  attachmentId: string | undefined,
  content: string,
): Record<string, DraftEntry> {
  const cur = drafts[convId];
  const next: DraftEntry = {
    text: cur?.text ? (content ? `${cur.text}\n${content}` : cur.text) : content,
  };
  if (cur?.reuse && cur.reuse.attachment_id === attachmentId) {
    const { pendingClientMsgId: _p, ...rest } = cur.reuse;
    next.reuse = { ...rest, expired: true };
  } else if (cur?.reuse) {
    next.reuse = cur.reuse;
  }
  if (cur?.ai) next.ai = cur.ai;
  if (!next.text && !next.reuse && !next.ai) {
    const out = { ...drafts };
    delete out[convId];
    return out;
  }
  return { ...drafts, [convId]: next };
}

/** 复用发送被 ack：清掉对应 chip（文字草稿与 AI 结构化选择不动）；chip 已被用户摘掉时不动作 */
export function clearReuseOnAck(
  drafts: Record<string, DraftEntry>,
  convId: string,
  attachmentId: string | undefined,
): Record<string, DraftEntry> {
  const cur = drafts[convId];
  if (!cur?.reuse || cur.reuse.attachment_id !== attachmentId) return drafts;
  const next = { ...drafts };
  if (cur.text || cur.ai) next[convId] = { text: cur.text, ...(cur.ai ? { ai: cur.ai } : {}) };
  else delete next[convId];
  return next;
}

/** 发送完成后输入框/草稿该留下什么：去掉已发出的前缀，只留发送期间新输入的部分；被改过的原样保留 */
export function unsentText(cur: string, sent: string): string {
  return sent && cur.startsWith(sent) ? cur.slice(sent.length).trimStart() : cur;
}

/**
 * 发送完成后引用消息列表该留下什么：
 * 仅移除本次发送快照中已发出的引用 ID，保留发送期间用户为下一条消息新加的引用。
 */
export function unsentRefMsgs(
  cur: readonly DraftAiRefMsg[],
  sentIds: readonly string[],
): DraftAiRefMsg[] {
  if (sentIds.length === 0 || cur.length === 0) return [...cur];
  const sentSet = new Set(sentIds);
  return cur.filter((m) => !sentSet.has(m.id));
}

export type DraftAiPatch = Partial<{
  project_id: string | undefined;
  identity_id: string | undefined;
  model_override: string | undefined;
  thinking_level: string | undefined;
  permission_policy: "ask" | "auto_read" | "allow_all" | undefined;
  referenced_messages: DraftAiRefMsg[] | undefined;
}>;

function hasDraftAiFields(ai: DraftAiContext | undefined): ai is DraftAiContext {
  return Boolean(
    ai &&
      (ai.project_id ||
        ai.identity_id ||
        ai.model_override ||
        ai.thinking_level ||
        ai.permission_policy ||
        (ai.referenced_messages && ai.referenced_messages.length > 0)),
  );
}

/**
 * 按字段局部合并某会话草稿中的 AI 结构化选择：
 * 仅更新 patch 中显式出现的字段，基于最新草稿保留其余字段，避免异步闭包覆写上传期间的新修改。
 */
export function mergeDraftAi(
  drafts: Record<string, DraftEntry>,
  convId: string,
  patch: DraftAiPatch,
): Record<string, DraftEntry> {
  const cur = drafts[convId] ?? { text: "" };
  const nextAi: DraftAiContext = { ...(cur.ai ?? {}) };
  if ("project_id" in patch) {
    const v = patch.project_id?.trim();
    if (v) nextAi.project_id = v;
    else delete nextAi.project_id;
  }
  if ("identity_id" in patch) {
    const v = patch.identity_id?.trim();
    if (v) nextAi.identity_id = v;
    else delete nextAi.identity_id;
  }
  if ("model_override" in patch) {
    const v = patch.model_override?.trim();
    if (v) nextAi.model_override = v;
    else delete nextAi.model_override;
  }
  if ("thinking_level" in patch) {
    const v = patch.thinking_level?.trim();
    if (v) nextAi.thinking_level = v;
    else delete nextAi.thinking_level;
  }
  if ("permission_policy" in patch) {
    if (patch.permission_policy) nextAi.permission_policy = patch.permission_policy;
    else delete nextAi.permission_policy;
  }
  if ("referenced_messages" in patch) {
    if (patch.referenced_messages && patch.referenced_messages.length > 0) {
      nextAi.referenced_messages = patch.referenced_messages;
    } else {
      delete nextAi.referenced_messages;
    }
  }
  const next = { ...drafts };
  if (hasDraftAiFields(nextAi)) {
    next[convId] = { ...cur, ai: nextAi };
  } else if (cur.text || cur.reuse) {
    next[convId] = { text: cur.text, ...(cur.reuse ? { reuse: cur.reuse } : {}) };
  } else {
    delete next[convId];
  }
  return next;
}

/**
 * 发送完成后基于最新草稿仅移除本次已发出的引用消息，
 * 保留发送期间新增的引用，且绝不覆盖权限、模型、项目、身份等已修改选项。
 */
export function clearSentAiRefs(
  drafts: Record<string, DraftEntry>,
  convId: string,
  sentIds: readonly string[],
): Record<string, DraftEntry> {
  if (sentIds.length === 0) return drafts;
  const cur = drafts[convId];
  const curRefs = cur?.ai?.referenced_messages;
  if (!cur?.ai || !curRefs || curRefs.length === 0) return drafts;
  const remaining = unsentRefMsgs(curRefs, sentIds);
  if (remaining.length === curRefs.length) return drafts;
  return mergeDraftAi(drafts, convId, {
    referenced_messages: remaining.length > 0 ? remaining : undefined,
  });
}
