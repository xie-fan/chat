import type { AiContext, MessageView } from "../../types";
import {
  findLeadingAutoMentionStart,
  hasExactMentionAt,
  type DraftAiPendingAction,
  type DraftAiRefMsg,
  type DraftAiReplyTarget,
  type DraftAutoMention,
  type SentAiReplyRef,
} from "../../drafts";
import { selectable } from "./multiSelect";

export const MAX_AI_REFERENCED_MESSAGES = 20;

export const THINKING_OPTIONS: Array<{ value: string; label: string }> = [
  { value: "", label: "默认" },
  { value: "low", label: "低" },
  { value: "medium", label: "中" },
  { value: "high", label: "高" },
];

export const PERMISSION_OPTIONS: Array<{
  value: "" | "ask" | "auto_read" | "allow_all";
  label: string;
}> = [
  { value: "", label: "默认" },
  { value: "ask", label: "每次询问" },
  { value: "auto_read", label: "自动允许只读" },
  { value: "allow_all", label: "完全自动" },
];

export interface PromptTemplate {
  id: string;
  title: string;
  /** 可选斜杠触发别名（不含前导 /，如 review / explain） */
  command?: string;
  description: string;
  body: string;
  builtin?: boolean;
  defaultPermission?: "ask" | "auto_read" | "allow_all";
  preferReadIdentity?: boolean;
}

export const DEFAULT_PROMPT_TEMPLATES: PromptTemplate[] = [
  {
    id: "tpl-review",
    title: "只读 Code Review",
    command: "review",
    description: "检查 diff 与边界缺陷",
    body: "请让 {{reviewer}} 对 {{project}} 当前未提交改动做只读 code review，重点检查边界条件、回归风险与测试覆盖。",
    builtin: true,
    defaultPermission: "auto_read",
    preferReadIdentity: true,
  },
  {
    id: "tpl-explain",
    title: "熟悉项目结构",
    command: "explain",
    description: "快速定位入口文件与验证命令",
    body: "请帮我梳理 {{project}} 的目录结构、核心入口和本地启动/测试命令。",
    builtin: true,
    defaultPermission: "auto_read",
  },
  {
    id: "tpl-summarize",
    title: "总结近期讨论",
    command: "summarize",
    description: "提炼关键结论与待办事项",
    body: "请总结以上讨论的核心结论、未决风险以及下一步待办事项。",
    builtin: true,
    defaultPermission: "auto_read",
  },
  {
    id: "tpl-dev-review",
    title: "开发 + Review 闭环",
    command: "fix",
    description: "派发实现并由只读身份审查",
    body: "请在 {{project}} 项目中让 {{coder}} 实现并补充单元测试，完成后让 {{reviewer}} 做只读 code review 并给出总结。",
    builtin: true,
  },
];

export interface SlashCommandItem {
  id: string;
  kind: "command" | "template";
  command: string;
  title: string;
  description: string;
  action: "insert_template" | "focus_project" | "focus_model";
  template?: PromptTemplate;
}

export const BUILTIN_SLASH_COMMANDS: SlashCommandItem[] = [
  {
    id: "cmd-review",
    kind: "command",
    command: "/review",
    title: "只读 Code Review",
    description: "检查 diff 与边界缺陷",
    action: "insert_template",
    template: DEFAULT_PROMPT_TEMPLATES[0],
  },
  {
    id: "cmd-explain",
    kind: "command",
    command: "/explain",
    title: "熟悉项目结构",
    description: "梳理目录结构与核心入口",
    action: "insert_template",
    template: DEFAULT_PROMPT_TEMPLATES[1],
  },
  {
    id: "cmd-summarize",
    kind: "command",
    command: "/summarize",
    title: "总结近期讨论",
    description: "提炼关键结论与待办事项",
    action: "insert_template",
    template: DEFAULT_PROMPT_TEMPLATES[2],
  },
  {
    id: "cmd-fix",
    kind: "command",
    command: "/fix",
    title: "开发 + Review 闭环",
    description: "定位并修复问题，补充测试与审查",
    action: "insert_template",
    template: DEFAULT_PROMPT_TEMPLATES[3],
  },
  {
    id: "cmd-project",
    kind: "command",
    command: "/project",
    title: "切换目标项目",
    description: "聚焦顶部项目选择器",
    action: "focus_project",
  },
  {
    id: "cmd-model",
    kind: "command",
    command: "/model",
    title: "切换模型覆写",
    description: "聚焦顶部模型选择器",
    action: "focus_model",
  },
];

const LEGACY_TEMPLATES_STORAGE_KEY = "chat_ai_prompt_templates_v1";

