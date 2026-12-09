import { describe, expect, it } from "vitest";
import {
  clearReuseOnAck,
  clearSentAiRefs,
  draftsKey,
  failReuseSend,
  getDraftAutoMention,
  mergeDraftAi,
  readDrafts,
  resolveTextEditRange,
  setDraftText,
  trackAutoMentionOnEdit,
  unsentRefMsgs,
  unsentText,
  writeDrafts,
  type DraftReuse,
} from "./drafts";
import { memStorage } from "./testStorage";

const A = "enc-a"; // 服务器分键段（真实值是 encodeURIComponent(规范化地址)）
const B = "enc-b";

function reuse(patch: Partial<DraftReuse> = {}): DraftReuse {
  return {
    attachment_id: "att1",
    file_name: "a.png",
    mime: "image/png",
    size: 10,
    kind: "image",
    conversation_id: "c1",
    ...patch,
  };
}

// ===== V2 P1-3 / T5：草稿键带服务器段 =====
describe("草稿持久化（localStorage chat_drafts:<enc(server)>:<userId>）", () => {
  it("写入→读回：同一会话草稿往返一致，键名按服务器+用户隔离", () => {
    const st = memStorage();
    writeDrafts(st, A, "u1", { c1: { text: "hello" }, c2: { text: "a\nb" } });
    // 无 reuse 的条目仍写旧格式纯文本（降级兼容）
    expect(st.raw.get(draftsKey(A, "u1"))).toBe('{"c1":"hello","c2":"a\\nb"}');
    expect(readDrafts(st, A, "u1")).toEqual({ c1: { text: "hello" }, c2: { text: "a\nb" } });
  });

  it("按用户隔离：u1 的草稿对 u2 不可见，互写不串", () => {
    const st = memStorage();
    writeDrafts(st, A, "u1", { c1: { text: "u1 draft" } });
    expect(readDrafts(st, A, "u2")).toEqual({});
    writeDrafts(st, A, "u2", { c1: { text: "u2 draft" } });
    expect(readDrafts(st, A, "u1")).toEqual({ c1: { text: "u1 draft" } });
    expect(readDrafts(st, A, "u2")).toEqual({ c1: { text: "u2 draft" } });
  });

  it("按服务器隔离：同一用户在 A/B 两服的草稿互不可见", () => {
    const st = memStorage();
    writeDrafts(st, A, "u1", { c1: { text: "draft on A" } });
    expect(readDrafts(st, B, "u1")).toEqual({});
    writeDrafts(st, B, "u1", { c1: { text: "draft on B" } });
    expect(readDrafts(st, A, "u1")).toEqual({ c1: { text: "draft on A" } });
    expect(readDrafts(st, B, "u1")).toEqual({ c1: { text: "draft on B" } });
  });

  it("损坏 JSON / 非对象值 → 按空处理", () => {
    for (const bad of ["{", "null", "[1,2]", '"str"', "42", "true"]) {
      const st = memStorage({ [draftsKey(A, "u1")]: bad });
      expect(readDrafts(st, A, "u1"), `input=${bad}`).toEqual({});
    }
  });

  it("读入时剔除非字符串/空条目；旧版纯文本格式照常解析", () => {
    const st = memStorage({
      [draftsKey(A, "u1")]: JSON.stringify({ a: 1, b: "x", c: "", d: null, e: {} }),
    });
    expect(readDrafts(st, A, "u1")).toEqual({ b: { text: "x" } });
  });

  it("storage 抛错不炸：读返回 {}，写静默失败", () => {
    const throwing = {
      getItem: () => { throw new Error("denied"); },
      setItem: () => { throw new Error("denied"); },
    };
    expect(readDrafts(throwing, A, "u1")).toEqual({});
    expect(() => writeDrafts(throwing, A, "u1", { c1: { text: "x" } })).not.toThrow();
  });
});

