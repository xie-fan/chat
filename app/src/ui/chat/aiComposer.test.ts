import { describe, expect, it } from "vitest";
import type { MessageView } from "../../types";
import {
  DEFAULT_PROMPT_TEMPLATES,
  MAX_AI_REFERENCED_MESSAGES,
  MAX_CHAT_MESSAGE_CHARS,
  aiContextChips,
  buildAskSupervisorDraft,
  buildSummarizeSelectedDraft,
  capReferencedMessages,
  cleanAiContext,
  deletePromptTemplate,
  extractMentionPrefix,
  extractSlashQuery,
  filterPendingAiItems,
  filterSlashItems,
  findConflictingSupervisorMentions,
  hasExactMention,
  loadPromptTemplates,
  planAskSupervisorDraft,
  planPendingAiAction,
  planSummarizeSelectedDraft,
  promptTemplatesKey,
  removeExactMentions,
  renderTemplateBody,
  resolveDraftReplyTarget,
  resolveSlashReplacementRange,
  shouldClearReplyAfterSend,
  shouldClearSavedAiReplyForTarget,
  stripLeadingAutoMention,
  toDraftAiReplyTarget,
  upsertPromptTemplate,
} from "./aiComposer";
import {
  clearSentAiRefs,
  getDraftAutoMention,
  mergeDraftAi,
  readDrafts,
  resolveTextEditRange,
  setDraftText,
  writeDrafts,
} from "../../drafts";
import { memStorage } from "../../testStorage";

function makeMsg(id: string, patch: Partial<MessageView> = {}): MessageView {
  return {
    id,
    conversation_id: "c1",
    seq: 1,
    sender_id: "u1",
    sender_username: "u1",
    sender_name: "Alice",
    content: `msg-${id}`,
    kind: "text",
    attachment: null,
    mentions: [],
    created_at: "2026-06-01T12:00:00Z",
    ...patch,
  };
}

describe("extractMentionPrefix (Unicode @ mention)", () => {
  it("matches Chinese/CJK display names at start, after space, and after newline", () => {
    expect(extractMentionPrefix("@主管", 3)).toEqual({ start: 0, prefix: "主管" });
    expect(extractMentionPrefix("你好 @代码主管", 8)).toEqual({ start: 3, prefix: "代码主管" });
    expect(extractMentionPrefix("第一行\n@林薇", 7)).toEqual({ start: 4, prefix: "林薇" });
    expect(extractMentionPrefix("@", 1)).toEqual({ start: 0, prefix: "" });
  });

  it("matches ASCII/mixed names and ignores email-like mid-word @", () => {
    expect(extractMentionPrefix("hi @alice_01", 12)).toEqual({ start: 3, prefix: "alice_01" });
    expect(extractMentionPrefix("test@example", 12)).toBeNull();
    expect(extractMentionPrefix("@主管 后面", 6)).toBeNull();
  });
});

describe("extractSlashQuery & filterSlashItems", () => {
  it("detects / triggers at start, after whitespace, or after newline", () => {
    expect(extractSlashQuery("/", 1)).toEqual({ start: 0, query: "" });
    expect(extractSlashQuery("/rev", 4)).toEqual({ start: 0, query: "rev" });
    expect(extractSlashQuery("帮我 /fix", 7)).toEqual({ start: 3, query: "fix" });
    expect(extractSlashQuery("https://example.com/a", 21)).toBeNull();
  });

  it("filters built-in commands and templates by command, title, or description", () => {
    const cmds = filterSlashItems("commands", "rev", DEFAULT_PROMPT_TEMPLATES);
    expect(cmds.map((c) => c.command)).toEqual(["/review", "/fix"]);

    const explain = filterSlashItems("commands", "explain", DEFAULT_PROMPT_TEMPLATES);
    expect(explain.map((c) => c.command)).toEqual(["/explain"]);

    const proj = filterSlashItems("commands", "project", DEFAULT_PROMPT_TEMPLATES);
    expect(proj.map((c) => c.action)).toEqual(["focus_project"]);

    const tpls = filterSlashItems("templates", "总结", DEFAULT_PROMPT_TEMPLATES);
    expect(tpls.length).toBe(1);
    expect(tpls[0].command).toBe("/summarize");
  });
});

describe("prompt templates CRUD & interpolation", () => {
  it("creates, updates, and deletes prompt templates", () => {
    const base = DEFAULT_PROMPT_TEMPLATES.map((t) => ({ ...t }));
    const added = upsertPromptTemplate(base, {
      title: "安全审计",
      command: "/audit",
      description: "检查权限与注入风险",
      body: "请审查 {{project}} 的权限校验",
    });
    expect(added.length).toBe(base.length + 1);
    const created = added[added.length - 1];
    expect(created.command).toBe("audit");

    const updated = upsertPromptTemplate(added, {
      id: created.id,
      title: "安全审计 v2",
      command: "sec",
      description: "更新说明",
      body: "请审查 {{project}} 的认证与权限",
    });
    expect(updated.length).toBe(added.length);
    expect(updated.find((t) => t.id === created.id)?.title).toBe("安全审计 v2");

    const removed = deletePromptTemplate(updated, created.id);
    expect(removed.length).toBe(base.length);
  });

  it("interpolates template variables with fallbacks", () => {
    expect(
      renderTemplateBody("{{reviewer}} 审查 {{project}}，{{coder}} 修复", {
        project: "chat-app",
        coder: "开发工程师",
      }),
    ).toBe("Reviewer 审查 chat-app，开发工程师 修复");
  });
});