export function promptTemplatesKey(scope: string, userId: string): string {
  return `chat_ai_templates:${scope}:${userId}`;
}

export interface TemplateScope {
  scope?: string;
  userId?: string;
  storage?: { getItem(k: string): string | null; setItem(k: string, v: string): void };
}

function resolveTemplateStorage(opts?: TemplateScope) {
  const storage = opts?.storage ?? (typeof localStorage !== "undefined" ? localStorage : undefined);
  const key =
    opts?.scope && opts?.userId
      ? promptTemplatesKey(opts.scope, opts.userId)
      : LEGACY_TEMPLATES_STORAGE_KEY;
  return { storage, key };
}

export function loadPromptTemplates(opts?: TemplateScope): PromptTemplate[] {
  try {
    const { storage, key } = resolveTemplateStorage(opts);
    const raw = storage ? storage.getItem(key) : null;
    if (!raw) return DEFAULT_PROMPT_TEMPLATES.map((t) => ({ ...t }));
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed) || parsed.length === 0) {
      return DEFAULT_PROMPT_TEMPLATES.map((t) => ({ ...t }));
    }
    const valid = parsed.filter(
      (x): x is PromptTemplate =>
        Boolean(x) &&
        typeof x === "object" &&
        typeof (x as PromptTemplate).id === "string" &&
        typeof (x as PromptTemplate).title === "string" &&
        typeof (x as PromptTemplate).body === "string",
    );
    return valid.length > 0 ? valid : DEFAULT_PROMPT_TEMPLATES.map((t) => ({ ...t }));
  } catch {
    return DEFAULT_PROMPT_TEMPLATES.map((t) => ({ ...t }));
  }
}

export function savePromptTemplates(list: PromptTemplate[], opts?: TemplateScope): void {
  try {
    const { storage, key } = resolveTemplateStorage(opts);
    if (storage) {
      storage.setItem(key, JSON.stringify(list));
    }
  } catch {}
}

export function upsertPromptTemplate(
  list: PromptTemplate[],
  draft: { id?: string; title: string; command?: string; description?: string; body: string },
  opts?: TemplateScope,
): PromptTemplate[] {
  const title = draft.title.trim();
  const body = draft.body.trim();
  if (!title || !body) return list;
  const command = draft.command?.trim().replace(/^\/+/, "") || undefined;
  const description = draft.description?.trim() || "";
  if (draft.id) {
    const exists = list.some((t) => t.id === draft.id);
    if (exists) {
      const next = list.map((t) =>
        t.id === draft.id ? { ...t, title, command, description, body } : t,
      );
      savePromptTemplates(next, opts);
      return next;
    }
  }
  const id = draft.id || `tpl-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 6)}`;
  const next = [...list, { id, title, command, description, body }];
  savePromptTemplates(next, opts);
  return next;
}

export function deletePromptTemplate(
  list: PromptTemplate[],
  id: string,
  opts?: TemplateScope,
): PromptTemplate[] {
  const next = list.filter((t) => t.id !== id);
  savePromptTemplates(next, opts);
  return next;
}

/**
 * Unicode-aware @ mention prefix extractor for group chats (supports Chinese/CJK, Latin, digits, _).
 */
export function extractMentionPrefix(
  text: string,
  caret: number,
): { start: number; prefix: string } | null {
  const slice = text.slice(0, caret);
  const mm = /(^|[\s\n])@([\p{L}\p{N}_]*)$/u.exec(slice);
  if (!mm) return null;
  return { start: caret - mm[2].length - 1, prefix: mm[2] };
}

/**
 * Detect `/` slash command trigger at the beginning of input or after whitespace/newline.
 */
export function extractSlashQuery(
  text: string,
  caret: number,
): { start: number; query: string } | null {
  const slice = text.slice(0, caret);
  const mm = /(^|[\s\n])\/([\p{L}\p{N}_-]*)$/u.exec(slice);
  if (!mm) return null;
  return { start: caret - mm[2].length - 1, query: mm[2] };
}

/**
 * Recompute the active slash command replacement range at the current caret position.
 * Returns null if the caret is no longer inside a valid `/` trigger (e.g. after pressing Home).
 */
export function resolveSlashReplacementRange(
  text: string,
  caret: number,
): { start: number; end: number } | null {
  const clamped = Math.max(0, Math.min(caret, text.length));
  const active = extractSlashQuery(text, clamped);
  if (!active) return null;
  return { start: active.start, end: clamped };
}

