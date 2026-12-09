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

export interface DraftAiReplyTarget {
  id: string;
  /** 每次「问主管」捕获回复目标时生成的唯一令牌，用于在途发送完成时区分对同一条消息的重新选择 */
  selection_id?: string;
  conversation_id: string;
  seq: number;
  sender_id: string;
  sender_username: string;
  sender_name: string;
  content: string;
  kind: string;
}

export interface SentAiReplyRef {
  id: string;
  selection_id?: string;
}

export interface DraftAiPendingAction {
  kind: "ask_supervisor" | "summarize_selected";
  mention_username: string;
  items: DraftAiRefMsg[];
  capped?: boolean;
}

export interface DraftAiContext {
  project_id?: string;
  identity_id?: string;
  model_override?: string;
  thinking_level?: string;
  permission_policy?: "ask" | "auto_read" | "allow_all";
  referenced_messages?: DraftAiRefMsg[];
  /** 群聊「问主管」回复主管消息时保留的回复目标，切换会话后可恢复直到成功送出或取消 */
  reply_to?: DraftAiReplyTarget;
  /** 群聊草稿接近字数上限时保留的待恢复目标/选集（单条问主管或批量 AI 总结） */
  pending_action?: DraftAiPendingAction;
  /** 由 AI 快捷动作（「问主管」/「AI 总结」）自动添加的 @username，切换目标主管时仅替换此处，不误删用户手写 @提及 */
  auto_mention_username?: string;
  /** 自动提及 `@username` 在草稿文本中的 UTF-16 字符偏移（指向 `@`）；编辑时动态跟踪，缺省时兼容旧草稿（按行首处理） */
  auto_mention_start?: number;
}

export interface DraftAutoMention {
  username: string;
  start: number;
}

/** 单次连续文本编辑的实际变更区间（`prevText[start..oldEnd]` 替换为 `nextText[start..newEnd]`） */
export interface DraftTextEditRange {
  start: number;
  oldEnd: number;
  newEnd: number;
}

function isValidTextEditRange(
  prevText: string,
  nextText: string,
  range: DraftTextEditRange | undefined,
): range is DraftTextEditRange {
  if (!range) return false;
  const { start, oldEnd, newEnd } = range;
  return (
    Number.isInteger(start) &&
    Number.isInteger(oldEnd) &&
    Number.isInteger(newEnd) &&
    start >= 0 &&
    start <= oldEnd &&
    oldEnd <= prevText.length &&
    start <= newEnd &&
    newEnd <= nextText.length &&
    prevText.slice(0, start) === nextText.slice(0, start) &&
    prevText.slice(oldEnd) === nextText.slice(newEnd)
  );
}

/**
 * 结合编辑前选区（`prevSelection`）与编辑后单点光标位置（`nextCaret`）推导本次实际编辑区间；
 * 若与 `(prevText, nextText)` 不精确吻合（如撤销/重做、多区间替换或浏览器拼写替换），返回 undefined。
 */
export function resolveTextEditRange(
  prevText: string,
  nextText: string,
  prevSelection?: { start: number; end: number } | null,
  nextCaret?: number | null,
): DraftTextEditRange | undefined {
  if (prevText === nextText) return undefined;
  if (
    typeof nextCaret !== "number" ||
    !Number.isInteger(nextCaret) ||
    nextCaret < 0 ||
    nextCaret > nextText.length
  ) {
    return undefined;
  }
  const delta = nextText.length - prevText.length;
  const oldEnd = nextCaret - delta;
  if (oldEnd < 0 || oldEnd > prevText.length) return undefined;

  if (
    prevSelection &&
    Number.isInteger(prevSelection.start) &&
    Number.isInteger(prevSelection.end) &&
    prevSelection.start >= 0 &&
    prevSelection.start <= prevSelection.end &&
    prevSelection.end <= prevText.length &&
    prevSelection.end === oldEnd &&
    prevSelection.start <= Math.min(oldEnd, nextCaret)
  ) {
    const candidate: DraftTextEditRange = {
      start: prevSelection.start,
      oldEnd,
      newEnd: nextCaret,
    };
    if (isValidTextEditRange(prevText, nextText, candidate)) return candidate;
  }

  const fallback: DraftTextEditRange = {
    start: Math.min(oldEnd, nextCaret),
    oldEnd,
    newEnd: nextCaret,
  };
  return isValidTextEditRange(prevText, nextText, fallback) ? fallback : undefined;
}