describe("cleanAiContext, capReferencedMessages & aiContextChips", () => {
  it("returns null when empty and strips invalid permission policy / duplicate refs", () => {
    expect(cleanAiContext({})).toBeNull();
    expect(cleanAiContext({ project_id: "   ", referenced_message_ids: ["", " "] })).toBeNull();

    const cleaned = cleanAiContext({
      project_id: " p1 ",
      project_name: " chat-app ",
      model_override: " claude-3.7-sonnet ",
      thinking_level: "high",
      permission_policy: "invalid" as unknown as "ask",
      referenced_message_ids: ["m1", "m2", "m1", "  "],
    });
    expect(cleaned).toEqual({
      project_id: "p1",
      project_name: "chat-app",
      model_override: "claude-3.7-sonnet",
      thinking_level: "high",
      referenced_message_ids: ["m1", "m2"],
    });
  });

  it("caps referenced messages at 20 and skips tombstones/optimistic IDs", () => {
    const raw = [
      makeMsg("client:temp"),
      makeMsg("local:temp"),
      makeMsg("deleted", { deleted_at: "2026-06-01T12:01:00Z" }),
      ...Array.from({ length: 25 }, (_, i) => makeMsg(`m-${i + 1}`)),
    ];
    const { items, capped } = capReferencedMessages(raw);
    expect(capped).toBe(true);
    expect(items.length).toBe(MAX_AI_REFERENCED_MESSAGES);
    expect(items[0].id).toBe("m-1");
    expect(items[19].id).toBe("m-20");

    const cleaned = cleanAiContext({
      referenced_message_ids: Array.from({ length: 30 }, (_, i) => `m-${i}`),
    });
    expect(cleaned?.referenced_message_ids?.length).toBe(MAX_AI_REFERENCED_MESSAGES);
  });

  it("formats compact readable chips for message bubbles", () => {
    expect(
      aiContextChips({
        project_name: "chat-app",
        identity_name: "Reviewer",
        model_override: "claude-3.7-sonnet",
        thinking_level: "high",
        permission_policy: "auto_read",
        referenced_message_ids: ["m1", "m2"],
      }),
    ).toEqual([
      "项目: chat-app",
      "身份: Reviewer",
      "模型: claude-3.7-sonnet",
      "思考: 高",
      "权限: 自动允许只读",
      "引用 2 条消息",
    ]);
  });
});