// ===== MM2：复用附件 chip 随草稿持久化 =====
describe("复用附件 chip（draft.reuse）", () => {
  it("带 reuse 的条目按对象写回，读回一致", () => {
    const st = memStorage();
    writeDrafts(st, A, "u1", { c1: { text: "", reuse: reuse() } });
    expect(readDrafts(st, A, "u1")).toEqual({ c1: { text: "", reuse: reuse() } });
    expect(readDrafts(st, A, "u1").c1.reuse?.attachment_id).toBe("att1");
  });

  it("reuse 字段形态不对被剔除", () => {
    const st = memStorage({
      [draftsKey(A, "u1")]: JSON.stringify({
        c1: { text: "t", reuse: { attachment_id: 1 } },
        c2: { reuse: reuse() },
      }),
    });
    const d = readDrafts(st, A, "u1");
    expect(d.c1).toEqual({ text: "t" });
    expect(d.c2.reuse?.attachment_id).toBe("att1");
  });

  it("failReuseSend：文字退回草稿、chip 标过期且清在途标记", () => {
    const d0 = { c1: { text: "", reuse: reuse({ pendingClientMsgId: "cm1" }) } };
    const d = failReuseSend(d0, "c1", "att1", "补发文字");
    expect(d.c1.text).toBe("补发文字");
    expect(d.c1.reuse?.expired).toBe(true);
    expect(d.c1.reuse?.pendingClientMsgId).toBeUndefined();
  });

  it("failReuseSend：已有文字时把发出内容拼回尾部；chip 不匹配时不误标", () => {
    const d0 = { c1: { text: "旧输入", reuse: reuse() } };
    const d = failReuseSend(d0, "c1", "other-att", "补发文字");
    expect(d.c1.text).toBe("旧输入\n补发文字");
    expect(d.c1.reuse?.expired).toBeUndefined();
  });

  it("clearReuseOnAck：成功发送才摘 chip，文字草稿不动", () => {
    const d0 = { c1: { text: "留着的字", reuse: reuse() } };
    const d = clearReuseOnAck(d0, "c1", "att1");
    expect(d.c1).toEqual({ text: "留着的字" });
    // 无文字时整条删掉
    expect(clearReuseOnAck({ c1: { text: "", reuse: reuse() } }, "c1", "att1")).toEqual({});
    // chip id 不匹配 → 不动
    expect(clearReuseOnAck(d0, "c1", "nope")).toBe(d0);
  });
});

describe("unsentText：发送完成只清已发出的部分", () => {
  it("未改动 → 清空", () => expect(unsentText("hello", "hello")).toBe(""));
  it("发送期间追加输入 → 只留新输入", () => expect(unsentText("hello next", "hello")).toBe("next"));
  it("改过已发内容 → 原样保留", () => expect(unsentText("hell0", "hello")).toBe("hell0"));
  it("只发附件（无文字）→ 不动输入框", () => expect(unsentText("typing", "")).toBe("typing"));
});