/**
 * 判断草稿指定偏移 `start` 处是否正好是完整的 `@username`（按 `[A-Za-z0-9_]+` 完整账号匹配，
 * 与服务端 `parse_mentions` 口径一致，避免 `@qa2` / `@qa_v2` 误判为 `@qa`）。
 */
export function hasExactMentionAt(
  text: string,
  start: number,
  username?: string | null,
): boolean {
  const target = username?.trim() || "";
  if (!target || !Number.isInteger(start) || start < 0 || start >= text.length) return false;
  if (text[start] !== "@") return false;
  const m = /^[A-Za-z0-9_]+/.exec(text.slice(start + 1));
  return Boolean(m && m[0] === target);
}

/**
 * 查找草稿开头（允许前导水平空白）匹配的 `@username` 所在的 `@` 偏移；不匹配返回 undefined。
 */
export function findLeadingAutoMentionStart(
  text: string,
  username?: string | null,
): number | undefined {
  const target = username?.trim() || "";
  if (!target) return undefined;
  const m = /^([ \t]*)@([A-Za-z0-9_]+)/.exec(text);
  if (!m || m[2] !== target) return undefined;
  return m[1].length;
}

/**
 * 判断草稿开头是否仍保留由 AI 快捷动作自动添加的 `@username`（允许前导水平空白，
 * 按 `[A-Za-z0-9_]+` 完整账号匹配，与服务端 `parse_mentions` 口径一致）。
 */
export function hasLeadingAutoMention(text: string, username?: string | null): boolean {
  return findLeadingAutoMentionStart(text, username) !== undefined;
}

/**
 * 从草稿 AI 状态中解析当前有效的自动提及位置（校验文本对应位置仍是完整 `@username`；
 * 兼容仅有 `auto_mention_username`、无 `auto_mention_start` 的旧草稿，按行首回退）。
 */
export function getDraftAutoMention(
  ai: DraftAiContext | undefined,
  text: string,
): DraftAutoMention | undefined {
  const username = ai?.auto_mention_username?.trim();
  if (!username) return undefined;
  const start =
    typeof ai?.auto_mention_start === "number" &&
    Number.isInteger(ai.auto_mention_start) &&
    ai.auto_mention_start >= 0
      ? ai.auto_mention_start
      : findLeadingAutoMentionStart(text, username);
  if (start === undefined || !hasExactMentionAt(text, start, username)) return undefined;
  return { username, start };
}

/**
 * 在草稿文本从 `prevText` 编辑为 `nextText` 时跟踪自动提及 `@username` 的位置：
 * - 若调用方提供了与新旧文本精确吻合的实际编辑区间 `editRange`，直接按该区间判断编辑是否严格位于自动提及之后或之前；
 * - 无可靠编辑区间时，独立计算最大公共前缀与最大公共后缀：仅当所有可能的单次连续编辑都严格位于自动提及之后或之前时才保留/平移；
 * - 若编辑与自动提及本身重叠，或单凭新旧文本存在歧义（如相邻同名 `@qa @qa 说明` 删掉其中一个变为 `@qa 说明`），返回 undefined，由上层清除自动标记并在切换主管时提示用户选择。
 */
export function trackAutoMentionOnEdit(
  prevText: string,
  nextText: string,
  username?: string | null,
  prevStart?: number,
  editRange?: DraftTextEditRange,
): number | undefined {
  const target = username?.trim() || "";
  if (!target) return undefined;
  const oldStart =
    typeof prevStart === "number" && Number.isInteger(prevStart) && prevStart >= 0
      ? prevStart
      : findLeadingAutoMentionStart(prevText, target);
  if (oldStart === undefined || !hasExactMentionAt(prevText, oldStart, target)) {
    return undefined;
  }
  if (prevText === nextText) return oldStart;

  const oldEnd = oldStart + 1 + target.length;
  const delta = nextText.length - prevText.length;

  if (isValidTextEditRange(prevText, nextText, editRange)) {
    let newStart: number | undefined;
    if (editRange.start >= oldEnd) {
      newStart = oldStart;
    } else if (editRange.oldEnd <= oldStart) {
      newStart = oldStart + delta;
    } else {
      return undefined;
    }
    return hasExactMentionAt(nextText, newStart, target) ? newStart : undefined;
  }

  const minLen = Math.min(prevText.length, nextText.length);
  let commonPrefix = 0;
  while (commonPrefix < minLen && prevText[commonPrefix] === nextText[commonPrefix]) {
    commonPrefix++;
  }
  let commonSuffix = 0;
  while (
    commonSuffix < minLen &&
    prevText[prevText.length - 1 - commonSuffix] === nextText[nextText.length - 1 - commonSuffix]
  ) {
    commonSuffix++;
  }

  const minEditStart = Math.min(commonPrefix, minLen - commonSuffix);
  const maxEditOldEnd = Math.max(
    prevText.length - commonSuffix,
    delta < 0 ? commonPrefix - delta : commonPrefix,
  );

  let newStart: number | undefined;
  if (minEditStart >= oldEnd) {
    newStart = oldStart;
  } else if (maxEditOldEnd <= oldStart) {
    newStart = oldStart + delta;
  } else {
    return undefined;
  }

  return hasExactMentionAt(nextText, newStart, target) ? newStart : undefined;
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

function parseDraftAiRefMsgs(list: unknown): DraftAiRefMsg[] | undefined {
  if (!Array.isArray(list)) return undefined;
  const seen = new Set<string>();
  const out = list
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
    }));
  return out.length > 0 ? out : undefined;
}