describe("resolveSlashReplacementRange & scoped prompt template storage", () => {
  it("recomputes slash trigger range at current caret and rejects caret outside trigger", () => {
    const text = "备注 /review";
    // 光标在 /review 末尾 → 返回 [3, 10]
    expect(resolveSlashReplacementRange(text, text.length)).toEqual({ start: 3, end: 10 });
    // 按 Home 移到行首（caret=0）或移到指令前（caret=2）→ 返回 null，不得应用旧选项
    expect(resolveSlashReplacementRange(text, 0)).toBeNull();
    expect(resolveSlashReplacementRange(text, 2)).toBeNull();
  });

  it("isolates custom templates by server scope and userId", () => {
    const storage = memStorage();
    const scopeA_u1 = { scope: "srv-a", userId: "u1", storage };
    const scopeA_u2 = { scope: "srv-a", userId: "u2", storage };
    const scopeB_u1 = { scope: "srv-b", userId: "u1", storage };

    const init = loadPromptTemplates(scopeA_u1);
    const updated = upsertPromptTemplate(
      init,
      { title: "仅 A服 u1 可见", command: "onlya", body: "test body" },
      scopeA_u1,
    );
    expect(storage.raw.has(promptTemplatesKey("srv-a", "u1"))).toBe(true);
    expect(loadPromptTemplates(scopeA_u1).length).toBe(updated.length);
    // 同服不同账号、同账号不同服都互不可见
    expect(loadPromptTemplates(scopeA_u2).length).toBe(DEFAULT_PROMPT_TEMPLATES.length);
    expect(loadPromptTemplates(scopeB_u1).length).toBe(DEFAULT_PROMPT_TEMPLATES.length);
  });

  it("buildAskSupervisorDraft persists @supervisor mention in group drafts so conv switches keep wakeup", () => {
    // 群聊点主管自己的消息或普通消息：草稿都带 @supervisor_bot，切走再切回丢掉 replyingTo 仍可唤醒
    expect(buildAskSupervisorDraft("", "supervisor_bot")).toBe(
      "@supervisor_bot 请结合这条消息帮我分析/说明：",
    );
    expect(buildAskSupervisorDraft("帮我核对下边界", "supervisor_bot")).toBe(
      "@supervisor_bot 帮我核对下边界",
    );
    // 已有 @supervisor_bot 不重复拼接
    expect(buildAskSupervisorDraft("@supervisor_bot 已有草稿", "supervisor_bot")).toBe(
      "@supervisor_bot 已有草稿",
    );
    // 私聊无需 @ 前缀
    expect(buildAskSupervisorDraft("", undefined)).toBe("请结合这条消息帮我分析/说明：");
    // 已有 4000 字草稿或追加 @主管 后超过 4000 字：保留原草稿，不得改成超长消息
    const draft4000 = "a".repeat(MAX_CHAT_MESSAGE_CHARS);
    expect(buildAskSupervisorDraft(draft4000, "supervisor_bot")).toBe(draft4000);
    const draft3990 = "b".repeat(MAX_CHAT_MESSAGE_CHARS - 10);
    expect(buildAskSupervisorDraft(draft3990, "supervisor_bot")).toBe(draft3990);
    // 刚好能放下 @supervisor_bot （16 字符）时正常补全
    const draftExact = "c".repeat(MAX_CHAT_MESSAGE_CHARS - "@supervisor_bot ".length);
    const exactResult = buildAskSupervisorDraft(draftExact, "supervisor_bot");
    expect(exactResult).toBe(`@supervisor_bot ${draftExact}`);
    expect(Array.from(exactResult).length).toBe(MAX_CHAT_MESSAGE_CHARS);
  });

  it("buildSummarizeSelectedDraft preserves existing draft and respects 4000-char limit", () => {
    // 空草稿：填充默认总结提示（群聊带 @主管，私聊不带）
    expect(buildSummarizeSelectedDraft("", 3, "supervisor_bot")).toBe(
      "@supervisor_bot 请总结以上 3 条消息的核心结论、关键风险与后续待办。",
    );
    expect(buildSummarizeSelectedDraft("   ", 2, undefined)).toBe(
      "请总结以上 2 条消息的核心结论、关键风险与后续待办。",
    );
    // 已有非空草稿：保留原文不覆盖，群聊未 @ 时补 @主管，已有 @ 时不重复
    expect(buildSummarizeSelectedDraft("重点帮我看性能风险", 4, "supervisor_bot")).toBe(
      "@supervisor_bot 重点帮我看性能风险",
    );
    expect(buildSummarizeSelectedDraft("@supervisor_bot 重点看风险", 4, "supervisor_bot")).toBe(
      "@supervisor_bot 重点看风险",
    );
    expect(buildSummarizeSelectedDraft("已有私聊草稿", 4, undefined)).toBe("已有私聊草稿");
    // 已有草稿接近/达到 4000 字符上限：保留原草稿不超长，并明确标记 mentionOmittedForLimit 与所需空间
    const draft4000 = "x".repeat(MAX_CHAT_MESSAGE_CHARS);
    expect(buildSummarizeSelectedDraft(draft4000, 5, "supervisor_bot")).toBe(draft4000);
    const overPlan = planSummarizeSelectedDraft(draft4000, 5, "supervisor_bot");
    expect(overPlan).toEqual({
      text: draft4000,
      mentionOmittedForLimit: true,
      charsNeeded: "@supervisor_bot ".length,
    });
    const nearPlan = planSummarizeSelectedDraft(
      "y".repeat(MAX_CHAT_MESSAGE_CHARS - 5),
      5,
      "supervisor_bot",
    );
    expect(nearPlan).toEqual({
      text: "y".repeat(MAX_CHAT_MESSAGE_CHARS - 5),
      mentionOmittedForLimit: true,
      charsNeeded: "@supervisor_bot ".length - 5,
    });
    // 已有完整 @supervisor_bot 时即使满 4000 字也无需额外空间
    const draft4000WithMention = `@supervisor_bot ${"z".repeat(MAX_CHAT_MESSAGE_CHARS - "@supervisor_bot ".length)}`;
    expect(planSummarizeSelectedDraft(draft4000WithMention, 5, "supervisor_bot")).toEqual({
      text: draft4000WithMention,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
    });
  });

  it("hasExactMention matches full username token only (never prefix collisions like @bot_admin)", () => {
    expect(hasExactMention("@bot 请看下", "bot")).toBe(true);
    expect(hasExactMention("请@bot帮我总结", "bot")).toBe(true);
    expect(hasExactMention("结尾 @bot", "bot")).toBe(true);
    expect(hasExactMention("@bot, 帮我看下", "bot")).toBe(true);
    // 前缀碰撞：@bot_admin / @bot2 / 大小写不同均不算完整匹配 @bot
    expect(hasExactMention("@bot_admin 请看下", "bot")).toBe(false);
    expect(hasExactMention("@bot2 请看下", "bot")).toBe(false);
    expect(hasExactMention("@Bot 请看下", "bot")).toBe(false);
    // 草稿中只有 @bot_admin 时，批量总结与问主管仍必须补加 @bot
    expect(planSummarizeSelectedDraft("@bot_admin 已看过", 2, "bot")).toEqual({
      text: "@bot @bot_admin 已看过",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "bot",
      autoMentionStart: 0,
    });
    expect(planAskSupervisorDraft("@bot_admin 已看过", "bot")).toEqual({
      text: "@bot @bot_admin 已看过",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "bot",
      autoMentionStart: 0,
    });
    // 满 4000 字且只含 @bot_admin 时，必须判定缺少 @bot 并提示需留出空间
    const longPrefixCollision = `@bot_admin ${"a".repeat(MAX_CHAT_MESSAGE_CHARS - "@bot_admin ".length)}`;
    expect(planSummarizeSelectedDraft(longPrefixCollision, 2, "bot")).toEqual({
      text: longPrefixCollision,
      mentionOmittedForLimit: true,
      charsNeeded: "@bot ".length,
    });
  });

  it("planMentionedDraft uses trim-aware send-time length at the 4000-char boundary", () => {
    const body3984 = "a".repeat(MAX_CHAT_MESSAGE_CHARS - "@supervisor_bot ".length);
    // 3984 正文 + 尾随空格：trim 后正好 4000 字符，允许补 @supervisor_bot 并保留原草稿
    const withTrailingSpace = `${body3984} `;
    const trailingPlan = planSummarizeSelectedDraft(withTrailingSpace, 3, "supervisor_bot");
    expect(trailingPlan).toEqual({
      text: `@supervisor_bot ${withTrailingSpace}`,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "supervisor_bot",
      autoMentionStart: 0,
    });
    expect(Array.from(trailingPlan.text.trim()).length).toBe(MAX_CHAT_MESSAGE_CHARS);

    // 3984 正文 + 前导/尾随空白：折叠前导空白后 trim 仍正好 4000 字符，允许补 @supervisor_bot
    const withLeadingAndTrailing = `  ${body3984}  `;
    const leadTrailPlan = planAskSupervisorDraft(withLeadingAndTrailing, "supervisor_bot");
    expect(leadTrailPlan).toEqual({
      text: `@supervisor_bot ${body3984}  `,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "supervisor_bot",
      autoMentionStart: 0,
    });
    expect(Array.from(leadTrailPlan.text.trim()).length).toBe(MAX_CHAT_MESSAGE_CHARS);

    // 3985 正文 + 尾随空白：trim 后超出 1 字，charsNeeded 按 trim 后精确提示 1 字（非含尾随空格的 3 字）
    const overByOneWithSpaces = `${body3984}b  `;
    expect(planSummarizeSelectedDraft(overByOneWithSpaces, 3, "supervisor_bot")).toEqual({
      text: overByOneWithSpaces,
      mentionOmittedForLimit: true,
      charsNeeded: 1,
    });
  });

  it("toDraftAiReplyTarget & resolveDraftReplyTarget recover supervisor reply target across conv switches", () => {
    const supMsg = makeMsg("sup-m1", {
      conversation_id: "g1",
      seq: 18,
      sender_id: "sup-1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "请核对并发锁",
    });
    const saved = toDraftAiReplyTarget(supMsg);
    // 切回会话且该消息在已加载列表中：直接复用实时对象
    const updatedLive = { ...supMsg, content: "请核对并发锁（已编辑）" };
    expect(resolveDraftReplyTarget(saved, [updatedLive])).toBe(updatedLive);
    // 切回会话但该历史消息尚未加载在当前页：仍能还原可发送的回复目标
    const fallback = resolveDraftReplyTarget(saved, []);
    expect(fallback.id).toBe("sup-m1");
    expect(fallback.conversation_id).toBe("g1");
    expect(fallback.sender_id).toBe("sup-1");
    expect(fallback.sender_name).toBe("架构主管");
    expect(fallback.content).toBe("请核对并发锁");
  });

  it("planPendingAiAction tracks remaining chars until user trims draft and can apply preserved selection", () => {
    const pendingBatch = {
      kind: "summarize_selected" as const,
      mention_username: "supervisor_bot",
      items: [
        { id: "m1", sender_name: "Alice", content: "消息 1" },
        { id: "m2", sender_name: "Bob", content: "消息 2" },
      ],
    };
    const overDraft = "x".repeat(MAX_CHAT_MESSAGE_CHARS - 2);
    const blocked = planPendingAiAction(pendingBatch, overDraft);
    expect(blocked.mentionOmittedForLimit).toBe(true);
    expect(blocked.charsNeeded).toBe("@supervisor_bot ".length - 2);

    // 用户删减足够字数后，无需重新多选即可直接恢复应用
    const trimmedDraft = "x".repeat(MAX_CHAT_MESSAGE_CHARS - "@supervisor_bot ".length);
    const ready = planPendingAiAction(pendingBatch, trimmedDraft);
    expect(ready).toEqual({
      text: `@supervisor_bot ${trimmedDraft}`,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "supervisor_bot",
      autoMentionStart: 0,
    });

    // 若用户清空了草稿，继续应用会直接生成默认总结提示
    const emptyReady = planPendingAiAction(pendingBatch, "");
    expect(emptyReady).toEqual({
      text: "@supervisor_bot 请总结以上 2 条消息的核心结论、关键风险与后续待办。",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "supervisor_bot",
      autoMentionStart: 0,
    });
  });

  it("shouldClearSavedAiReplyForTarget only clears AI-saved replies targeting a different supervisor", () => {
    const savedSupA = toDraftAiReplyTarget(
      makeMsg("sup-a-m1", {
        conversation_id: "g1",
        seq: 10,
        sender_id: "sup-a",
        sender_username: "sup_a",
        sender_name: "主管 A",
        content: "A 的回复",
      }),
    );
    // 多主管群切换：旧 AI 快捷动作保存了主管 A 的回复，随后批量改选主管 B -> 必须清理
    expect(
      shouldClearSavedAiReplyForTarget(savedSupA, { bot_user_id: "sup-b", username: "sup_b" }),
    ).toBe(true);
    // 仅知新目标用户名（如 pending_action 恢复）且与主管 A 不同 -> 必须清理
    expect(shouldClearSavedAiReplyForTarget(savedSupA, { username: "sup_b" })).toBe(true);
    // 同一主管（按 ID 或按忽略大小写的用户名匹配）-> 保留，不误清
    expect(
      shouldClearSavedAiReplyForTarget(savedSupA, { bot_user_id: "sup-a", username: "sup_a" }),
    ).toBe(false);
    expect(shouldClearSavedAiReplyForTarget(savedSupA, { username: "SUP_A" })).toBe(false);
    // 用户主动设置的普通回复（draft.ai.reply_to 为空）-> 绝不清理
    expect(
      shouldClearSavedAiReplyForTarget(undefined, { bot_user_id: "sup-b", username: "sup_b" }),
    ).toBe(false);
    expect(
      shouldClearSavedAiReplyForTarget(null, { bot_user_id: "sup-b", username: "sup_b" }),
    ).toBe(false);
    // 未提供新目标主管 -> 不误清
    expect(shouldClearSavedAiReplyForTarget(savedSupA, null)).toBe(false);
    expect(shouldClearSavedAiReplyForTarget(savedSupA, {})).toBe(false);
  });

  it("toDraftAiReplyTarget generates a unique selection_id for repeated selections of the same message", () => {
    const supMsg = makeMsg("sup-m1", {
      conversation_id: "g1",
      seq: 18,
      sender_id: "sup-1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "请核对并发锁",
    });
    const first = toDraftAiReplyTarget(supMsg);
    const second = toDraftAiReplyTarget(supMsg);
    expect(first.selection_id).toBeTruthy();
    expect(second.selection_id).toBeTruthy();
    expect(first.selection_id).not.toBe(second.selection_id);
  });

  it("filterPendingAiItems drops loaded recalled/unselectable messages while preserving unloaded history IDs", () => {
    const loadedMsgs: MessageView[] = [
      makeMsg("m-valid", { content: "正常消息" }),
      makeMsg("m-recalled", { content: "", deleted_at: "2026-12-09T00:00:00Z" }),
      makeMsg("m-poll", { kind: "poll", content: "投票" }),
    ];
    const items = [
      { id: "m-valid", sender_name: "Alice", content: "正常消息" },
      { id: "m-recalled", sender_name: "Bob", content: "已被撤回" },
      { id: "m-poll", sender_name: "Carol", content: "投票" },
      { id: "m-unloaded", sender_name: "Dave", content: "更早分页的历史消息" },
      { id: "client:tmp-1", sender_name: "Eve", content: "乐观发送中" },
      { id: "local:tmp-2", sender_name: "Eve", content: "本机临时消息" },
    ];

    // 返回多选：过滤掉已撤回、poll 与 client:/local:，保留已加载有效消息和尚未分页加载的历史 ID
    const forMulti = filterPendingAiItems(items, loadedMsgs, { forMultiSelect: true });
    expect(forMulti.map((x) => x.id)).toEqual(["m-valid", "m-unloaded"]);

    // 直接应用（非多选）：同样过滤已撤回与 client:/local:，保留有效与未加载历史 ID
    const forApply = filterPendingAiItems(items, loadedMsgs);
    expect(forApply.map((x) => x.id)).toEqual(["m-valid", "m-poll", "m-unloaded"]);

    // 全部已撤回 -> 返回空数组，便于调用方清理 pendingAiAction 并给出提示
    const allRecalled = filterPendingAiItems(
      [{ id: "m-recalled", sender_name: "Bob", content: "已被撤回" }],
      loadedMsgs,
      { forMultiSelect: true },
    );
    expect(allRecalled).toEqual([]);
  });

  it("shouldClearReplyAfterSend clears both draft.ai.reply_to and UI replyingTo after switch-away and switch-back during async send", () => {
    const supMsgInList = makeMsg("sup-m1", {
      conversation_id: "g1",
      seq: 18,
      sender_id: "sup-1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "请核对并发锁",
    });
    // 1. 用户点「问主管」并开始异步附件发送（假设发送开始时 rt0 与后续恢复的列表对象不是同一个引用）
    const savedAtSend = toDraftAiReplyTarget(supMsgInList);
    let drafts = mergeDraftAi({}, "g1", {
      reply_to: savedAtSend,
      referenced_messages: [{ id: supMsgInList.id, sender_name: supMsgInList.sender_name, content: supMsgInList.content }],
    });
    const rt0: MessageView = { ...supMsgInList };
    const sentReply = { id: savedAtSend.id, selection_id: savedAtSend.selection_id };

    // 2. 上传结束前用户切到其他会话再切回 g1（未重新选择回复）：从 msgs 恢复出不同的 MessageView 引用，但 draft.ai.reply_to 仍是同一次 selection_id
    const refreshedList = [supMsgInList];
    const restoredReplyingTo = resolveDraftReplyTarget(drafts.g1!.ai!.reply_to!, refreshedList);
    expect(restoredReplyingTo).toBe(supMsgInList);
    expect(restoredReplyingTo).not.toBe(rt0);

    // 3. 异步发送完成：先按 selection_id 判断是否清理 UI replyingTo，再清理草稿中的本次引用与 reply_to
    const clearUi = shouldClearReplyAfterSend({
      convId: "g1",
      sentReplyingTo: rt0,
      sentReply,
      curReplyingTo: restoredReplyingTo,
      curSavedReply: drafts.g1?.ai?.reply_to,
    });
    drafts = clearSentAiRefs(drafts, "g1", [supMsgInList.id], sentReply);
    const nextReplyingTo = clearUi ? null : restoredReplyingTo;

    expect(clearUi).toBe(true);
    expect(nextReplyingTo).toBeNull();
    expect(drafts.g1?.ai?.reply_to).toBeUndefined();
  });

  it("shouldClearReplyAfterSend preserves both draft.ai.reply_to and UI replyingTo when user re-clicks 问主管 on the same message during upload", () => {
    const supMsg = makeMsg("sup-m1", {
      conversation_id: "g1",
      seq: 18,
      sender_id: "sup-1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "请核对并发锁",
    });
    // 1. 第一次点「问主管」并开始异步附件发送（UI replyingTo 直接持有 supMsg，不依赖对象拷贝技巧）
    const firstSaved = toDraftAiReplyTarget(supMsg);
    let drafts = mergeDraftAi({}, "g1", {
      reply_to: firstSaved,
      referenced_messages: [{ id: supMsg.id, sender_name: supMsg.sender_name, content: supMsg.content }],
    });
    const rt0 = supMsg;
    const sentReply = { id: firstSaved.id, selection_id: firstSaved.selection_id };

    // 2. 上传期间用户再次对同一条主管消息点「问主管」：产生新的 selection_id，UI replyingTo 仍是同一个 supMsg 对象引用
    const secondSaved = toDraftAiReplyTarget(supMsg);
    expect(secondSaved.selection_id).not.toBe(firstSaved.selection_id);
    drafts = mergeDraftAi(drafts, "g1", { reply_to: secondSaved });
    const curReplyingTo = supMsg;
    expect(curReplyingTo).toBe(rt0);

    // 3. 上一条在途发送完成：草稿 reply_to 与 UI replyingTo 都必须保留
    const clearUi = shouldClearReplyAfterSend({
      convId: "g1",
      sentReplyingTo: rt0,
      sentReply,
      curReplyingTo,
      curSavedReply: drafts.g1?.ai?.reply_to,
    });
    drafts = clearSentAiRefs(drafts, "g1", [supMsg.id], sentReply);
    const nextReplyingTo = clearUi ? null : curReplyingTo;

    expect(clearUi).toBe(false);
    expect(nextReplyingTo).toBe(supMsg);
    expect(drafts.g1?.ai?.reply_to).toEqual(secondSaved);
  });

  it("shouldClearReplyAfterSend preserves normal non-AI reply semantics and protects against mid-upload reply mode switches", () => {
    const m1 = makeMsg("m1", { conversation_id: "g1" });
    const m2 = makeMsg("m2", { conversation_id: "g1" });

    // 普通非 AI 回复（无 sentReply）：沿用 curReplyingTo === sentReplyingTo
    expect(
      shouldClearReplyAfterSend({
        convId: "g1",
        sentReplyingTo: m1,
        sentReply: undefined,
        curReplyingTo: m1,
        curSavedReply: undefined,
      }),
    ).toBe(true);
    expect(
      shouldClearReplyAfterSend({
        convId: "g1",
        sentReplyingTo: m1,
        sentReply: undefined,
        curReplyingTo: m2,
        curSavedReply: undefined,
      }),
    ).toBe(false);

    // 普通非 AI 回复发送期间，用户对同一条消息点「问主管」产生新 savedReply -> 不误清
    const newAiSaved = toDraftAiReplyTarget(m1);
    expect(
      shouldClearReplyAfterSend({
        convId: "g1",
        sentReplyingTo: m1,
        sentReply: undefined,
        curReplyingTo: m1,
        curSavedReply: newAiSaved,
      }),
    ).toBe(false);

    // AI 回复发送期间，用户改为普通「回复」同一条消息（清掉了 draft.ai.reply_to）-> 不误清
    expect(
      shouldClearReplyAfterSend({
        convId: "g1",
        sentReplyingTo: m1,
        sentReply: { id: m1.id, selection_id: newAiSaved.selection_id },
        curReplyingTo: m1,
        curSavedReply: undefined,
      }),
    ).toBe(false);
  });

  it("stripLeadingAutoMention removes only the leading auto-added @mention and preserves hand-written mentions in body", () => {
    // 仅移除行首自动添加的 @username（允许前导水平空白与换行）
    expect(stripLeadingAutoMention("@sup_a 帮我核对下边界", "sup_a")).toBe("帮我核对下边界");
    expect(stripLeadingAutoMention("  @sup_a 帮我核对下边界", "sup_a")).toBe("帮我核对下边界");
    expect(stripLeadingAutoMention("@sup_a\n请看下", "sup_a")).toBe("请看下");
    expect(stripLeadingAutoMention("@sup_a ", "sup_a")).toBe("");
    // 草稿同时包含开头自动提及与正文中用户手写的同名/异名 @提及：仅删开头自动提及，完整保留正文手写内容
    expect(stripLeadingAutoMention("@qa 请对比 @qa 的结论", "qa")).toBe("请对比 @qa 的结论");
    expect(stripLeadingAutoMention("@sup_a 请对比 @qa 的结论", "sup_a")).toBe("请对比 @qa 的结论");
    expect(stripLeadingAutoMention("@sup_a @alice 帮我看下", "sup_a")).toBe("@alice 帮我看下");
    // 句中或行尾的手写 @提及绝不删除
    expect(stripLeadingAutoMention("请对比 @qa 的结论", "qa")).toBe("请对比 @qa 的结论");
    expect(stripLeadingAutoMention("第一行\n@qa 请看下", "qa")).toBe("第一行\n@qa 请看下");
    // 精确匹配：绝不误删前缀碰撞或大小写不同的 @mention
    expect(stripLeadingAutoMention("@bot_admin 帮我看下", "bot")).toBe("@bot_admin 帮我看下");
    expect(stripLeadingAutoMention("@bot2 帮我看下", "bot")).toBe("@bot2 帮我看下");
    expect(stripLeadingAutoMention("@Bot 帮我看下", "bot")).toBe("@Bot 帮我看下");
  });

  it("preserves user hand-written @mentions while replacing only tracked auto-mentions when switching supervisors", () => {
    // 1. 用户纯手写「请对比 @qa 的结论」（无自动提及），点「问主管」选另一位主管 @dev：保留手写 @qa
    expect(planAskSupervisorDraft("请对比 @qa 的结论", "dev")).toEqual({
      text: "@dev 请对比 @qa 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
    });
    // 用户手写在句首的「@qa 请对比下结论」（无自动提及），切到 @dev 不静默删除手写 @qa；
    // 再从 @dev 切到 @ops 时，仅替换刚刚自动添加的 @dev，手写 @qa 仍完好保留
    const afterDev = planAskSupervisorDraft("@qa 请对比下结论", "dev", MAX_CHAT_MESSAGE_CHARS, undefined);
    expect(afterDev).toEqual({
      text: "@dev @qa 请对比下结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
    });
    expect(
      planAskSupervisorDraft(afterDev.text, "ops", MAX_CHAT_MESSAGE_CHARS, afterDev.autoMentionUsername),
    ).toEqual({
      text: "@ops @qa 请对比下结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "ops",
      autoMentionStart: 0,
    });

    // 2. 草稿同时包含开头自动提及 @qa 与正文手写提及 @qa：切换到 @dev 时只替换开头自动提及，保留手写 @qa
    expect(
      planAskSupervisorDraft("@qa 请对比 @qa 的结论", "dev", MAX_CHAT_MESSAGE_CHARS, "qa"),
    ).toEqual({
      text: "@dev 请对比 @qa 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
    });
    // 批量「AI 总结」同理：草稿同时有开头自动提及 @sup_a 与正文手写 @qa，切到 @dev 时只替换 @sup_a
    expect(
      planSummarizeSelectedDraft("@sup_a 请对比 @qa 的结论", 3, "dev", MAX_CHAT_MESSAGE_CHARS, "sup_a"),
    ).toEqual({
      text: "@dev 请对比 @qa 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
    });

    // 3. 草稿有开头自动提及 @sup_a，正文手写了新目标 @dev：移除旧自动提及 @sup_a，不重复添加 @dev，
    //    且不把用户手写的 @dev 标为 autoMentionUsername，避免下次切到 @ops 时误删手写 @dev
    const switchedToHandWrittenTarget = planAskSupervisorDraft(
      "@sup_a 请对比 @dev 的结论",
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      "sup_a",
    );
    expect(switchedToHandWrittenTarget).toEqual({
      text: "请对比 @dev 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
    });
    expect(
      planAskSupervisorDraft(
        switchedToHandWrittenTarget.text,
        "ops",
        MAX_CHAT_MESSAGE_CHARS,
        switchedToHandWrittenTarget.autoMentionUsername,
      ),
    ).toEqual({
      text: "@ops 请对比 @dev 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "ops",
      autoMentionStart: 0,
    });

    // 4. 草稿仅剩旧的自动 @sup_a + 空白：切换后按空草稿填充默认提示
    expect(
      planAskSupervisorDraft("@sup_a   ", "sup_b", MAX_CHAT_MESSAGE_CHARS, "sup_a"),
    ).toEqual({
      text: "@sup_b 请结合这条消息帮我分析/说明：",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
    });
    expect(
      planSummarizeSelectedDraft("@sup_a", 3, "sup_b", MAX_CHAT_MESSAGE_CHARS, "sup_a"),
    ).toEqual({
      text: "@sup_b 请总结以上 3 条消息的核心结论、关键风险与后续待办。",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
    });
  });

  it("handles 4000-char limit and pending_action accurately when replacing a tracked auto-mention", () => {
    // 1. 等长替换：4000 字草稿中含自动添加的 @sup_a ，切换至等长 @sup_b 后刚好 4000 字，无需触发超限
    const bodyForEqual = "x".repeat(MAX_CHAT_MESSAGE_CHARS - "@sup_a ".length);
    const fullWithSupA = `@sup_a ${bodyForEqual}`;
    expect(Array.from(fullWithSupA).length).toBe(MAX_CHAT_MESSAGE_CHARS);
    expect(
      planAskSupervisorDraft(fullWithSupA, "sup_b", MAX_CHAT_MESSAGE_CHARS, "sup_a"),
    ).toEqual({
      text: `@sup_b ${bodyForEqual}`,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
    });

    // 2. 短换长超限：草稿 4000 字含自动 @a （3 字），切换到 @supervisor_beta （17 字）仅超 14 字而非 17 字；
    //    同时返回的 text 已剥离开头自动 @a，且 autoMentionUsername 为 undefined
    const body3997 = "y".repeat(MAX_CHAT_MESSAGE_CHARS - "@a ".length);
    const fullWithShortSupA = `@a ${body3997}`;
    const overPlan = planAskSupervisorDraft(
      fullWithShortSupA,
      "supervisor_beta",
      MAX_CHAT_MESSAGE_CHARS,
      "a",
    );
    expect(overPlan).toEqual({
      text: body3997,
      mentionOmittedForLimit: true,
      charsNeeded: "@supervisor_beta ".length - "@a ".length,
    });
    expect(hasExactMention(overPlan.text, "a")).toBe(false);

    // 3. pending_action 恢复：扣除移除开头自动 @a 释放的空间，用户删减 14 字后即可立即应用并替换为 @supervisor_beta
    const pendingBatch = {
      kind: "summarize_selected" as const,
      mention_username: "supervisor_beta",
      items: [{ id: "m1", sender_name: "Alice", content: "消息 1" }],
    };
    expect(
      planPendingAiAction(pendingBatch, fullWithShortSupA, MAX_CHAT_MESSAGE_CHARS, "a"),
    ).toEqual({
      text: body3997,
      mentionOmittedForLimit: true,
      charsNeeded: 14,
    });
    const trimmedBy14 = `@a ${"y".repeat(body3997.length - 14)}`;
    const applied = planPendingAiAction(pendingBatch, trimmedBy14, MAX_CHAT_MESSAGE_CHARS, "a");
    expect(applied).toEqual({
      text: `@supervisor_beta ${"y".repeat(body3997.length - 14)}`,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "supervisor_beta",
      autoMentionStart: 0,
    });
    expect(Array.from(applied.text).length).toBe(MAX_CHAT_MESSAGE_CHARS);
    expect(hasExactMention(applied.text, "a")).toBe(false);
    expect(hasExactMention(applied.text, "supervisor_beta")).toBe(true);
  });

  it("detects handwritten conflicting supervisor mentions and only removes them on explicit user choice", () => {
    const groupSups = ["sup_a", "sup_b", "sup_c"];

    // 1. 草稿同时包含开头自动添加的 @sup_a 与正文中手写的 @sup_c：切换到 sup_b 时仅替换自动 @sup_a，
    //    保留手写 @sup_c 不静默改写，同时返回 conflictingHandwrittenMentions: ["sup_c"] 供 UI 显式提示
    const withAutoAAndHandC = planAskSupervisorDraft(
      "@sup_a 请对比 @sup_c 的方案",
      "sup_b",
      MAX_CHAT_MESSAGE_CHARS,
      "sup_a",
      groupSups,
    );
    expect(withAutoAAndHandC).toEqual({
      text: "@sup_b 请对比 @sup_c 的方案",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["sup_c"],
    });

    // 2. 草稿同时包含开头自动添加的 @sup_a 与正文中手写的同名 @sup_a：切换到 sup_b 时仅替换开头自动 @sup_a，
    //    完整保留正文手写 @sup_a，并显式报告冲突 ["sup_a"]
    const withAutoAAndHandA = planSummarizeSelectedDraft(
      "@sup_a 请对比 @sup_a 的结论",
      3,
      "sup_b",
      MAX_CHAT_MESSAGE_CHARS,
      "sup_a",
      groupSups,
    );
    expect(withAutoAAndHandA).toEqual({
      text: "@sup_b 请对比 @sup_a 的结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["sup_a"],
    });

    // 3. 仅包含自动添加的 @sup_a（无手写冲突）：切换到 sup_b 后自动替换且无冲突提示
    const onlyAutoA = planAskSupervisorDraft(
      "@sup_a 请看下这个实现",
      "sup_b",
      MAX_CHAT_MESSAGE_CHARS,
      "sup_a",
      groupSups,
    );
    expect(onlyAutoA).toEqual({
      text: "@sup_b 请看下这个实现",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
    });
    expect(onlyAutoA.conflictingHandwrittenMentions).toBeUndefined();

    // 4. 精确匹配检测：忽略前缀碰撞（@sup_a_v2、@sup_a2、@SUP_A）与普通成员 @alice，去重并保留顺序
    expect(
      findConflictingSupervisorMentions(
        "@sup_b 请让 @alice 和 @sup_a_v2 @sup_a2 @SUP_A 参考 @sup_c 与 @sup_a",
        "sup_b",
        ["sup_a", "sup_b", "sup_c", "sup_a"],
      ),
    ).toEqual(["sup_a", "sup_c"]);
    expect(
      findConflictingSupervisorMentions("@sup_b @sup_a_v2 @alice 请看下", "sup_b", groupSups),
    ).toEqual([]);

    // 5. pending_action 恢复时同样检测手写冲突且绝不静默删改手写内容
    const pendingToB = {
      kind: "ask_supervisor" as const,
      mention_username: "sup_b",
      items: [{ id: "m1", sender_name: "Alice", content: "测试" }],
    };
    const pendingPlanned = planPendingAiAction(
      pendingToB,
      "@sup_a 请对比 @sup_c 的方案",
      MAX_CHAT_MESSAGE_CHARS,
      "sup_a",
      groupSups,
    );
    expect(pendingPlanned).toEqual({
      text: "@sup_b 请对比 @sup_c 的方案",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "sup_b",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["sup_c"],
    });

    // 6. 仅当用户显式确认「移除冲突 @」时调用 removeExactMentions：
    //    保留目标 @sup_b、普通成员 @alice、前缀碰撞与换行，精准移除指定冲突主管
    expect(removeExactMentions("@sup_b @sup_a 帮我看下", ["sup_a"])).toBe("@sup_b 帮我看下");
    expect(
      removeExactMentions(withAutoAAndHandC.text, withAutoAAndHandC.conflictingHandwrittenMentions!),
    ).toBe("@sup_b 请对比 的方案");
    expect(
      removeExactMentions("第一行 @sup_a\n@sup_c 第二行 @sup_a_v2 @alice", ["sup_a", "sup_c"]),
    ).toBe("第一行\n第二行 @sup_a_v2 @alice");
    expect(removeExactMentions("请@sup_a帮我看下", ["sup_a"])).toBe("请帮我看下");
  });

  it("在自动提及前补字后再切换主管：保留正文且只替换自动提及；位置无法确认时提示用户选择", () => {
    const st = memStorage();
    const groupSups = ["qa", "dev", "ops"];

    // 1. 快捷动作插入「@qa 请核对」并保存到草稿
    const initial = planAskSupervisorDraft("请核对", "qa", MAX_CHAT_MESSAGE_CHARS, undefined, groupSups);
    expect(initial).toEqual({
      text: "@qa 请核对",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "qa",
      autoMentionStart: 0,
    });
    let drafts = setDraftText({}, "g1", initial.text);
    drafts = mergeDraftAi(drafts, "g1", {
      auto_mention_username: initial.autoMentionUsername,
      auto_mention_start: initial.autoMentionStart,
    });

    // 2. 用户在自动提及前补上「补充：」，并经历草稿持久化重开
    drafts = setDraftText(drafts, "g1", "补充：@qa 请核对");
    writeDrafts(st, "srv", "u1", drafts);
    const reloaded = readDrafts(st, "srv", "u1");
    const tracked = getDraftAutoMention(reloaded.g1?.ai, reloaded.g1!.text);
    expect(tracked).toEqual({ username: "qa", start: 3 });

    // 3. 切换目标主管到 dev：完整保留前补的「补充：」与后文「请核对」，仅原位替换自动提及 @qa -> @dev，不再同时唤起两位主管
    const switchedToDev = planAskSupervisorDraft(
      reloaded.g1!.text,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      tracked,
      groupSups,
    );
    expect(switchedToDev).toEqual({
      text: "补充：@dev 请核对",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 3,
    });
    expect(switchedToDev.conflictingHandwrittenMentions).toBeUndefined();
    expect(hasExactMention(switchedToDev.text, "qa")).toBe(false);
    expect(hasExactMention(switchedToDev.text, "dev")).toBe(true);

    // 4. 若正文里还手写了其他或同名 @qa：切换主管只替换已跟踪位置的自动提及，保留手写 @qa 并提示冲突
    const withPrependedAndHandwritten = planSummarizeSelectedDraft(
      "补充：@qa 请核对并对比 @qa 的历史结论",
      2,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      { username: "qa", start: 3 },
      groupSups,
    );
    expect(withPrependedAndHandwritten).toEqual({
      text: "补充：@dev 请核对并对比 @qa 的历史结论",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 3,
      conflictingHandwrittenMentions: ["qa"],
    });

    // 5. 若正文里已经手写了新目标 @dev：切到 dev 时仅移除已跟踪位置的自动 @qa，不重复添加 @dev
    const switchedToExistingDev = planAskSupervisorDraft(
      "补充：@qa 请让 @dev 一起复核",
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      { username: "qa", start: 3 },
      groupSups,
    );
    expect(switchedToExistingDev).toEqual({
      text: "补充：请让 @dev 一起复核",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
    });

    // 6. 位置无法确认时（例如跨区间整体改写清除了自动标记）：不静默删除 @qa，而是通过 conflictingHandwrittenMentions 提示用户选择
    const unconfirmedDrafts = setDraftText(reloaded, "g1", "整段重写后的 @qa 新问题");
    const unconfirmedTracked = getDraftAutoMention(unconfirmedDrafts.g1?.ai, unconfirmedDrafts.g1!.text);
    expect(unconfirmedTracked).toBeUndefined();
    const unconfirmedSwitch = planAskSupervisorDraft(
      unconfirmedDrafts.g1!.text,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      unconfirmedTracked,
      groupSups,
    );
    expect(unconfirmedSwitch).toEqual({
      text: "@dev 整段重写后的 @qa 新问题",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["qa"],
    });
  });

  it("相邻同名提及（@qa @qa 说明）删掉第一个后切换主管不静默改写手写提及，删掉第二个则正常替换", () => {
    const groupSups = ["qa", "dev", "ops"];

    // 初始草稿：「@qa @qa 说明」，第一个 @qa 由系统添加，第二个 @qa 为用户手写
    let drafts = setDraftText({}, "g1", "@qa @qa 说明");
    drafts = mergeDraftAi(drafts, "g1", { auto_mention_username: "qa", auto_mention_start: 0 });

    // 1. 用户删掉第一个 @qa （带实际编辑范围 [0, 4) -> [0, 0)），剩下手写的「@qa 说明」
    const delFirstRange = resolveTextEditRange("@qa @qa 说明", "@qa 说明", { start: 0, end: 4 }, 0);
    const afterDelFirst = setDraftText(drafts, "g1", "@qa 说明", delFirstRange);
    expect(getDraftAutoMention(afterDelFirst.g1?.ai, afterDelFirst.g1!.text)).toBeUndefined();
    const switchAfterDelFirst = planAskSupervisorDraft(
      afterDelFirst.g1!.text,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      getDraftAutoMention(afterDelFirst.g1?.ai, afterDelFirst.g1!.text),
      groupSups,
    );
    // 绝不静默改写幸存的手写 @qa，保留内容并触发冲突提示由用户选择
    expect(switchAfterDelFirst).toEqual({
      text: "@dev @qa 说明",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["qa"],
    });

    // 2. 单凭新旧文本无法确认删的是哪一个（无 editRange）-> 同样不静默改写，保留内容并提示选择
    const afterAmbiguousDel = setDraftText(drafts, "g1", "@qa 说明");
    expect(getDraftAutoMention(afterAmbiguousDel.g1?.ai, afterAmbiguousDel.g1!.text)).toBeUndefined();
    const switchAfterAmbiguous = planAskSupervisorDraft(
      afterAmbiguousDel.g1!.text,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      getDraftAutoMention(afterAmbiguousDel.g1?.ai, afterAmbiguousDel.g1!.text),
      groupSups,
    );
    expect(switchAfterAmbiguous).toEqual({
      text: "@dev @qa 说明",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
      conflictingHandwrittenMentions: ["qa"],
    });

    // 3. 用户明确删掉第二个手写 @qa （带实际编辑范围 [4, 8) -> [4, 4)）-> 确认第一个自动提及幸存，切换时直接替换为 @dev
    const delSecondRange = resolveTextEditRange("@qa @qa 说明", "@qa 说明", { start: 4, end: 8 }, 4);
    const afterDelSecond = setDraftText(drafts, "g1", "@qa 说明", delSecondRange);
    const trackedSecond = getDraftAutoMention(afterDelSecond.g1?.ai, afterDelSecond.g1!.text);
    expect(trackedSecond).toEqual({ username: "qa", start: 0 });
    const switchAfterDelSecond = planAskSupervisorDraft(
      afterDelSecond.g1!.text,
      "dev",
      MAX_CHAT_MESSAGE_CHARS,
      trackedSecond,
      groupSups,
    );
    expect(switchAfterDelSecond).toEqual({
      text: "@dev 说明",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
      autoMentionUsername: "dev",
      autoMentionStart: 0,
    });
    expect(switchAfterDelSecond.conflictingHandwrittenMentions).toBeUndefined();
  });
});
