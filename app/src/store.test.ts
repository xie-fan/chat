import { initialHarnessState } from "./stores/harnessSlice";
import { initialPersonalAgentState } from "./stores/personalAgentSlice";
import { mergePersonalAgentTaskStatus, selectMessage } from "./stores/chatSlice";
import { handlePersonalAgentTaskUpdated, resetPaTaskWsState } from "./personalAgentTaskSync";
import { msgs } from "./api";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  applyGroupLeft,
  applyLiveMessage,
  applyPrefUpdate,
  applyRefreshed,
  applySyncMessages,
  applyUpdatedMessage,
  convTitle,
  fetchForward,
  getState,
  isOwnMessage,
  isReadonlyDm,
  mergeConversationLists,
  resetSessionState,
  resolveAck,
  setState,
  shouldNotify,
  sortConversations,
  upsertMessage,
  type AppState,
} from "./store";
import type {
  ConversationPref,
  ConversationView,
  MessageView,
  PersonalAgentMessageStatusView,
  PollView,
} from "./types";

/**
 * §8 反序交付回归：所有 mutation 帧携带完整 MessageView，客户端按
 * (id, edit_version) 整视图合并。版本更高的视图包含低版本全部变更，
 * 迟到的旧版本帧直接丢弃，正文/墓碑/reaction 互不吞掉。
 */

const CONV = "conv-1";

function msg(patch: Partial<MessageView> = {}): MessageView {
  return {
    id: "m1",
    conversation_id: CONV,
    seq: 1,
    sender_id: "u-a",
    sender_username: "ua",
    sender_name: "A",
    content: "v0",
    kind: "text",
    attachment: null,
    mentions: [],
    reply_to_id: null,
    reply_to_preview: null,
    edited_at: null,
    edit_version: 0,
    deleted_at: null,
    reactions: [],
    created_at: "2026-01-01T00:00:00Z",
    ...patch,
  };
}

function state(patch: Partial<AppState> = {}): AppState {
  return {
    me: null,
    ...initialHarnessState(),
    ...initialPersonalAgentState(),
    conversations: [
      {
        id: CONV,
        kind: "dm",
        name: null,
        owner_id: null,
        peer: null,
        member_count: 2,
        last_seq: 1,
        unread_count: 0,
        has_mention: false,
        last_message: null,
        created_at: "2026-01-01T00:00:00Z",
      } satisfies ConversationView,
    ],
    messages: {},
    hasMore: {},
    historyLoaded: {},
    activeConv: null,
    online: {},
    typing: {},
    friends: [],
    requests: { incoming: [], outgoing: [] },
    wsReady: true,
    tab: "chats",
    replyingTo: null,
    editingMessage: null,
    reactionPending: {},
    toasts: [],
    drafts: {},
    avatars: {},
    pendingJump: null,
    acpSettings: { default_permission: "auto_read" },
    acpHosts: [],
    acpAgents: [],
    acpWorkspaces: [],
    acpSessions: [],
    acpLoaded: false,
    acpActivity: {},
    activeAcpHostId: null,
    activeAcpWorkspaceId: null,
    activeAcpSessionId: null,
    supervisors: [],
    hostGrants: {},
    localAgents: [],
    modelProfiles: [],
    subagentIdentities: [],
    localProjects: [],
    scanRoots: [],
    subagentRuns: [],
    subagentTurns: {},
    brainRuns: [],
    brainEvents: {},
    supervisorActivity: {},
    supervisorStepTrails: {},
    localPendingReplies: {},
    localApprovals: {},
    directSessions: [],
    directTurns: {},
    acpTurnsLoaded: {},
    ...patch,
  };
}

function apply(s: AppState, m: MessageView): AppState {
  return { ...s, ...applyUpdatedMessage(s, m) };
}

describe("DM friendship authority", () => {
  const peer = { id: "friend", username: "friend", display_name: "Friend", role: "user" as const, last_seen_at: null };
  const dm = { ...state().conversations[0], peer };
  it("keeps offline cold-start DMs writable with cached or missing friends", () => {
    expect(isReadonlyDm(dm, state({ friendsLoaded: false, friends: [{ user: peer, since: "2026-01-01" }] }))).toBe(false);
    expect(isReadonlyDm(dm, state({ friendsLoaded: false, friends: [] }))).toBe(false);
  });
  it("makes only a confirmed missing friendship read-only", () => {
    expect(isReadonlyDm(dm, state({ friendsLoaded: true, friends: [] }))).toBe(true);
    expect(isReadonlyDm(dm, state({ friendsLoaded: true, friends: [{ user: peer, since: "2026-01-01" }] }))).toBe(false);
  });
});

