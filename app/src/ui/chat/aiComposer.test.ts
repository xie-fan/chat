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
  hasExactMention,
  loadPromptTemplates,
  planAskSupervisorDraft,
  planPendingAiAction,
  planSummarizeSelectedDraft,
  promptTemplatesKey,
  renderTemplateBody,
  resolveDraftReplyTarget,
  resolveSlashReplacementRange,
  shouldClearSavedAiReplyForTarget,
  toDraftAiReplyTarget,
  upsertPromptTemplate,
} from "./aiComposer";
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
    });
    expect(planAskSupervisorDraft("@bot_admin 已看过", "bot")).toEqual({
      text: "@bot @bot_admin 已看过",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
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
    });
    expect(Array.from(trailingPlan.text.trim()).length).toBe(MAX_CHAT_MESSAGE_CHARS);

    // 3984 正文 + 前导/尾随空白：折叠前导空白后 trim 仍正好 4000 字符，允许补 @supervisor_bot
    const withLeadingAndTrailing = `  ${body3984}  `;
    const leadTrailPlan = planAskSupervisorDraft(withLeadingAndTrailing, "supervisor_bot");
    expect(leadTrailPlan).toEqual({
      text: `@supervisor_bot ${body3984}  `,
      mentionOmittedForLimit: false,
      charsNeeded: 0,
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
    });

    // 若用户清空了草稿，继续应用会直接生成默认总结提示
    const emptyReady = planPendingAiAction(pendingBatch, "");
    expect(emptyReady).toEqual({
      text: "@supervisor_bot 请总结以上 2 条消息的核心结论、关键风险与后续待办。",
      mentionOmittedForLimit: false,
      charsNeeded: 0,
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
});