function parseDraftAiReplyTarget(v: unknown): DraftAiReplyTarget | undefined {
  const o = v as Partial<DraftAiReplyTarget> | null;
  if (
    !o ||
    typeof o !== "object" ||
    Array.isArray(o) ||
    typeof o.id !== "string" ||
    !o.id.trim() ||
    typeof o.conversation_id !== "string" ||
    !o.conversation_id.trim() ||
    typeof o.sender_id !== "string" ||
    !o.sender_id.trim()
  ) {
    return undefined;
  }
  const selection_id =
    typeof o.selection_id === "string" && o.selection_id.trim()
      ? o.selection_id.trim()
      : undefined;
  return {
    id: o.id.trim(),
    ...(selection_id ? { selection_id } : {}),
    conversation_id: o.conversation_id.trim(),
    seq: typeof o.seq === "number" && Number.isFinite(o.seq) ? o.seq : 0,
    sender_id: o.sender_id.trim(),
    sender_username: typeof o.sender_username === "string" ? o.sender_username : "",
    sender_name: typeof o.sender_name === "string" ? o.sender_name : "",
    content: typeof o.content === "string" ? o.content.slice(0, 400) : "",
    kind: typeof o.kind === "string" && o.kind.trim() ? o.kind.trim() : "text",
  };
}