// ===== MM2：撤回墓碑的幂等应用 =====
// REST 响应与 WS message_deleted 帧都走 applyUpdatedMessage（整视图 id+version 合并），
// 任意到达顺序/重复投递都收敛到同一墓碑态；引用它的消息的 reply_to_preview 同步替换。
describe("撤回墓碑幂等（REST 与 WS 任意顺序）", () => {
  const tomb = () =>
    msg({
      content: "消息已撤回",
      deleted_at: "2026-06-01T00:00:00Z",
      edit_version: 1,
      recalled: true,
      recalled_by: "u-a",
      recalled_by_name: "A",
    });

  it("HTTP 先到、WS 后到：两次应用同一份墓碑，状态不发散", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    s = apply(s, tomb()); // REST 响应
    const afterRest = s.messages[CONV].find((m) => m.id === "m1")!;
    s = apply(s, tomb()); // WS 帧（同视图再来一遍）
    const afterWs = s.messages[CONV].find((m) => m.id === "m1")!;
    expect(afterWs.deleted_at).toBeTruthy();
    expect(afterWs.recalled_by).toBe("u-a");
    expect(afterWs.content).toBe("消息已撤回");
    expect(afterWs).toEqual(afterRest);
  });

  it("WS 先到、REST 后到：同样收敛，迟到的旧版正文帧不还原墓碑", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    s = apply(s, tomb()); // WS 帧先到
    s = apply(s, tomb()); // REST 响应后到
    s = apply(s, msg()); // 更旧的 v0 完整视图迟到 → 被版本守卫丢弃
    const m = s.messages[CONV].find((x) => x.id === "m1")!;
    expect(m.deleted_at).toBeTruthy();
    expect(m.content).toBe("消息已撤回");
    // 会话列表 last_message 同步换墓碑
    expect(s.conversations[0].last_message?.deleted_at).toBeTruthy();
  });

  it("引用被撤消息的 reply_to_preview 同步墓碑化（撤回者名随预览走）", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    const reply = msg({
      id: "m2",
      seq: 2,
      reply_to_id: "m1",
      reply_to_preview: {
        message_id: "m1",
        seq: 1,
        sender_name: "A",
        excerpt: "v0",
        kind: "text",
        deleted: false,
      },
    });
    s = { ...s, ...applyLiveMessage(s, reply) };
    s = apply(s, tomb());
    const m2 = s.messages[CONV].find((x) => x.id === "m2")!;
    expect(m2.reply_to_preview?.deleted).toBe(true);
    expect(m2.reply_to_preview?.excerpt).toBe("");
    expect(m2.reply_to_preview?.recalled_by_name).toBe("A");
  });

  it("离线补齐（applySyncMessages）同样把引用预览墓碑化", () => {
    let s = state();
    const reply = msg({
      id: "m2",
      seq: 2,
      reply_to_id: "m1",
      reply_to_preview: {
        message_id: "m1",
        seq: 1,
        sender_name: "A",
        excerpt: "v0",
        kind: "text",
        deleted: false,
      },
    });
    s = { ...s, ...applySyncMessages(s, CONV, [msg(), reply]) };
    s = { ...s, ...applySyncMessages(s, CONV, [tomb()]) };
    const m2 = s.messages[CONV].find((x) => x.id === "m2")!;
    expect(m2.reply_to_preview?.deleted).toBe(true);
    expect(m2.reply_to_preview?.recalled_by_name).toBe("A");
  });
});

describe("生命周期整视图版本合并（§8 反序安全）", () => {
  it("reaction_update(v2) 先于 message_updated(v1) 到达：正文与 reaction 都保留", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };

    // v2 帧先到：完整视图（含 v1 的编辑结果 + reaction）
    const v2 = msg({ content: "edited", edited_at: "t1", edit_version: 2, reactions: [{ emoji: "👍", count: 1, reacted_by_me: false }] });
    s = apply(s, v2);
    // v1 编辑帧迟到：被版本守卫丢弃，不得覆盖正文或清空 reaction
    const v1 = msg({ content: "edited", edited_at: "t1", edit_version: 1 });
    s = apply(s, v1);

    const m = s.messages[CONV][0];
    expect(m.edit_version).toBe(2);
    expect(m.content).toBe("edited");
    expect(m.reactions).toHaveLength(1);
  });

  it("message_deleted(v3) 先于 reaction_update(v2) 到达：墓碑态不被旧帧还原", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg({ edit_version: 2 })) };

    // v3 删除帧先到：完整墓碑视图
    const v3 = msg({ content: "消息已删除", edit_version: 3, deleted_at: "t3", reactions: [] });
    s = apply(s, v3);
    // v2 reaction 帧迟到（删除前的快照）：丢弃
    const v2 = msg({ content: "edited", edit_version: 2, reactions: [{ emoji: "👍", count: 1, reacted_by_me: false }] });
    s = apply(s, v2);

    const m = s.messages[CONV][0];
    expect(m.edit_version).toBe(3);
    expect(m.deleted_at).toBe("t3");
    expect(m.content).toBe("消息已删除");
    expect(m.reactions).toHaveLength(0);
  });

  it("正序到达：v1 编辑 → v2 reaction → v3 删除逐帧合并", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    s = apply(s, msg({ content: "edited", edit_version: 1, edited_at: "t1" }));
    s = apply(
      s,
      msg({
        content: "edited",
        edit_version: 2,
        edited_at: "t1",
        reactions: [{ emoji: "😂", count: 2, reacted_by_me: true }],
      }),
    );
    s = apply(s, msg({ content: "消息已删除", edit_version: 3, deleted_at: "t3", reactions: [] }));

    const m = s.messages[CONV][0];
    expect(m.edit_version).toBe(3);
    expect(m.deleted_at).toBe("t3");
    expect(m.reactions).toHaveLength(0);
  });

  it("同版本重复投递幂等：不抖动状态", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    const v1 = msg({ content: "edited", edit_version: 1, edited_at: "t1" });
    s = apply(s, v1);
    const once = s.messages[CONV][0];
    s = apply(s, v1);
    expect(s.messages[CONV][0]).toEqual(once);
  });

  it("last_message 随版本换新；旧版本不回退会话卡片", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    s = apply(s, msg({ content: "edited", edit_version: 2, deleted_at: null }));
    expect(s.conversations[0].last_message?.edit_version).toBe(2);
    s = apply(s, msg({ edit_version: 1 }));
    expect(s.conversations[0].last_message?.edit_version).toBe(2);
    expect(s.conversations[0].last_message?.content).toBe("edited");
  });
});