export function renderTemplateBody(
  body: string,
  vars: { project?: string; coder?: string; reviewer?: string },
): string {
  return body
    .replace(/\{\{project\}\}/g, vars.project?.trim() || "<项目名>")
    .replace(/\{\{coder\}\}/g, vars.coder?.trim() || "Coder")
    .replace(/\{\{reviewer\}\}/g, vars.reviewer?.trim() || "Reviewer");
}

export function filterSlashItems(
  tab: "templates" | "commands",
  query: string,
  templates: PromptTemplate[],
): SlashCommandItem[] {
  const q = query.trim().toLowerCase();
  const pool: SlashCommandItem[] =
    tab === "commands"
      ? BUILTIN_SLASH_COMMANDS
      : templates.map((t) => ({
          id: `tpl-item-${t.id}`,
          kind: "template" as const,
          command: t.command ? `/${t.command}` : `/${t.title}`,
          title: t.title,
          description: t.description || t.body.slice(0, 48),
          action: "insert_template" as const,
          template: t,
        }));
  if (!q) return pool;
  return pool.filter(
    (item) =>
      item.command.toLowerCase().includes(q) ||
      item.title.toLowerCase().includes(q) ||
      item.description.toLowerCase().includes(q),
  );
}

export function cleanAiContext(ctx: AiContext | null | undefined): AiContext | null {
  if (!ctx) return null;
  const project_id = ctx.project_id?.trim() || undefined;
  const project_name = ctx.project_name?.trim() || undefined;
  const identity_id = ctx.identity_id?.trim() || undefined;
  const identity_name = ctx.identity_name?.trim() || undefined;
  const model_override = ctx.model_override?.trim() || undefined;
  const thinking_level = ctx.thinking_level?.trim() || undefined;
  const permission_policy =
    ctx.permission_policy === "ask" ||
    ctx.permission_policy === "auto_read" ||
    ctx.permission_policy === "allow_all"
      ? ctx.permission_policy
      : undefined;
  const seen = new Set<string>();
  const referenced_message_ids = (ctx.referenced_message_ids ?? [])
    .map((id) => id.trim())
    .filter((id) => id.length > 0 && !seen.has(id) && (seen.add(id), true))
    .slice(0, MAX_AI_REFERENCED_MESSAGES);

  const batch =
    ctx.batch &&
    typeof ctx.batch.id === "string" &&
    ctx.batch.id.trim().length > 0 &&
    Number.isInteger(ctx.batch.count) &&
    ctx.batch.count >= 2 &&
    Number.isInteger(ctx.batch.index) &&
    ctx.batch.index >= 0 &&
    ctx.batch.index < ctx.batch.count
      ? { id: ctx.batch.id.trim(), index: ctx.batch.index, count: ctx.batch.count }
      : undefined;

  const out: AiContext = {};
  if (project_id) out.project_id = project_id;
  if (project_name) out.project_name = project_name;
  if (identity_id) out.identity_id = identity_id;
  if (identity_name) out.identity_name = identity_name;
  if (model_override) out.model_override = model_override;
  if (thinking_level) out.thinking_level = thinking_level;
  if (permission_policy) out.permission_policy = permission_policy;
  if (referenced_message_ids.length > 0) out.referenced_message_ids = referenced_message_ids;
  if (batch) out.batch = batch;

  return Object.keys(out).length > 0 ? out : null;
}

export function capReferencedMessages(
  msgs: MessageView[],
  max = MAX_AI_REFERENCED_MESSAGES,
): { items: MessageView[]; capped: boolean } {
  const valid = msgs.filter((m) => !m.deleted_at && !m.id.startsWith("client:") && !m.id.startsWith("local:"));
  if (valid.length <= max) return { items: valid, capped: false };
  return { items: valid.slice(0, max), capped: true };
}

export function aiContextChips(ctx: AiContext | null | undefined): string[] {
  if (!ctx) return [];
  const chips: string[] = [];
  if (ctx.project_name || ctx.project_id) chips.push(`项目: ${ctx.project_name || ctx.project_id}`);
  if (ctx.identity_name || ctx.identity_id) chips.push(`身份: ${ctx.identity_name || ctx.identity_id}`);
  if (ctx.model_override) chips.push(`模型: ${ctx.model_override}`);
  if (ctx.thinking_level) {
    const label = THINKING_OPTIONS.find((o) => o.value === ctx.thinking_level)?.label ?? ctx.thinking_level;
    chips.push(`思考: ${label}`);
  }
  if (ctx.permission_policy) {
    const label = PERMISSION_OPTIONS.find((o) => o.value === ctx.permission_policy)?.label ?? ctx.permission_policy;
    chips.push(`权限: ${label}`);
  }
  if (ctx.referenced_message_ids && ctx.referenced_message_ids.length > 0) {
    chips.push(`引用 ${ctx.referenced_message_ids.length} 条消息`);
  }
  return chips;
}