function parseDraftAiPendingAction(v: unknown): DraftAiPendingAction | undefined {
  const o = v as Partial<DraftAiPendingAction> | null;
  if (!o || typeof o !== "object" || Array.isArray(o)) return undefined;
  if (o.kind !== "ask_supervisor" && o.kind !== "summarize_selected") return undefined;
  const mention_username =
    typeof o.mention_username === "string" ? o.mention_username.trim() : "";
  if (!mention_username) return undefined;
  const items = parseDraftAiRefMsgs(o.items);
  if (!items || items.length === 0) return undefined;
  return {
    kind: o.kind,
    mention_username,
    items,
    ...(o.capped === true ? { capped: true } : {}),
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
  const referenced_messages = parseDraftAiRefMsgs(o.referenced_messages);
  const reply_to = parseDraftAiReplyTarget(o.reply_to);
  const pending_action = parseDraftAiPendingAction(o.pending_action);
  const auto_mention_username =
    typeof o.auto_mention_username === "string" && o.auto_mention_username.trim()
      ? o.auto_mention_username.trim()
      : undefined;
  const auto_mention_start =
    auto_mention_username &&
    typeof o.auto_mention_start === "number" &&
    Number.isInteger(o.auto_mention_start) &&
    o.auto_mention_start >= 0
      ? o.auto_mention_start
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
  if (reply_to) out.reply_to = reply_to;
  if (pending_action) out.pending_action = pending_action;
  if (auto_mention_username) {
    out.auto_mention_username = auto_mention_username;
    if (auto_mention_start !== undefined) out.auto_mention_start = auto_mention_start;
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
  reply_to: DraftAiReplyTarget | undefined;
  pending_action: DraftAiPendingAction | undefined;
  auto_mention_username: string | undefined;
  auto_mention_start: number | undefined;
}>;

export function hasDraftAiFields(ai: DraftAiContext | undefined): ai is DraftAiContext {
  return Boolean(
    ai &&
      (ai.project_id ||
        ai.identity_id ||
        ai.model_override ||
        ai.thinking_level ||
        ai.permission_policy ||
        (ai.referenced_messages && ai.referenced_messages.length > 0) ||
        ai.reply_to ||
        ai.pending_action ||
        ai.auto_mention_username),
  );
}

/**
 * 更新某会话草稿文本；在编辑时跟踪已记录自动 `@username` 的位置偏移，
 * 若用户改写/删除该自动提及或无法确认其位置，则同步清除 `auto_mention_username` / `auto_mention_start`，
 * 避免后续手写同主管 `@username` 被误判为系统自动添加。
 */
export function setDraftText(
  drafts: Record<string, DraftEntry>,
  convId: string,
  text: string,
  editRange?: DraftTextEditRange,
): Record<string, DraftEntry> {
  const next = { ...drafts };
  const cur = next[convId];
  let nextAi = cur?.ai;
  if (nextAi?.auto_mention_username) {
    const trackedStart = trackAutoMentionOnEdit(
      cur?.text ?? "",
      text,
      nextAi.auto_mention_username,
      nextAi.auto_mention_start,
      editRange,
    );
    if (trackedStart === undefined) {
      const { auto_mention_username: _droppedUser, auto_mention_start: _droppedStart, ...rest } =
        nextAi;
      nextAi = hasDraftAiFields(rest) ? rest : undefined;
    } else if (nextAi.auto_mention_start !== trackedStart) {
      nextAi = { ...nextAi, auto_mention_start: trackedStart };
    }
  }
  if (text || cur?.reuse || nextAi) {
    next[convId] = {
      text,
      ...(cur?.reuse ? { reuse: cur.reuse } : {}),
      ...(nextAi ? { ai: nextAi } : {}),
    };
  } else {
    delete next[convId];
  }
  return next;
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
  if ("reply_to" in patch) {
    if (patch.reply_to) nextAi.reply_to = patch.reply_to;
    else delete nextAi.reply_to;
  }
  if ("pending_action" in patch) {
    if (patch.pending_action && patch.pending_action.items.length > 0) {
      nextAi.pending_action = patch.pending_action;
    } else {
      delete nextAi.pending_action;
    }
  }
  if ("auto_mention_username" in patch) {
    const v = patch.auto_mention_username?.trim();
    if (v) {
      nextAi.auto_mention_username = v;
      if (!("auto_mention_start" in patch)) {
        delete nextAi.auto_mention_start;
      }
    } else {
      delete nextAi.auto_mention_username;
      delete nextAi.auto_mention_start;
    }
  }
  if ("auto_mention_start" in patch) {
    if (
      nextAi.auto_mention_username &&
      typeof patch.auto_mention_start === "number" &&
      Number.isInteger(patch.auto_mention_start) &&
      patch.auto_mention_start >= 0
    ) {
      nextAi.auto_mention_start = patch.auto_mention_start;
    } else {
      delete nextAi.auto_mention_start;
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
 * 发送完成后基于最新草稿仅移除本次已发出的引用消息与回复目标，
 * 保留发送期间新增的引用/回复，且绝不覆盖权限、模型、项目、身份等已修改选项。
 */
export function clearSentAiRefs(
  drafts: Record<string, DraftEntry>,
  convId: string,
  sentIds: readonly string[],
  sentReply?: SentAiReplyRef | string,
): Record<string, DraftEntry> {
  const cur = drafts[convId];
  if (!cur?.ai) return drafts;
  const patch: DraftAiPatch = {};
  let changed = false;
  const curRefs = cur.ai.referenced_messages;
  if (sentIds.length > 0 && curRefs && curRefs.length > 0) {
    const remaining = unsentRefMsgs(curRefs, sentIds);
    if (remaining.length !== curRefs.length) {
      patch.referenced_messages = remaining.length > 0 ? remaining : undefined;
      changed = true;
    }
  }
  const normalizedReply: SentAiReplyRef | undefined =
    typeof sentReply === "string"
      ? sentReply
        ? { id: sentReply }
        : undefined
      : sentReply && sentReply.id
        ? sentReply
        : undefined;
  if (
    normalizedReply &&
    cur.ai.reply_to &&
    cur.ai.reply_to.id === normalizedReply.id &&
    cur.ai.reply_to.selection_id === normalizedReply.selection_id
  ) {
    patch.reply_to = undefined;
    changed = true;
  }
  if (!changed) return drafts;
  return mergeDraftAi(drafts, convId, patch);
}