describe("结构化 AI 选择随草稿持久化（draft.ai）", () => {
  it("保存与恢复项目/身份/模型/思考/权限/引用消息，换会话不丢失", () => {
    const st = memStorage();
    writeDrafts(st, A, "u1", {
      c1: {
        text: "请帮我检查",
        ai: {
          project_id: "p-chat",
          identity_id: "id-rev",
          model_override: "claude-3.7-sonnet",
          thinking_level: "high",
          permission_policy: "ask",
          referenced_messages: [{ id: "m1", sender_name: "林薇", content: "并发锁粒度" }],
        },
      },
      c2: { text: "纯文本仍兼容旧格式" },
    });
    const raw = JSON.parse(st.raw.get(draftsKey(A, "u1"))!);
    expect(raw.c2).toBe("纯文本仍兼容旧格式");
    expect(readDrafts(st, A, "u1").c1).toEqual({
      text: "请帮我检查",
      ai: {
        project_id: "p-chat",
        identity_id: "id-rev",
        model_override: "claude-3.7-sonnet",
        thinking_level: "high",
        permission_policy: "ask",
        referenced_messages: [{ id: "m1", sender_name: "林薇", content: "并发锁粒度" }],
      },
    });
  });

  it("仅选了引用或模型（无文字）也能保留草稿条目，并过滤非法权限策略", () => {
    const st = memStorage({
      [draftsKey(A, "u1")]: JSON.stringify({
        c1: {
          text: "",
          ai: {
            model_override: "gpt-5",
            permission_policy: "invalid",
            referenced_messages: [
              { id: "m1", sender_name: "A", content: "hi" },
              { id: "m1", sender_name: "A", content: "dup" },
            ],
          },
        },
      }),
    });
    expect(readDrafts(st, A, "u1").c1).toEqual({
      text: "",
      ai: {
        model_override: "gpt-5",
        referenced_messages: [{ id: "m1", sender_name: "A", content: "hi" }],
      },
    });
  });

  it("clearReuseOnAck 与 failReuseSend 均保留草稿中的 ai 选择", () => {
    const ai = { model_override: "claude-3.7-sonnet", permission_policy: "ask" as const };
    const d0 = { c1: { text: "", reuse: reuse(), ai } };
    expect(clearReuseOnAck(d0, "c1", "att1").c1).toEqual({ text: "", ai });
    expect(failReuseSend(d0, "c1", "att1", "重试").c1.ai).toEqual(ai);
  });

  it("unsentRefMsgs：发送完成后仅移除本次发送快照中的引用，保留上传期间新加的引用", () => {
    const m1 = { id: "m1", sender_name: "A", content: "first" };
    const m2 = { id: "m2", sender_name: "B", content: "second" };
    expect(unsentRefMsgs([m1], ["m1"])).toEqual([]);
    expect(unsentRefMsgs([m1, m2], ["m1"])).toEqual([m2]);
    expect(unsentRefMsgs([m2], ["m1"])).toEqual([m2]);
    expect(unsentRefMsgs([m2], [])).toEqual([m2]);
  });

  it("clearSentAiRefs & mergeDraftAi：上传期间修改权限/模型或补引用后，发送完成不覆写最新草稿", () => {
    const m1 = { id: "m1", sender_name: "A", content: "old ref" };
    const m2 = { id: "m2", sender_name: "B", content: "new ref" };
    // 1. 发送开始时：permission=auto_read, ref=[m1]
    let drafts = mergeDraftAi({}, "c1", {
      permission_policy: "auto_read",
      model_override: "claude-3.7-sonnet",
      referenced_messages: [m1],
    });
    // 2. 附件上传期间：用户将权限改为 ask、模型改为 gpt-5，并补上新引用 m2
    drafts = mergeDraftAi(drafts, "c1", { permission_policy: "ask" });
    drafts = mergeDraftAi(drafts, "c1", { model_override: "gpt-5" });
    drafts = mergeDraftAi(drafts, "c1", { referenced_messages: [m1, m2] });
    // 3. 上一条发送完成：仅清理本次发送的 [m1]，不得覆盖 ask / gpt-5 / m2
    const afterSend = clearSentAiRefs(drafts, "c1", ["m1"]);
    expect(afterSend.c1?.ai).toEqual({
      permission_policy: "ask",
      model_override: "gpt-5",
      referenced_messages: [m2],
    });
    // 4. 若无其他选项且引用全部发出，则整条空草稿被清理
    const onlyRef = mergeDraftAi({}, "c2", { referenced_messages: [m1] });
    expect(clearSentAiRefs(onlyRef, "c2", ["m1"])).toEqual({});
  });

  it("reply_to 与 pending_action 随草稿持久化并在发送或取消后精确清理", () => {
    const st = memStorage();
    const replyTarget = {
      id: "sup-m1",
      conversation_id: "g1",
      seq: 42,
      sender_id: "sup-u1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "上一轮分析结论",
      kind: "text",
    };
    const pendingBatch = {
      kind: "summarize_selected" as const,
      mention_username: "supervisor_bot",
      items: [
        { id: "m1", sender_name: "Alice", content: "第一条" },
        { id: "m2", sender_name: "Bob", content: "第二条" },
      ],
      capped: true,
    };

    let drafts = mergeDraftAi({}, "g1", {
      reply_to: replyTarget,
      referenced_messages: [{ id: "sup-m1", sender_name: "架构主管", content: "上一轮分析结论" }],
      pending_action: pendingBatch,
    });
    writeDrafts(st, A, "u1", drafts);
    const reloaded = readDrafts(st, A, "u1");
    expect(reloaded.g1?.ai?.reply_to).toEqual(replyTarget);
    expect(reloaded.g1?.ai?.pending_action).toEqual(pendingBatch);

    // 发送完成后仅清理本次发出的引用与 reply_to，不影响尚未取消的 pending_action
    const afterSend = clearSentAiRefs(reloaded, "g1", ["sup-m1"], "sup-m1");
    expect(afterSend.g1?.ai?.reply_to).toBeUndefined();
    expect(afterSend.g1?.ai?.referenced_messages).toBeUndefined();
    expect(afterSend.g1?.ai?.pending_action).toEqual(pendingBatch);

    // 上传期间若切换成回复另一条消息 sup-m2，旧发送完成不得清掉新的 reply_to
    const withNewReply = mergeDraftAi(reloaded, "g1", {
      reply_to: { ...replyTarget, id: "sup-m2", seq: 43 },
    });
    const afterOldSend = clearSentAiRefs(withNewReply, "g1", ["sup-m1"], "sup-m1");
    expect(afterOldSend.g1?.ai?.reply_to?.id).toBe("sup-m2");

    // 取消 pending_action 后若无其他字段则清理整条空草稿
    const cleared = mergeDraftAi(afterSend, "g1", { pending_action: undefined });
    expect(cleared).toEqual({});
  });

  it("clearSentAiRefs：在途发送期间重新对同一条消息点「问主管」时不误清新的 selection_id", () => {
    const st = memStorage();
    const firstSelection = {
      id: "sup-m1",
      selection_id: "sel-1",
      conversation_id: "g1",
      seq: 42,
      sender_id: "sup-u1",
      sender_username: "supervisor_bot",
      sender_name: "架构主管",
      content: "上一轮分析结论",
      kind: "text",
    };

    // 1. 发送开始：草稿保存第一次捕获的 reply_to（selection_id = sel-1）
    let drafts = mergeDraftAi({}, "g1", {
      reply_to: firstSelection,
      referenced_messages: [{ id: "sup-m1", sender_name: "架构主管", content: "上一轮分析结论" }],
    });
    writeDrafts(st, A, "u1", drafts);
    drafts = readDrafts(st, A, "u1");
    expect(drafts.g1?.ai?.reply_to?.selection_id).toBe("sel-1");

    // 正常发送完成（未重新选择）：精确匹配 id + selection_id -> 清理 reply_to
    const normalAfterSend = clearSentAiRefs(drafts, "g1", ["sup-m1"], {
      id: "sup-m1",
      selection_id: "sel-1",
    });
    expect(normalAfterSend.g1?.ai?.reply_to).toBeUndefined();

    // 2. 附件上传期间：用户草拟下一条 4000 字消息并再次对同一条 sup-m1 点「问主管」-> 产生新 selection_id = sel-2
    const reselected = { ...firstSelection, selection_id: "sel-2" };
    const duringUpload = mergeDraftAi(drafts, "g1", { reply_to: reselected });
    writeDrafts(st, A, "u1", duringUpload);
    const persistedDuringUpload = readDrafts(st, A, "u1");

    // 3. 上一条在途发送完成（带着旧的 sel-1）：不得误清刚刚重新捕获的 sel-2
    const afterOldSend = clearSentAiRefs(persistedDuringUpload, "g1", ["sup-m1"], {
      id: "sup-m1",
      selection_id: "sel-1",
    });
    expect(afterOldSend.g1?.ai?.reply_to).toEqual(reselected);

    // 4. 切换会话再切回（持久化往返）：新捕获的 reply_to（sel-2）仍完好保留
    writeDrafts(st, A, "u1", afterOldSend);
    const afterSwitchBack = readDrafts(st, A, "u1");
    expect(afterSwitchBack.g1?.ai?.reply_to).toEqual(reselected);

    // 5. 旧版草稿（无 selection_id）在途发送期间若用户重新点「问主管」产生 sel-2，也不得被无令牌的旧发送误清
    const legacySentCleared = clearSentAiRefs(afterSwitchBack, "g1", ["sup-m1"], { id: "sup-m1" });
    expect(legacySentCleared.g1?.ai?.reply_to).toEqual(reselected);
  });

  it("auto_mention_username 与 auto_mention_start 随草稿持久化并在编辑时动态跟踪位置", () => {
    const st = memStorage();
    let drafts = setDraftText({}, "g1", "@qa 请对比 @qa 的结论");
    drafts = mergeDraftAi(drafts, "g1", { auto_mention_username: "qa", auto_mention_start: 0 });
    writeDrafts(st, A, "u1", drafts);
    const reloaded = readDrafts(st, A, "u1");
    expect(reloaded.g1?.ai?.auto_mention_username).toBe("qa");
    expect(reloaded.g1?.ai?.auto_mention_start).toBe(0);

    // 1. 在自动提及前补字（「补充：」）-> 平移 auto_mention_start 而不丢失自动标记
    const prepended = setDraftText(reloaded, "g1", "补充：@qa 请对比 @qa 的结论");
    expect(prepended.g1?.ai?.auto_mention_username).toBe("qa");
    expect(prepended.g1?.ai?.auto_mention_start).toBe(3);
    expect(getDraftAutoMention(prepended.g1?.ai, prepended.g1!.text)).toEqual({
      username: "qa",
      start: 3,
    });
    // 持久化重开后位置仍保留
    writeDrafts(st, A, "u1", prepended);
    const reloadedPrepended = readDrafts(st, A, "u1");
    expect(reloadedPrepended.g1?.ai).toEqual({
      auto_mention_username: "qa",
      auto_mention_start: 3,
    });

    // 2. 继续编辑前缀或自动提及之后的正文 -> 精确维护偏移
    const editedPrefix = setDraftText(reloadedPrepended, "g1", "补充说明：@qa 请对比 @qa 的结论");
    expect(editedPrefix.g1?.ai?.auto_mention_start).toBe(5);
    const editedBody = setDraftText(editedPrefix, "g1", "补充说明：@qa 请对比 @qa 和 @ops 的结论");
    expect(editedBody.g1?.ai?.auto_mention_username).toBe("qa");
    expect(editedBody.g1?.ai?.auto_mention_start).toBe(5);

    // 3. 把自动提及改成 @qa2（不再精确匹配 @qa）-> 清除自动标记
    const mutatedMention = setDraftText(editedBody, "g1", "补充说明：@qa2 请对比 @qa 和 @ops 的结论");
    expect(mutatedMention.g1?.ai?.auto_mention_username).toBeUndefined();
    expect(mutatedMention.g1?.ai?.auto_mention_start).toBeUndefined();

    // 4. 用户删掉自动添加的 @qa（只保留正文中的手写 @qa）-> 立即清除自动标记
    const deletedAuto = setDraftText(editedBody, "g1", "补充说明：请对比 @qa 和 @ops 的结论");
    expect(deletedAuto.g1?.ai?.auto_mention_username).toBeUndefined();
    expect(deletedAuto.g1?.ai).toBeUndefined();

    // 5. 跨区间整段替换导致位置无法确认 -> 清除自动标记（后续切换主管时提示用户选择）
    const ambiguousEdit = setDraftText(editedBody, "g1", "重写的 @qa 新内容");
    expect(ambiguousEdit.g1?.ai?.auto_mention_username).toBeUndefined();
    expect(trackAutoMentionOnEdit("@qa 请核对", "重写的 @qa 新内容", "qa", 0)).toBeUndefined();

    // 6. 兼容旧版仅保存 auto_mention_username（无 auto_mention_start）的草稿：在前面补字也能正常跟踪
    let legacy = setDraftText({}, "g2", "@qa 请核对");
    legacy = mergeDraftAi(legacy, "g2", { auto_mention_username: "qa" });
    const legacyPrepended = setDraftText(legacy, "g2", "补充：@qa 请核对");
    expect(legacyPrepended.g2?.ai).toEqual({
      auto_mention_username: "qa",
      auto_mention_start: 3,
    });

    // 7. 用户清空草稿再手写 @qa -> 不再带有 auto_mention_username
    const cleared = setDraftText(editedBody, "g1", "");
    expect(cleared).toEqual({});
    const handTyped = setDraftText(cleared, "g1", "@qa 帮我看下");
    expect(handTyped.g1?.ai?.auto_mention_username).toBeUndefined();
  });

  it("相邻同名提及（@qa @qa 说明）按实际编辑范围区分删掉哪一个，无法确认时清除自动标记", () => {
    let base = setDraftText({}, "g1", "@qa @qa 说明");
    base = mergeDraftAi(base, "g1", { auto_mention_username: "qa", auto_mention_start: 0 });

    // 1. 选区删除第一个（系统添加的 @qa ）-> 按实际编辑范围确认被删的是自动提及，立即清除自动标记
    const delFirstRange = resolveTextEditRange("@qa @qa 说明", "@qa 说明", { start: 0, end: 4 }, 0);
    expect(delFirstRange).toEqual({ start: 0, oldEnd: 4, newEnd: 0 });
    const afterDelFirst = setDraftText(base, "g1", "@qa 说明", delFirstRange);
    expect(afterDelFirst.g1?.ai?.auto_mention_username).toBeUndefined();
    expect(afterDelFirst.g1?.ai?.auto_mention_start).toBeUndefined();

    // 2. 选区删除第二个（用户手写的 @qa ）-> 确认编辑严格在自动提及之后，保留第一个自动提及
    const delSecondRange = resolveTextEditRange("@qa @qa 说明", "@qa 说明", { start: 4, end: 8 }, 4);
    expect(delSecondRange).toEqual({ start: 4, oldEnd: 8, newEnd: 4 });
    const afterDelSecond = setDraftText(base, "g1", "@qa 说明", delSecondRange);
    expect(afterDelSecond.g1?.ai).toEqual({
      auto_mention_username: "qa",
      auto_mention_start: 0,
    });

    // 3. 单凭新旧文本无法确认删的是哪一个（未传 editRange，例如撤销/程序改写）-> 保守清除自动标记，绝不误标手写提及
    const ambiguousDel = setDraftText(base, "g1", "@qa 说明");
    expect(ambiguousDel.g1?.ai?.auto_mention_username).toBeUndefined();
    expect(ambiguousDel.g1?.ai?.auto_mention_start).toBeUndefined();

    // 4. 在自动提及前/后插入同名 `@qa `：有实际编辑范围时精确平移/保留；无范围时保守清除
    let single = setDraftText({}, "g2", "@qa 说明");
    single = mergeDraftAi(single, "g2", { auto_mention_username: "qa", auto_mention_start: 0 });
    const insertBeforeRange = resolveTextEditRange("@qa 说明", "@qa @qa 说明", { start: 0, end: 0 }, 4);
    expect(insertBeforeRange).toEqual({ start: 0, oldEnd: 0, newEnd: 4 });
    const afterInsertBefore = setDraftText(single, "g2", "@qa @qa 说明", insertBeforeRange);
    expect(afterInsertBefore.g2?.ai).toEqual({ auto_mention_username: "qa", auto_mention_start: 4 });

    const insertAfterRange = resolveTextEditRange("@qa 说明", "@qa @qa 说明", { start: 4, end: 4 }, 8);
    expect(insertAfterRange).toEqual({ start: 4, oldEnd: 4, newEnd: 8 });
    const afterInsertAfter = setDraftText(single, "g2", "@qa @qa 说明", insertAfterRange);
    expect(afterInsertAfter.g2?.ai).toEqual({ auto_mention_username: "qa", auto_mention_start: 0 });

    const ambiguousInsert = setDraftText(single, "g2", "@qa @qa 说明");
    expect(ambiguousInsert.g2?.ai?.auto_mention_username).toBeUndefined();

    // 5. 普通重复字符编辑（如在 `@qa ` 后增删空格）无歧义，仍正确保留自动提及
    const addedSpace = setDraftText(single, "g2", "@qa  说明");
    expect(addedSpace.g2?.ai).toEqual({ auto_mention_username: "qa", auto_mention_start: 0 });
    const removedSpace = setDraftText(addedSpace, "g2", "@qa 说明");
    expect(removedSpace.g2?.ai).toEqual({ auto_mention_username: "qa", auto_mention_start: 0 });
  });
});