export const MAX_CHAT_MESSAGE_CHARS = 4000;

function charLength(text: string): number {
  return Array.from(text).length;
}

/**
 * 按完整账号匹配正文中是否已包含 `@username`（与服务端 `parse_mentions` 口径一致：
 * 提取 `@` 后连续的 `[A-Za-z0-9_]+` 账号，避免 `@bot_admin` 或 `@bot2` 误判为已提及 `@bot`）。
 */
export function hasExactMention(text: string, username: string): boolean {
  const target = username.trim();
  if (!target) return false;
  const parts = text.split("@");
  for (let i = 1; i < parts.length; i++) {
    const m = /^[A-Za-z0-9_]+/.exec(parts[i]);
    if (m && m[0] === target) return true;
  }
  return false;
}

export type AutoMentionRef = string | DraftAutoMention;

/**
 * 解析并校验草稿中已跟踪的自动提及位置：
 * - 传入 `{ username, start }` 时，校验 `start` 处仍是完整 `@username`；
 * - 传入旧版纯字符串 `username` 时，按草稿开头（允许前导水平空白）匹配。
 * 位置无法确认时返回 null。
 */
export function resolveAutoMention(
  text: string,
  ref?: AutoMentionRef | null,
): DraftAutoMention | null {
  if (!ref) return null;
  if (typeof ref === "string") {
    const username = ref.trim();
    if (!username) return null;
    const start = findLeadingAutoMentionStart(text, username);
    return start !== undefined ? { username, start } : null;
  }
  const username = ref.username?.trim() || "";
  if (!username) return null;
  if (!hasExactMentionAt(text, ref.start, username)) return null;
  return { username, start: ref.start };
}

/**
 * 仅移除草稿指定位置由上一次 AI 快捷动作自动添加的 `@username`（按 `[A-Za-z0-9_]+` 完整账号精确匹配），
 * 温和整理相邻水平空白并保留正文与换行；绝不删除用户在其他位置手写的任何 `@提及`。
 */
export function stripAutoMentionAt(
  text: string,
  start: number,
  autoMentionUsername?: string | null,
): string {
  const target = autoMentionUsername?.trim() || "";
  if (!target || !hasExactMentionAt(text, start, target)) return text;
  const end = start + 1 + target.length;
  const before = text.slice(0, start);
  const after = text.slice(end);

  // 位于草稿开头（仅含前导水平空白）
  if (/^[ \t]*$/.test(before)) {
    let nextIdx = 0;
    while (nextIdx < after.length && (after[nextIdx] === " " || after[nextIdx] === "\t")) {
      nextIdx++;
    }
    const hadFollowingSpaces = nextIdx > 0;
    if (!hadFollowingSpaces && after[nextIdx] === "\n") {
      nextIdx++;
    }
    return after.slice(nextIdx);
  }

  const prevChar = before[before.length - 1];
  const nextChar = after[0] ?? "";
  const prevIsHSpace = prevChar === " " || prevChar === "\t";
  const nextIsHSpace = nextChar === " " || nextChar === "\t";

  // 位于某一行行首（前面紧邻换行符）
  if (prevChar === "\n") {
    let nextIdx = 0;
    while (nextIdx < after.length && (after[nextIdx] === " " || after[nextIdx] === "\t")) {
      nextIdx++;
    }
    return before + after.slice(nextIdx);
  }

  // 位于行中：整理多余水平空白，保留用户前缀与正文
  if (nextIsHSpace) {
    let nextIdx = 0;
    while (nextIdx < after.length && (after[nextIdx] === " " || after[nextIdx] === "\t")) {
      nextIdx++;
    }
    return before + after.slice(nextIdx);
  }
  if (prevIsHSpace && (after.length === 0 || nextChar === "\n")) {
    return before.replace(/[ \t]+$/, "") + after;
  }
  return before + after;
}

/**
 * 移除草稿中由上一次 AI 快捷动作自动添加的 `@username`（支持任意已跟踪位置或旧版行首字符串）。
 */
export function stripAutoMention(
  text: string,
  autoMention?: AutoMentionRef | null,
): string {
  const resolved = resolveAutoMention(text, autoMention);
  if (!resolved) return text;
  return stripAutoMentionAt(text, resolved.start, resolved.username);
}