describe("acceptance: stale creation snapshots", () => {
  it.each([false, true])("keeps v3 in thread and same-seq previews (deleted=%s)", (deleted) => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, msg()) };
    const stale = s.conversations;
    const latest = msg({ edit_version: 3, content: deleted ? "消息已删除" : "edited-v3", deleted_at: deleted ? "t3" : null });
    s = apply(s, latest);
    expect(mergeConversationLists(s.conversations, stale)[0].last_message).toEqual(latest);
    for (const patch of [applyLiveMessage(s, msg()), applySyncMessages(s, CONV, [msg()]), applyRefreshed(s, CONV, [msg()])]) {
      expect(patch.messages?.[CONV][0]).toEqual(latest);
      expect(patch.conversations?.[0].last_message).toEqual(latest);
    }
  });
});

describe("acceptance: dependent reply previews", () => {
  it.each([null, undefined])("merges a same-version forwarded reply preview of %s in the timeline and catalog", (preview) => {
    const reply = msg({
      id: "forwarded", seq: 2, reply_to_id: "source",
      reply_to_preview: { message_id: "source", seq: 1, sender_name: "A", excerpt: "secret", kind: "text", deleted: false },
    });
    const incoming = { ...reply, reply_to_preview: preview };
    const s = state({ messages: { [CONV]: [reply] }, conversations: [conv(CONV, { last_message: reply })] });
    const expected = { reply_to_id: "source", reply_to_preview: preview === null ? null : reply.reply_to_preview };
    for (const patch of [applyRefreshed(s, CONV, [incoming]), applyUpdatedMessage(s, incoming)]) {
      expect(patch.messages?.[CONV][0]).toMatchObject(expected);
      expect(patch.conversations?.[0].last_message).toMatchObject(expected);
    }
    const catalog = mergeConversationLists(s.conversations, [conv(CONV, { last_message: incoming })]);
    expect(catalog[0].last_message).toMatchObject(expected);
  });

  it("does not rebuild an explicitly cleared preview from a cached source", () => {
    const source = msg({ content: "secret" });
    const reply = msg({ id: "reply", seq: 2, reply_to_id: source.id, reply_to_preview: null });
    const s = state({ messages: { [CONV]: [source] } });
    expect(applyRefreshed(s, CONV, [reply]).messages?.[CONV][1]).toMatchObject({
      reply_to_id: source.id, reply_to_preview: null,
    });
  });

  it("keeps a recalled preview on delayed content but clears it when access is lost", () => {
    const preview = { message_id: "source", seq: 1, sender_name: "A", excerpt: "", kind: "text", deleted: true };
    const reply = msg({ id: "reply", seq: 2, reply_to_id: "source", reply_to_preview: preview });
    const s = state({ messages: { [CONV]: [reply] } });
    const delayed = { ...reply, reply_to_preview: { ...preview, deleted: false, excerpt: "secret" } };
    expect(applyUpdatedMessage(s, delayed).messages?.[CONV][0].reply_to_preview).toEqual(preview);
    expect(applyUpdatedMessage(s, { ...reply, reply_to_preview: null }).messages?.[CONV][0].reply_to_preview).toBeNull();
  });

  it.each([false, true])("refreshes every cached reply and last_message from the latest source (deleted=%s)", (deleted) => {
    const source = msg();
    const reply = msg({ id: "reply", seq: 2, content: "reply body", reply_to_id: source.id, reply_to_preview: { message_id: source.id, seq: 1, sender_name: "A", excerpt: "v0", kind: "text", deleted: false } });
    let s = state();
    s = { ...s, ...applyLiveMessage(s, source) };
    s = { ...s, ...applyLiveMessage(s, reply) };
    const latest = msg({ edit_version: 3, content: deleted ? "消息已删除" : "𠀀".repeat(121), deleted_at: deleted ? "t3" : null });
    for (const patch of [applyUpdatedMessage(s, latest), applyRefreshed(s, CONV, [latest, reply]), applySyncMessages(s, CONV, [latest, reply])]) {
      const expected = { ...reply.reply_to_preview, excerpt: deleted ? "" : "𠀀".repeat(120), deleted, recalled_by_name: null };
      expect(patch.messages?.[CONV].find((m) => m.id === reply.id)?.reply_to_preview).toEqual(expected);
      expect(patch.conversations?.[0].last_message?.reply_to_preview).toEqual(expected);
      expect(patch.messages?.[CONV].map((m) => m.id)).toEqual(["m1", "reply"]);
    }
  });

  it("accepts same-version reply metadata without replacing canonical content", () => {
    const reply = msg({ id: "reply", edit_version: 3, content: "canonical", reply_to_id: "missing-source" });
    const fresh = { message_id: "missing-source", seq: 1, sender_name: "A", excerpt: "", kind: "text", deleted: true };
    const s = state({ messages: { [CONV]: [reply] }, conversations: [conv(CONV, { last_message: reply })] });
    const patch = applyRefreshed(s, CONV, [{ ...reply, content: "stale-content", reply_to_preview: fresh }]);
    expect(patch.messages?.[CONV][0].content).toBe("canonical");
    expect(patch.messages?.[CONV][0].reply_to_preview).toEqual(fresh);
    expect(patch.conversations?.[0].last_message).toEqual(patch.messages?.[CONV][0]);
  });

  it("ACK never downgrades a canonical tombstone or loses an ACK-only message", () => {
    const latest = msg({ edit_version: 3, deleted_at: "t3", content: "消息已删除" });
    expect(resolveAck([msg({ id: "client:c" }), latest], "c", msg())).toEqual([latest]);
    expect(resolveAck([], "c", msg())).toEqual([msg()]);
  });
});

// ---------- 会话偏好（§8.3） ----------

function pref(patch: Partial<ConversationPref> = {}): ConversationPref {
  return {
    pinned_at: null,
    archived_at: null,
    muted_until: null,
    mute_forever: false,
    updated_at: null,
    ...patch,
  };
}

function conv(id: string, patch: Partial<ConversationView> = {}): ConversationView {
  return {
    id,
    kind: "group",
    name: id,
    owner_id: null,
    peer: null,
    member_count: 2,
    last_seq: 0,
    unread_count: 0,
    has_mention: false,
    last_message: null,
    preference: null,
    created_at: "2026-01-01T00:00:00Z",
    ...patch,
  };
}

describe("会话偏好：排序 / 合并 / 提示抑制", () => {
  it("rejects stale preferences via events and catalog, including conversations without previews", () => {
    const latest = pref({ updated_at: "2026-09-25T10:03:00Z", mute_forever: true, archived_at: "2026-09-25T10:03:00Z" });
    const old = pref({ updated_at: "2026-09-25T10:01:00Z" });
    const s = state({ conversations: [conv(CONV, { preference: latest })] });
    expect(applyPrefUpdate(s, CONV, old).conversations?.[0].preference).toEqual(latest);
    expect(mergeConversationLists(s.conversations, [conv(CONV, { preference: old })])[0].preference).toEqual(latest);
    expect(mergeConversationLists(s.conversations, [conv(CONV)])[0].preference).toEqual(latest);
  });

  const at = (id: string, created: string, pinned_at: string | null = null) =>
    conv(id, { created_at: created, preference: pref({ pinned_at }) });

  it("置顶块在前按 pinned_at DESC；未置顶保持活动时间 DESC；id 兜底", () => {
    const list = sortConversations([
      at("a", "2026-01-03T00:00:00Z"),
      at("b", "2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z"),
      at("c", "2026-01-02T00:00:00Z", "2026-02-02T00:00:00Z"),
      at("d", "2026-01-04T00:00:00Z"),
    ]);
    // 置顶块：c(pinned 02-02) 在 b(pinned 02-01) 前；未置顶按活动：d > a
    expect(list.map((c) => c.id)).toEqual(["c", "b", "d", "a"]);
  });

  it("applyPrefUpdate：更新字段并重排；未知会话不动作", () => {
    let s = state({
      conversations: [at("a", "2026-01-03T00:00:00Z"), at("d", "2026-01-04T00:00:00Z")],
    });
    s = { ...s, ...applyPrefUpdate(s, "a", pref({ pinned_at: "2026-02-01T00:00:00Z" })) };
    expect(s.conversations.map((c) => c.id)).toEqual(["a", "d"]);
    const before = s.conversations;
    s = { ...s, ...applyPrefUpdate(s, "ghost", pref({ pinned_at: "x" })) };
    expect(s.conversations).toBe(before);
  });

  it("applyLiveMessage 后置顶仍在前（重排不丢 pin）", () => {
    let s = state({
      me: { id: "me", username: "me", display_name: "me", role: "user", last_seen_at: null },
      conversations: [
        at("pin", "2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z"),
        at("b", "2026-01-03T00:00:00Z"),
      ],
    });
    s = { ...s, ...applyLiveMessage(s, msg({ conversation_id: "b", sender_id: "u-b" })) };
    expect(s.conversations[0].id).toBe("pin");
    expect(s.conversations[1].unread_count).toBe(1);
  });

  it("shouldNotify：静音抑制、@我突破、本人/当前会话不提示", () => {
    const me = { id: "me", username: "me", display_name: "me", role: "user" as const, last_seen_at: null };
    const mutedConv = conv("m", {
      preference: pref({ muted_until: "2999-01-01T00:00:00Z" }),
    });
    const foreverConv = conv("f", { preference: pref({ mute_forever: true }) });
    const expiredConv = conv("e", {
      preference: pref({ muted_until: "2000-01-01T00:00:00Z" }),
    });
    const normal = conv("n");
    const s = state({ me, conversations: [mutedConv, foreverConv, expiredConv, normal] });
    const fromB = (cid: string, mentions: string[] = []) =>
      msg({ conversation_id: cid, sender_id: "u-b", mentions });

    expect(shouldNotify(s, fromB("n"))).toBe(true);
    expect(shouldNotify(s, fromB("m"))).toBe(false); // 定时静音
    expect(shouldNotify(s, fromB("f"))).toBe(false); // 永久静音
    expect(shouldNotify(s, fromB("e"))).toBe(true); // 过期静音不抑制
    expect(shouldNotify(s, fromB("f", ["me"]))).toBe(true); // @我突破
    expect(shouldNotify(s, fromB("n"))).toBe(true);
    // 本人消息不提示
    expect(shouldNotify(s, msg({ conversation_id: "n", sender_id: "me" }))).toBe(false);
    // 当前打开会话不提示
    const open = { ...s, activeConv: "n" };
    expect(shouldNotify(open, fromB("n"))).toBe(false);
    expect(shouldNotify(open, fromB("m"))).toBe(false);
  });
});

// ---------- 轻量投票（§8.4）：全视图版本合并 ----------

function pollView(patch: Partial<PollView> = {}): PollView {
  return {
    question: "q",
    allow_multiple: false,
    anonymous: false,
    closed_at: null,
    expires_at: null,
    expired: false,
    version: 0,
    total_voters: 0,
    options: [
      { id: "o1", index: 0, label: "x", count: 0, voters: [] },
      { id: "o2", index: 1, label: "y", count: 0, voters: [] },
    ],
    my_option_ids: [],
    ...patch,
  };
}