/**
 * 仅移除草稿开头由上一次 AI 快捷动作自动添加的 `@username`（允许前导水平空白，
 * 按 `[A-Za-z0-9_]+` 完整账号精确匹配，与服务端 `parse_mentions` 口径一致）。
 * 绝不删除用户在正文中手写的任何 `@提及`（即使与旧自动提及同名，正文中手写的 `@username` 也会完整保留）。
 */
export function stripLeadingAutoMention(
  text: string,
  autoMentionUsername?: string | null,
): string {
  const start = findLeadingAutoMentionStart(text, autoMentionUsername);
  if (start === undefined) return text;
  return stripAutoMentionAt(text, start, autoMentionUsername);
}

/**
 * 检测草稿中是否仍存在指向其他主管的手写 `@username` 提及（按 `[A-Za-z0-9_]+` 完整账号精确匹配，
 * 排除目标主管 `targetUsername` 自身，去重并保留传入顺序）。
 */
export function findConflictingSupervisorMentions(
  text: string,
  targetUsername?: string | null,
  otherSupervisorUsernames?: readonly string[] | null,
): string[] {
  if (!otherSupervisorUsernames || otherSupervisorUsernames.length === 0 || !text.includes("@")) {
    return [];
  }
  const target = targetUsername?.trim() || "";
  const seen = new Set<string>();
  const conflicts: string[] = [];
  for (const raw of otherSupervisorUsernames) {
    const u = raw.trim();
    if (!u || u === target || seen.has(u)) continue;
    seen.add(u);
    if (hasExactMention(text, u)) {
      conflicts.push(u);
    }
  }
  return conflicts;
}

/**
 * 仅在用户显式确认「移除冲突 @」后调用：按完整账号精确移除指定的 `@username` 提及，
 * 绝不误删前缀碰撞（如 `@bot_admin`、`@bot2`）或大小写不同的提及，并温和整理相邻水平空白、保留换行。
 */
export function removeExactMentions(
  text: string,
  usernames: readonly string[],
): string {
  const targets = new Set(usernames.map((u) => u.trim()).filter(Boolean));
  if (targets.size === 0 || !text.includes("@")) return text;

  let out = "";
  let i = 0;
  while (i < text.length) {
    if (text[i] === "@") {
      const m = /^[A-Za-z0-9_]+/.exec(text.slice(i + 1));
      if (m && targets.has(m[0])) {
        const afterEnd = i + 1 + m[0].length;
        const prevChar = out.length > 0 ? out[out.length - 1] : "";
        const nextChar = afterEnd < text.length ? text[afterEnd] : "";
        const prevIsHSpace = prevChar === " " || prevChar === "\t";
        const nextIsHSpace = nextChar === " " || nextChar === "\t";
        const atLineStart = out.length === 0 || prevChar === "\n";

        i = afterEnd;
        if (atLineStart) {
          while (i < text.length && (text[i] === " " || text[i] === "\t")) {
            i++;
          }
        } else if (prevIsHSpace && nextIsHSpace) {
          while (i < text.length && (text[i] === " " || text[i] === "\t")) {
            i++;
          }
        } else if (prevIsHSpace && (i >= text.length || text[i] === "\n")) {
          out = out.replace(/[ \t]+$/, "");
        }
        continue;
      }
    }
    out += text[i];
    i++;
  }
  return out;
}

export interface SupervisorDraftResult {
  text: string;
  /** 群聊已有草稿未包含目标主管完整 @，且追加 `@username ` 会超过字数上限时为 true */
  mentionOmittedForLimit: boolean;
  /** 为补加 `@username ` 至少需要腾出的字符数（仅 mentionOmittedForLimit 为 true 时 > 0） */
  charsNeeded: number;
  /** 本次规划后草稿中由 AI 快捷动作自动维护的 `@username`（若未自动添加或已被移除则为 undefined） */
  autoMentionUsername?: string;
  /** 本次规划后自动维护的 `@username` 在 `text` 中的 UTF-16 字符偏移（指向 `@`） */
  autoMentionStart?: number;
  /** 规划后草稿正文中仍保留的冲突主管 `@username` 列表（手写或位置无法确认的旧提及，供 UI 显式提示用户选择保留或移除） */
  conflictingHandwrittenMentions?: string[];
}