describe("投票消息：message_updated 整视图版本合并", () => {
  const pollMsg = (v: number, pv: Partial<PollView>) =>
    msg({ kind: "poll", content: "[投票] q", edit_version: v, poll: pollView({ version: v, ...pv }) });

  it("投票创建帧（message）携带 poll 视图；投票更新升版本替换", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, pollMsg(0, {})) };
    expect(s.messages[CONV][0].poll?.total_voters).toBe(0);

    s = apply(s, pollMsg(1, { total_voters: 1, my_option_ids: ["o1"] }));
    const m = s.messages[CONV][0];
    expect(m.edit_version).toBe(1);
    expect(m.poll?.my_option_ids).toEqual(["o1"]);
  });

  it("反序安全：关票帧(v2)先到，投票帧(v1)迟到被丢弃不回滚", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, pollMsg(0, {})) };
    // v2 关闭帧先到：完整视图（含投票结果 + closed_at）
    s = apply(
      s,
      pollMsg(2, { closed_at: "t2", total_voters: 1 }),
    );
    // v1 投票帧迟到：丢弃，closed_at 不得被还原
    s = apply(s, pollMsg(1, { total_voters: 1 }));
    const m = s.messages[CONV][0];
    expect(m.edit_version).toBe(2);
    expect(m.poll?.closed_at).toBe("t2");
    expect(m.poll?.version).toBe(2);
  });

  it("墓碑掩去 poll：删除帧后 poll 为 null 且不被旧帧还原", () => {
    let s = state();
    s = { ...s, ...applyLiveMessage(s, pollMsg(0, {})) };
    s = apply(s, msg({ kind: "poll", content: "消息已删除", edit_version: 3, deleted_at: "t3", poll: null }));
    const m = s.messages[CONV][0];
    expect(m.poll).toBeNull();
    s = apply(s, pollMsg(1, { total_voters: 1 }));
    expect(s.messages[CONV][0].poll).toBeNull();
  });
});

describe("V2 P1-1 后台时打开着的会话照常计未读", () => {
  const unread = (s: Partial<AppState>) => s.conversations?.find((c) => c.id === CONV)?.unread_count;
  it("前台：打开着的会话不计未读", () => {
    const s = state({ activeConv: CONV, me: { id: "me" } as AppState["me"] });
    expect(unread(applyLiveMessage(s, msg({ seq: 2 })))).toBe(0);
  });
  it("后台：打开着的会话计未读，标题与通知才准确", () => {
    const s = state({ activeConv: CONV, me: { id: "me" } as AppState["me"] });
    expect(unread(applyLiveMessage(s, msg({ seq: 2 }), false))).toBe(1);
  });
});

// ---------- Agent A01：归属判定 / 会话标题 / 宿主与调用状态 ----------

describe("isOwnMessage", () => {
  const me = "me";
  it("sender_id 是本人 → 我发的", () => {
    expect(isOwnMessage(msg({ sender_id: me }), me)).toBe(true);
    expect(isOwnMessage(msg({ sender_id: "u-b" }), me)).toBe(false);
    expect(isOwnMessage(msg({ sender_id: me }), null)).toBe(false);
    expect(isOwnMessage(msg({ sender_id: me }), undefined)).toBe(false);
  });
});

describe("退群本地收口（applyGroupLeft）", () => {
  const u = { id: "u1", username: "u1", display_name: "U1", role: "user" as const, last_seen_at: null };

  it("摘掉会话、清空选中、丢弃消息与滚动缓存；其他会话不受影响", () => {
    const s = state({
      conversations: [conv("g"), conv("dm")],
      messages: { g: [msg({ conversation_id: "g" })], dm: [msg({ conversation_id: "dm" })] },
      hasMore: { g: true, dm: false },
      historyLoaded: { g: true, dm: true },
      typing: { g: { user: u, ts: 1 }, dm: { user: u, ts: 2 } },
      activeConv: "g",
      pendingJump: { convId: "g", messageId: "m", seq: 1 },
    });
    const next = { ...s, ...applyGroupLeft(s, "g") };
    expect(next.conversations.map((c) => c.id)).toEqual(["dm"]);
    expect(next.activeConv).toBeNull();
    expect(next.messages).toEqual({ dm: s.messages.dm });
    expect(next.hasMore).toEqual({ dm: false });
    expect(next.historyLoaded).toEqual({ dm: true });
    expect(next.typing).toEqual({ dm: s.typing.dm });
    expect(next.pendingJump).toBeNull();
  });

  it("选中的是别的会话：仅摘列表，选中态不动", () => {
    const s = state({ conversations: [conv("g"), conv("dm")], activeConv: "dm" });
    const next = { ...s, ...applyGroupLeft(s, "g") };
    expect(next.conversations.map((c) => c.id)).toEqual(["dm"]);
    expect(next.activeConv).toBe("dm");
  });
});

describe("convTitle", () => {
  it("self / dm / group 标题", () => {
    expect(convTitle(conv("c", { kind: "self", name: null }))).toBe("文件传输助手");
    expect(convTitle(conv("c", { kind: "group", name: "g" }))).toBe("g");
    expect(
      convTitle(
        conv("c", {
          kind: "dm",
          peer: { id: "p", username: "p", display_name: "P", role: "user", last_seen_at: null },
        }),
      ),
    ).toBe("P");
  });
});

describe("跳转补齐：fetchForward 拉到缓存最早一条为止", () => {
  // 服务端 after_seq 分页：seq 1..1000，每页 200
  const page = async (after: number) => {
    const messages = Array.from({ length: Math.min(200, 1000 - after) }, (_, i) => msg({ id: "m" + (after + i + 1), seq: after + i + 1 }));
    return { messages, has_more: messages.length === 200 };
  };

  it("远处跳转：结果连续且接上缓存（无断档）", async () => {
    const got = await fetchForward(page, 75, 951);
    expect(got[0].seq).toBe(76);
    got.forEach((m, i) => expect(m.seq).toBe(76 + i));
    expect(got[got.length - 1].seq).toBeGreaterThanOrEqual(950);
  });

  it("离缓存近：一页就停", async () => {
    let calls = 0;
    await fetchForward(async (a) => (calls++, page(a)), 900, 951);
    expect(calls).toBe(1);
  });

  it("没有更多时停止（补到最新）", async () => {
    const got = await fetchForward(page, 0, Infinity);
    expect(got.length).toBe(1000);
  });
});


describe("退群本地收口（applyGroupLeft）", () => {
  const u = { id: "u1", username: "u1", display_name: "U1", role: "user" as const, last_seen_at: null };

  it("摘掉会话、清空选中、丢弃消息与滚动缓存；其他会话不受影响", () => {
    const s = state({
      conversations: [conv("g"), conv("dm")],
      messages: { g: [msg({ conversation_id: "g" })], dm: [msg({ conversation_id: "dm" })] },
      hasMore: { g: true, dm: false },
      historyLoaded: { g: true, dm: true },
      typing: { g: { user: u, ts: 1 }, dm: { user: u, ts: 2 } },
      activeConv: "g",
      pendingJump: { convId: "g", messageId: "m", seq: 1 },
    });
    const next = { ...s, ...applyGroupLeft(s, "g") };
    expect(next.conversations.map((c) => c.id)).toEqual(["dm"]);
    expect(next.activeConv).toBeNull();
    expect(next.messages).toEqual({ dm: s.messages.dm });
    expect(next.hasMore).toEqual({ dm: false });
    expect(next.historyLoaded).toEqual({ dm: true });
    expect(next.typing).toEqual({ dm: { user: u, ts: 2 } });
    expect(next.pendingJump).toBeNull();
  });
});

describe("partitioned confirmed vs optimistic ordering", () => {
  it("sorts confirmed messages by ascending seq before client:* optimistic messages by ascending localOrder across upsertMessage and applyRefreshed", () => {
    const opt2 = msg({ id: "client:b", seq: 0, localOrder: 2, content: "opt2" });
    const opt1 = msg({ id: "client:a", seq: 0, localOrder: 1, content: "opt1" });
    const c1 = msg({ id: "m1", seq: 1, content: "c1" });
    const c2 = msg({ id: "m2", seq: 2, content: "c2" });
    const c3 = msg({ id: "m3", seq: 3, content: "c3" });

    let list: MessageView[] = [];
    list = upsertMessage(list, opt2);
    list = upsertMessage(list, c2);
    list = upsertMessage(list, opt1);
    list = upsertMessage(list, c1);
    expect(list.map((m) => m.id)).toEqual(["m1", "m2", "client:a", "client:b"]);

    const s = state({ messages: { [CONV]: list } });
    const refreshed = applyRefreshed(s, CONV, [c3, { ...c1, content: "c1-edited", edit_version: 1 }]);
    expect(refreshed.messages?.[CONV].map((m) => m.id)).toEqual([
      "m1",
      "m2",
      "m3",
      "client:a",
      "client:b",
    ]);

    const afterAck = resolveAck(refreshed.messages?.[CONV] ?? [], "a", msg({ id: "m4", seq: 4, content: "opt1" }));
    expect(afterAck.map((m) => m.id)).toEqual(["m1", "m2", "m3", "m4", "client:b"]);
  });
});

// ---------- H-26 & L-01: Personal Agent Task Merge, Bounded Follow-Up Refresh & Edit Hydration ----------

function paTask(
  patch: Partial<PersonalAgentMessageStatusView> = {},
): PersonalAgentMessageStatusView {
  return {
    task_id: "task-1",
    operation_id: "op-1",
    event_id: "ev-1",
    link_source: "operation_reply",
    task_kind: "harness",
    executor: "codex",
    status: "waiting",
    task_status: "waiting",
    cancel_requested: false,
    has_detail: true,
    has_instruction: true,
    has_result: false,
    artifact_count: 0,
    approval_pending: true,
    approval_id: "appr-1",
    approval_callback_supported: true,
    can_cancel: true,
    can_approve: true,
    can_reject: true,
    ...patch,
  };
}