function planMentionedDraft(
  base: string,
  emptyDefault: string,
  mentionUsername?: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
  otherSupervisorUsernames?: readonly string[] | null,
): SupervisorDraftResult {
  const targetUser = mentionUsername?.trim() || "";
  const resolvedPrev = resolveAutoMention(base, prevAutoMention);
  const mentionPrefix = targetUser ? `@${targetUser} ` : "";
  const withConflicts = (res: SupervisorDraftResult): SupervisorDraftResult => {
    const conflicts = findConflictingSupervisorMentions(
      res.text,
      targetUser,
      otherSupervisorUsernames,
    );
    return conflicts.length > 0 ? { ...res, conflictingHandwrittenMentions: conflicts } : res;
  };

  // 已跟踪的自动提及且仍指向同一主管：原地保留
  if (resolvedPrev && resolvedPrev.username === targetUser) {
    return withConflicts({
      text: base,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: resolvedPrev.username,
      autoMentionStart: resolvedPrev.start,
    });
  }

  // 已跟踪的自动提及且切换到了其他目标（或切到无需 @ 的单聊）
  if (resolvedPrev) {
    const cleanedBase = stripAutoMentionAt(base, resolvedPrev.start, resolvedPrev.username);
    if (!cleanedBase.trim()) {
      return withConflicts({
        text: `${mentionPrefix}${emptyDefault}`,
        mentionOmittedForLimit: false,
        charsNeeded: 0,
        ...(targetUser ? { autoMentionUsername: targetUser, autoMentionStart: 0 } : {}),
      });
    }
    if (!targetUser || hasExactMention(cleanedBase, targetUser)) {
      return withConflicts({
        text: cleanedBase,
        mentionOmittedForLimit: false,
        charsNeeded: 0,
      });
    }
    // 原位替换自动提及（如「补充：@qa 请核对」→「补充：@dev 请核对」），完整保留前后正文与手写提及
    const before = base.slice(0, resolvedPrev.start);
    const after = base.slice(resolvedPrev.start + 1 + resolvedPrev.username.length);
    const inPlace = `${before}@${targetUser}${after}`;
    if (charLength(inPlace.trim()) <= maxChars) {
      return withConflicts({
        text: inPlace,
        mentionOmittedForLimit: false,
        charsNeeded: 0,
        autoMentionUsername: targetUser,
        autoMentionStart: resolvedPrev.start,
      });
    }
    if (/^[ \t]+$/.test(before)) {
      const compactInPlace = `@${targetUser}${after}`;
      if (charLength(compactInPlace.trim()) <= maxChars) {
        return withConflicts({
          text: compactInPlace,
          mentionOmittedForLimit: false,
          charsNeeded: 0,
          autoMentionUsername: targetUser,
          autoMentionStart: 0,
        });
      }
    }
    const overflow = charLength(inPlace.trim()) - maxChars;
    return withConflicts({ text: cleanedBase, mentionOmittedForLimit: true, charsNeeded: overflow });
  }

  // 无已跟踪自动提及（或位置无法确认）：不静默删改正文，按常规补全目标主管并通过 conflictingHandwrittenMentions 提示用户选择
  const trimmed = base.trim();
  if (!trimmed) {
    return withConflicts({
      text: `${mentionPrefix}${emptyDefault}`,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      ...(targetUser ? { autoMentionUsername: targetUser, autoMentionStart: 0 } : {}),
    });
  }
  if (targetUser && !hasExactMention(base, targetUser)) {
    const candidate = `${mentionPrefix}${base}`;
    if (charLength(candidate.trim()) <= maxChars) {
      return withConflicts({
        text: candidate,
        mentionOmittedForLimit: false,
        charsNeeded: 0,
        autoMentionUsername: targetUser,
        autoMentionStart: 0,
      });
    }
    const trimmedStart = base.trimStart();
    if (trimmedStart !== base) {
      const compactCandidate = `${mentionPrefix}${trimmedStart}`;
      if (charLength(compactCandidate.trim()) <= maxChars) {
        return withConflicts({
          text: compactCandidate,
          mentionOmittedForLimit: false,
          charsNeeded: 0,
          autoMentionUsername: targetUser,
          autoMentionStart: 0,
        });
      }
    }
    const overflow = charLength(`${mentionPrefix}${trimmed}`) - maxChars;
    return withConflicts({ text: base, mentionOmittedForLimit: true, charsNeeded: overflow });
  }
  return withConflicts({
    text: base,
    mentionOmittedForLimit: false,
    charsNeeded: 0,
  });
}

/**
 * 规划「问主管」草稿文本与群聊 @ 空间检查：
 * - 群聊中无论被点消息是否由主管发出，均尽量将目标主管 `@username` 写入草稿，
 *   避免切换会话清空临时 `replyingTo` 后失去群聊唤醒条件；
 * - 切换目标主管时仅原位替换由旧 AI 快捷动作自动添加且位置可确认的 `@username`，绝不静默删改用户手写 `@提及`；
 * - 若已有草稿未包含目标主管完整 `@username` 且加上 `@username ` 后会超过服务端 4000 字符上限，
 *   保留清理旧自动提及后的正文并标记 `mentionOmittedForLimit: true` 与 `charsNeeded`，由调用方决定提示或走回复唤醒。
 */