describe("mergePersonalAgentTaskStatus (H-26)", () => {
  it("preserves HTTP-only fields while adopting newer WS lifecycle fields", () => {
    const inc = paTask({
      status: "queued",
      task_status: "queued",
      approval_pending: false,
      approval_id: null,
      can_approve: false,
      can_reject: false,
      has_detail: true,
      has_instruction: true,
      has_result: false,
      approval_callback_supported: true,
      operation_id: "op-1",
      event_id: "ev-1",
      artifact_count: 1,
    });
    const live = paTask({
      task_id: "",
      link_source: "",
      task_kind: "",
      executor: "",
      operation_id: null,
      event_id: null,
      has_detail: false,
      has_instruction: false,
      has_result: true,
      approval_callback_supported: false,
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      approval_id: null,
      can_approve: true,
      can_reject: true,
      artifact_count: 2,
    });
    const merged = mergePersonalAgentTaskStatus(inc, live);
    expect(merged).toMatchObject({
      task_id: "task-1",
      link_source: "operation_reply",
      task_kind: "harness",
      executor: "codex",
      operation_id: "op-1",
      event_id: "ev-1",
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      approval_id: null,
      can_approve: true,
      can_reject: true,
      has_detail: true,
      has_instruction: true,
      has_result: true,
      approval_callback_supported: true,
      artifact_count: 2,
    });
  });

  it("preserves approval_id when sameOp holds and clears it when approval_pending is false", () => {
    const inc = paTask({ operation_id: "op-1", approval_id: "appr-1", event_id: "ev-1" });
    const liveSameOp = paTask({
      operation_id: null,
      event_id: null,
      approval_id: null,
      approval_pending: true,
    });
    expect(mergePersonalAgentTaskStatus(inc, liveSameOp)).toMatchObject({
      operation_id: "op-1",
      event_id: "ev-1",
      approval_id: "appr-1",
    });

    const liveDone = paTask({
      operation_id: "op-1",
      approval_pending: false,
      approval_id: "appr-stale",
      status: "running",
      task_status: "running",
    });
    expect(mergePersonalAgentTaskStatus(inc, liveDone).approval_id).toBeNull();
  });

  it("never pairs an older operation's approval_id or event_id when operation_id changes", () => {
    const inc = paTask({ operation_id: "op-1", approval_id: "appr-1", event_id: "ev-1" });
    const liveNewOp = paTask({
      operation_id: "op-2",
      approval_id: null,
      event_id: null,
      approval_pending: true,
    });
    const merged = mergePersonalAgentTaskStatus(inc, liveNewOp);
    expect(merged.operation_id).toBe("op-2");
    expect(merged.approval_id).toBeNull();
    expect(merged.event_id).toBeNull();
  });

  it.each(["completed", "failed", "canceled", "superseded"] as const)(
    "enforces terminal precedence for %s over non-terminal live status",
    (terminal) => {
      const inc = paTask({
        status: terminal,
        task_status: terminal,
        approval_pending: false,
        approval_id: null,
        can_cancel: false,
        can_approve: false,
        can_reject: false,
        artifact_count: 1,
      });
      const live = paTask({
        status: "waiting",
        task_status: "waiting",
        approval_pending: true,
        approval_id: "appr-old",
        can_cancel: true,
        can_approve: true,
        can_reject: true,
        artifact_count: 3,
      });
      const merged = mergePersonalAgentTaskStatus(inc, live);
      expect(merged.status).toBe(terminal);
      expect(merged.task_status).toBe(terminal);
      expect(merged.approval_pending).toBe(false);
      expect(merged.approval_id).toBeNull();
      expect(merged.can_cancel).toBe(false);
      expect(merged.can_approve).toBe(false);
      expect(merged.can_reject).toBe(false);
      expect(merged.artifact_count).toBe(3);
    },
  );
});

describe("selectMessage (L-01 edit hydration, merge & recall)", () => {
  it("delta > 0 preserves task and retry fields omitted by incoming, merges tasks, and clears on recall/null", () => {
    const task = paTask({ status: "completed", task_status: "completed", approval_pending: false, approval_id: null });
    const local = msg({
      edit_version: 0,
      personal_agent_task: task,
      personal_agent_retry_input_id: "in-1",
    });

    // Edit omits task & retry -> preserved
    const edited = selectMessage(local, msg({ edit_version: 1, content: "edited" }));
    expect(edited.content).toBe("edited");
    expect(edited.personal_agent_task).toEqual(task);
    expect(edited.personal_agent_retry_input_id).toBe("in-1");

    // Edit carries stale non-terminal task -> terminal local wins + HTTP metadata preserved
    const staleTask = paTask({
      status: "waiting",
      task_status: "waiting",
      approval_pending: true,
      approval_id: "appr-old",
      has_detail: false,
      artifact_count: 2,
    });
    const mergedEdit = selectMessage(
      local,
      msg({ edit_version: 1, content: "edited", personal_agent_task: staleTask }),
    );
    expect(mergedEdit.personal_agent_task?.status).toBe("completed");
    expect(mergedEdit.personal_agent_task?.has_detail).toBe(true);
    expect(mergedEdit.personal_agent_task?.artifact_count).toBe(2);

    // Explicit retry null clears retry_input_id instead of falling back to local
    const retryCleared = selectMessage(
      local,
      msg({ edit_version: 1, personal_agent_retry_input_id: null }),
    );
    expect(retryCleared.personal_agent_retry_input_id).toBeNull();

    // Recall (deleted_at) drops both task and retry_input_id
    const recalled = selectMessage(
      local,
      msg({ edit_version: 1, deleted_at: "2026-01-01T00:01:00Z", content: "" }),
    );
    expect(recalled.personal_agent_task).toBeUndefined();
    expect(recalled.personal_agent_retry_input_id).toBeUndefined();

    // attachment.recalled or personal_agent_task: null drops task
    const attRecalled = selectMessage(
      local,
      msg({
        edit_version: 1,
        attachment: { id: "a1", file_name: "f", mime: "text/plain", size: 1, recalled: true },
        personal_agent_task: task,
      }),
    );
    expect(attRecalled.personal_agent_task).toBeUndefined();

    const nullTask = selectMessage(local, msg({ edit_version: 1, personal_agent_task: null }));
    expect(nullTask.personal_agent_task).toBeUndefined();
  });

  it("delta === 0 clears omitted retry_input_id, merges task status with terminal precedence, and clears on recall/null", () => {
    const local = msg({
      edit_version: 1,
      personal_agent_retry_input_id: "in-1",
      personal_agent_task: paTask({
        status: "completed",
        task_status: "completed",
        approval_pending: false,
        approval_id: null,
        has_result: true,
      }),
    });

    const clearedRetry = selectMessage(
      local,
      msg({
        edit_version: 1,
        personal_agent_task: paTask({
          status: "waiting",
          task_status: "waiting",
          approval_pending: true,
          has_result: false,
          artifact_count: 4,
        }),
      }),
    );
    expect(clearedRetry.personal_agent_retry_input_id).toBeUndefined();
    expect(clearedRetry.personal_agent_task?.status).toBe("completed");
    expect(clearedRetry.personal_agent_task?.has_result).toBe(true);
    expect(clearedRetry.personal_agent_task?.artifact_count).toBe(4);

    const clearedTask = selectMessage(local, msg({ edit_version: 1, personal_agent_task: null }));
    expect(clearedTask.personal_agent_task).toBeUndefined();
  });
});

describe("personalAgentTaskSync preserveNewer & bounded follow-up (H-26)", () => {
  beforeEach(() => {
    resetPaTaskWsState();
    setState(resetSessionState());
  });

  afterEach(() => {
    vi.restoreAllMocks();
    resetPaTaskWsState();
    setState(resetSessionState());
  });

  it("preserves HTTP-only fields when WS update interleaves with in-flight refresh and bounds follow-up refresh to 1", async () => {
    const initial = msg({
      id: "m-sync",
      conversation_id: CONV,
      personal_agent_task: paTask({
        status: "running",
        task_status: "running",
        approval_pending: false,
        approval_id: null,
        can_approve: false,
        can_reject: false,
        has_detail: true,
        has_instruction: true,
        approval_callback_supported: true,
      }),
    });
    setState({
      conversations: [conv(CONV, { kind: "dm" })],
      messages: { [CONV]: [initial] },
    });

    let resolveFirst!: (v: { messages: MessageView[]; has_more: boolean }) => void;
    const refreshSpy = vi
      .spyOn(msgs, "refresh")
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            resolveFirst = resolve;
          }),
      )
      .mockResolvedValue({
        messages: [
          msg({
            id: "m-sync",
            conversation_id: CONV,
            personal_agent_task: paTask({
              status: "waiting",
              task_status: "waiting",
              approval_pending: true,
              approval_id: null,
              approval_callback_supported: true,
            }),
          }),
        ],
        has_more: false,
      });

    // 1. WS frame triggers refresh #1 (without operation_id/approval_status)
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: CONV,
        task_id: "task-1",
        task_status: "running",
        cancel_requested: false,
        message_ids: ["m-sync"],
        message_updates: [
          {
            message_id: "m-sync",
            status: "running",
            approval_pending: false,
            can_cancel: true,
            can_approve: false,
            can_reject: false,
            artifact_count: 0,
          },
        ],
        artifact_count: 0,
        updated_at: "2026-01-01T00:01:00.000000Z",
      },
      () => true,
    );
    expect(refreshSpy).toHaveBeenCalledTimes(1);

    // 2. While refresh #1 is in flight, a newer non-terminal WS frame updates artifact_count & status
    //    (with operation_id set, so it does not fire a competing refresh)
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: CONV,
        task_id: "task-1",
        task_status: "progress",
        cancel_requested: false,
        message_ids: ["m-sync"],
        message_updates: [
          {
            message_id: "m-sync",
            status: "progress",
            approval_pending: false,
            can_cancel: true,
            can_approve: false,
            can_reject: false,
            artifact_count: 2,
          },
        ],
        operation_id: "op-1",
        artifact_count: 2,
        updated_at: "2026-01-01T00:02:00.000000Z",
      },
      () => true,
    );
    expect(refreshSpy).toHaveBeenCalledTimes(1);

    // 3. Refresh #1 resolves with older HTTP status (running) + HTTP-only has_result=true
    resolveFirst({
      messages: [
        msg({
          id: "m-sync",
          conversation_id: CONV,
          personal_agent_task: paTask({
            status: "running",
            task_status: "running",
            approval_pending: false,
            approval_id: null,
            has_detail: true,
            has_instruction: true,
            has_result: true,
            approval_callback_supported: true,
            artifact_count: 0,
          }),
        }),
      ],
      has_more: false,
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(refreshSpy).toHaveBeenCalledTimes(1);
    const afterInterleave = getState().messages[CONV][0].personal_agent_task!;
    expect(afterInterleave.status).toBe("progress");
    expect(afterInterleave.has_detail).toBe(true);
    expect(afterInterleave.has_result).toBe(true);
    expect(afterInterleave.artifact_count).toBe(2);

    // 4. Waiting frame with !approval_id triggers refresh #2; response still has !approval_id ->
    //    bounded follow-up fires refresh #3 (allowFollowUp=false), and stops there (no #4).
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: CONV,
        task_id: "task-1",
        task_status: "waiting",
        cancel_requested: false,
        message_ids: ["m-sync"],
        message_updates: [
          {
            message_id: "m-sync",
            status: "waiting",
            approval_pending: true,
            can_cancel: true,
            can_approve: true,
            can_reject: true,
            artifact_count: 2,
          },
        ],
        operation_id: "op-1",
        approval_status: "pending",
        artifact_count: 2,
        updated_at: "2026-01-01T00:03:00.000000Z",
      },
      () => true,
    );

    await vi.waitFor(() => {
      expect(refreshSpy).toHaveBeenCalledTimes(3);
    });
    await new Promise((r) => setTimeout(r, 10));
    expect(refreshSpy).toHaveBeenCalledTimes(3);

    // 5. A subsequent WS approval frame on the same shared message can still refresh again
    handlePersonalAgentTaskUpdated(
      {
        type: "personal_agent_task_updated",
        conversation_id: CONV,
        task_id: "task-1",
        task_status: "waiting",
        cancel_requested: false,
        message_ids: ["m-sync"],
        message_updates: [
          {
            message_id: "m-sync",
            status: "waiting",
            approval_pending: true,
            can_cancel: true,
            can_approve: true,
            can_reject: true,
            artifact_count: 2,
          },
        ],
        operation_id: "op-2",
        approval_status: "pending",
        artifact_count: 2,
        updated_at: "2026-01-01T00:04:00.000000Z",
      },
      () => true,
    );
    await vi.waitFor(() => {
      expect(refreshSpy).toHaveBeenCalledTimes(5);
    });
  });
});