export function planAskSupervisorDraft(
  base: string,
  mentionUsername?: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
  otherSupervisorUsernames?: readonly string[] | null,
): SupervisorDraftResult {
  return planMentionedDraft(
    base,
    "请结合这条消息帮我分析/说明：",
    mentionUsername,
    maxChars,
    prevAutoMention,
    otherSupervisorUsernames,
  );
}

export function buildAskSupervisorDraft(
  base: string,
  mentionUsername?: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
): string {
  return planAskSupervisorDraft(base, mentionUsername, maxChars, prevAutoMention).text;
}

/**
 * 规划批量「AI 总结」草稿文本与群聊 @ 空间检查：
 * - 若当前草稿为空（或仅含旧自动添加的 `@username`），填充默认总结指令；
 * - 若当前已有非空草稿，保留原文并仅原位替换已跟踪的旧自动 `@username`（群聊未包含目标主管完整 `@username` 时补全 `@username `）；
 * - 若补全后会超过 4000 字符上限，保留清理旧自动提及后的正文并标记 `mentionOmittedForLimit: true` 与 `charsNeeded`，
 *   避免在未添加唤醒主管所需的 `@` 时静默附加引用并允许发出。
 */
export function planSummarizeSelectedDraft(
  base: string,
  count: number,
  mentionUsername?: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
  otherSupervisorUsernames?: readonly string[] | null,
): SupervisorDraftResult {
  return planMentionedDraft(
    base,
    `请总结以上 ${count} 条消息的核心结论、关键风险与后续待办。`,
    mentionUsername,
    maxChars,
    prevAutoMention,
    otherSupervisorUsernames,
  );
}

export function buildSummarizeSelectedDraft(
  base: string,
  count: number,
  mentionUsername?: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
): string {
  return planSummarizeSelectedDraft(base, count, mentionUsername, maxChars, prevAutoMention).text;
}

let replySelectionSeq = 0;

export function newAiReplySelectionId(): string {
  replySelectionSeq += 1;
  return `rs-${Date.now().toString(36)}-${replySelectionSeq.toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
}

export function toDraftAiReplyTarget(m: MessageView): DraftAiReplyTarget {
  return {
    id: m.id,
    selection_id: newAiReplySelectionId(),
    conversation_id: m.conversation_id,
    seq: m.seq,
    sender_id: m.sender_id,
    sender_username: m.sender_username,
    sender_name: m.sender_name,
    content: m.content.slice(0, 400),
    kind: m.kind,
  };
}

/**
 * 过滤待恢复 AI 动作中的引用消息条目：
 * - 剔除空 ID 与 `client:` / `local:` 等非持久化临时 ID；
 * - 若条目在当前已加载列表 `loadedMsgs` 中，则剔除已撤回（`deleted_at`）或（在多选模式下）不可选的消息；
 * - 若条目不在当前已加载列表中（尚未分页拉取），予以保留，避免误清历史分页中的有效消息。
 */
export function filterPendingAiItems(
  items: readonly DraftAiRefMsg[],
  loadedMsgs: readonly MessageView[],
  opts?: { forMultiSelect?: boolean },
): DraftAiRefMsg[] {
  const byId = new Map(loadedMsgs.map((m) => [m.id, m]));
  const forMultiSelect = opts?.forMultiSelect ?? false;
  return items.filter((item) => {
    const id = item.id.trim();
    if (!id || id.startsWith("client:") || id.startsWith("local:")) return false;
    const loaded = byId.get(id);
    if (!loaded) return true;
    if (loaded.deleted_at) return false;
    if (forMultiSelect && !selectable(loaded)) return false;
    return true;
  });
}

/**
 * 切回会话时从草稿恢复「回复主管」目标：
 * 优先复用已加载列表中的实时消息对象，若该消息尚未在当前分页中加载，则用快照构造可发送的最小 MessageView。
 */
export function resolveDraftReplyTarget(
  saved: DraftAiReplyTarget,
  loadedMsgs: readonly MessageView[],
): MessageView {
  const live = loadedMsgs.find((m) => m.id === saved.id);
  if (live) return live;
  return {
    id: saved.id,
    conversation_id: saved.conversation_id,
    seq: saved.seq,
    sender_id: saved.sender_id,
    sender_username: saved.sender_username,
    sender_name: saved.sender_name,
    content: saved.content,
    kind: saved.kind,
    attachment: null,
    mentions: [],
    reply_to_id: null,
    reply_to_preview: null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: "",
    sender_avatar_version: 0,
    sender_has_avatar: false,
    forwarded_from: null,
    recalled_by: null,
    recalled_by_name: null,
    ai_context: null,
  };
}

export interface SupervisorReplyTargetRef {
  bot_user_id?: string | null;
  username?: string | null;
}

/**
 * 判断草稿中由旧 AI 快捷动作保存的回复目标是否与新目标主管冲突，需要清理：
 * - 仅当 `savedAiReply` 存在（说明回复来自旧 AI 快捷动作，而非用户主动设置的普通回复）时才可能返回 true；
 * - 若新目标主管未提供，不误清；
 * - 优先按 `sender_id` 与 `newTarget.bot_user_id` 比较；缺失任一 ID 时退回按 `sender_username` 与 `newTarget.username` 比较（忽略首尾空白与大小写）；
 * - 仅当两者明确指向不同主管时返回 true；同一主管返回 false。
 */
export function shouldClearSavedAiReplyForTarget(
  savedAiReply: DraftAiReplyTarget | null | undefined,
  newTarget: SupervisorReplyTargetRef | null | undefined,
): boolean {
  if (!savedAiReply || !newTarget) return false;
  const targetId = newTarget.bot_user_id?.trim() || "";
  const savedId = savedAiReply.sender_id?.trim() || "";
  if (targetId && savedId) {
    return savedId !== targetId;
  }
  const targetUser = newTarget.username?.trim().toLowerCase() || "";
  const savedUser = savedAiReply.sender_username?.trim().toLowerCase() || "";
  if (targetUser && savedUser) {
    return savedUser !== targetUser;
  }
  return false;
}

/**
 * 针对因字数上限暂存的群聊 AI 入口（单条「问主管」/ 批量「AI 总结」），
 * 按当前草稿实时重新评估是否已腾出 `@主管 ` 空间。
 */
export function planPendingAiAction(
  action: DraftAiPendingAction,
  currentDraft: string,
  maxChars = MAX_CHAT_MESSAGE_CHARS,
  prevAutoMention?: AutoMentionRef | null,
  otherSupervisorUsernames?: readonly string[] | null,
): SupervisorDraftResult {
  if (action.kind === "ask_supervisor") {
    return planAskSupervisorDraft(
      currentDraft,
      action.mention_username,
      maxChars,
      prevAutoMention,
      otherSupervisorUsernames,
    );
  }
  return planSummarizeSelectedDraft(
    currentDraft,
    action.items.length,
    action.mention_username,
    maxChars,
    prevAutoMention,
    otherSupervisorUsernames,
  );
}

/**
 * 判断发送完成后是否应清理当前输入框的 UI `replyingTo` 状态：
 * - 若本次发送的回复目标来自持久化 AI 回复（`sentReply` 存在）：
 *   按同一次回复选择（`id` + `selection_id`）匹配当前草稿中的 `curSavedReply`
 *   以及当前 UI `curReplyingTo`（同一会话且消息 ID 一致），不依赖 `MessageView` 对象引用相等：
 *   - 上传期间切换会话再切回，从消息列表恢复出不同对象引用但仍是同一次 `selection_id` 时返回 true（正确清理）；
 *   - 上传期间用户重新点「问主管」（即使是同一条消息，也会生成新的 `selection_id`）或改选普通回复时返回 false（保留新选择）。
 * - 若本次发送是普通非 AI 回复（`sentReply` 为空）：
 *   沿用原有的对象引用比较 `curReplyingTo === sentReplyingTo`（若上传期间被新的持久化 AI 回复覆盖则不误清）。
 */
export function shouldClearReplyAfterSend(params: {
  convId: string;
  sentReplyingTo: MessageView | null;
  sentReply?: SentAiReplyRef;
  curReplyingTo: MessageView | null;
  curSavedReply?: DraftAiReplyTarget;
}): boolean {
  const { convId, sentReplyingTo, sentReply, curReplyingTo, curSavedReply } = params;
  if (!sentReplyingTo || !curReplyingTo) return false;
  if (sentReply) {
    if (curReplyingTo.conversation_id !== convId) return false;
    if (curReplyingTo.id !== sentReply.id) return false;
    if (!curSavedReply) return false;
    return (
      curSavedReply.id === sentReply.id &&
      curSavedReply.selection_id === sentReply.selection_id
    );
  }
  if (curSavedReply && curSavedReply.id === curReplyingTo.id) return false;
  return curReplyingTo === sentReplyingTo;
}
