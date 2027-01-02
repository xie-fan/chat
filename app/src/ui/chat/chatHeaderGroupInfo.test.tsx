// @vitest-environment happy-dom
(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearSession, convs } from "../../api";
import { getState, resetSessionState, setState } from "../../store";
import type {
  ConversationDetail,
  ConversationPref,
  ConversationView,
  MessageView,
  UserPublic,
} from "../../types";
import { DialogHost, dismissAllDialogs } from "../Modal";
import { consumeBack, resetBackLayers } from "./backStack";
import ChatHeader from "./ChatHeader";
import GroupInfo from "./GroupInfo";

const mockWs = vi.hoisted(() => ({
  leaveGroup: vi.fn(),
  refreshCatalogs: vi.fn(),
}));

vi.mock("../../ws", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../ws")>();
  return {
    ...actual,
    leaveGroup: mockWs.leaveGroup,
    refreshCatalogs: mockWs.refreshCatalogs,
  };
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  setter.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function makeUser(id: string, displayName: string): UserPublic {
  return {
    id,
    username: id,
    display_name: displayName,
    role: "user",
    last_seen_at: null,
  };
}

function makePref(overrides: Partial<ConversationPref> = {}): ConversationPref {
  return {
    pinned_at: null,
    archived_at: null,
    muted_until: null,
    mute_forever: false,
    updated_at: null,
    ...overrides,
  };
}

function makeGroupConv(id: string, name: string, ownerId = "me"): ConversationView {
  return {
    id,
    kind: "group",
    name,
    owner_id: ownerId,
    peer: null,
    member_count: 2,
    last_seq: 1,
    unread_count: 0,
    has_mention: false,
    last_message: null,
    preference: makePref(),
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makeDetail(convId: string, name: string, ownerId = "me", members: UserPublic[]): ConversationDetail {
  return {
    id: convId,
    kind: "group",
    name,
    owner_id: ownerId,
    last_seq: 1,
    members: members.map((u) => ({
      user: u,
      role: u.id === ownerId ? ("owner" as const) : ("member" as const),
      joined_at: "2026-01-01T00:00:00Z",
    })),
    created_at: "2026-01-01T00:00:00Z",
  };
}

function makeMsg(id: string, convId: string, content: string, seq = 1): MessageView {
  return {
    id,
    conversation_id: convId,
    seq,
    sender_id: "u2",
    sender_username: "bob",
    sender_name: "Bob",
    content,
    kind: "text",
    attachment: null,
    mentions: [],
    edit_version: 0,
    created_at: "2026-01-01T00:00:00Z",
  };
}

function findButton(container: HTMLElement, text: string): HTMLButtonElement {
  const btn = Array.from(container.querySelectorAll("button")).find((b) =>
    b.textContent?.includes(text),
  );
  if (!btn) throw new Error(`Button containing "${text}" not found`);
  return btn;
}

describe("GroupInfo async races & error recovery (M-42)", () => {
  const me = makeUser("me", "Me");
  const bob = makeUser("u-bob", "Bob");
  const carol = makeUser("u-carol", "Carol");
  let host: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.restoreAllMocks();
    vi.clearAllMocks();
    resetSessionState();
    dismissAllDialogs();
    resetBackLayers();
    localStorage.clear();
    sessionStorage.clear();
    mockWs.leaveGroup.mockResolvedValue("left");
    mockWs.refreshCatalogs.mockResolvedValue(undefined);
    setState({
      me,
      friends: [
        { user: bob, since: "2026-01-01T00:00:00Z" },
        { user: carol, since: "2026-01-01T00:00:00Z" },
      ],
      conversations: [makeGroupConv("g1", "Group 1"), makeGroupConv("g2", "Group 2")],
    });
    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    host.remove();
    dismissAllDialogs();
    resetBackLayers();
  });

  it("keeps rename editor open on failure, deduplicates clicks while busy, and closes on success", async () => {
    const g1 = makeGroupConv("g1", "Group 1");
    vi.spyOn(convs, "detail").mockResolvedValue(makeDetail("g1", "Group 1", "me", [me, bob]));
    vi.spyOn(convs, "list").mockResolvedValue([g1]);

    const renameDef = deferred<ConversationView>();
    const renameSpy = vi
      .spyOn(convs, "rename")
      .mockImplementationOnce(() => renameDef.promise)
      .mockResolvedValueOnce({ ...g1, name: "Renamed Group" });

    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g1} onClose={vi.fn()} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Bob"));

    await act(async () => {
      findButton(host, "改名").click();
    });

    const input = host.querySelector<HTMLInputElement>('input[placeholder="输入新的群聊名称"]')!;
    const saveBtn = findButton(host, "保存");

    // Whitespace-only disables Save
    await act(async () => {
      setInputValue(input, "   ");
    });
    expect(saveBtn.disabled).toBe(true);

    await act(async () => {
      setInputValue(input, "Renamed Group");
    });
    expect(saveBtn.disabled).toBe(false);

    // Double-click while inflight triggers only 1 API call and disables Save
    await act(async () => {
      saveBtn.click();
      saveBtn.click();
    });
    expect(renameSpy).toHaveBeenCalledTimes(1);
    expect(saveBtn.disabled).toBe(true);

    // Failure keeps rename editor open with user's input intact and shows alert
    await act(async () => {
      renameDef.reject(new Error("群名修改失败"));
    });
    await vi.waitFor(() => {
      expect(host.querySelector('[data-testid="modal-message"]')?.textContent).toBe("群名修改失败");
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="modal-ok"]')!.click();
    });

    const inputAfterFail = host.querySelector<HTMLInputElement>('input[placeholder="输入新的群聊名称"]');
    expect(inputAfterFail).not.toBeNull();
    expect(inputAfterFail!.value).toBe("Renamed Group");
    expect(findButton(host, "保存").disabled).toBe(false);

    // Retry succeeds -> closes rename editor
    await act(async () => {
      findButton(host, "保存").click();
    });
    await vi.waitFor(() => {
      expect(host.querySelector('input[placeholder="输入新的群聊名称"]')).toBeNull();
    });
  });

  it("disables invite when picked is empty and keeps picker/selection open on failure", async () => {
    const g1 = makeGroupConv("g1", "Group 1");
    vi.spyOn(convs, "detail").mockResolvedValue(makeDetail("g1", "Group 1", "me", [me, bob]));
    vi.spyOn(convs, "list").mockResolvedValue([g1]);

    const addDef = deferred<void>();
    const addSpy = vi
      .spyOn(convs, "addMembers")
      .mockImplementationOnce(() => addDef.promise)
      .mockResolvedValueOnce(undefined);

    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g1} onClose={vi.fn()} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Bob"));

    await act(async () => {
      findButton(host, "拉好友").click();
    });

    const inviteBtn = findButton(host, "邀请（0）");
    expect(inviteBtn.disabled).toBe(true);

    // Clicking disabled button (or programmatic click) does nothing
    await act(async () => {
      inviteBtn.click();
    });
    expect(addSpy).not.toHaveBeenCalled();

    const checkbox = host.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => {
      checkbox.click();
    });
    const inviteOne = findButton(host, "邀请（1）");
    expect(inviteOne.disabled).toBe(false);

    await act(async () => {
      inviteOne.click();
      inviteOne.click();
    });
    expect(addSpy).toHaveBeenCalledTimes(1);
    expect(addSpy).toHaveBeenCalledWith("g1", ["u-carol"]);

    await act(async () => {
      addDef.reject(new Error("邀请失败"));
    });
    await vi.waitFor(() => {
      expect(host.querySelector('[data-testid="modal-message"]')?.textContent).toBe("邀请失败");
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="modal-ok"]')!.click();
    });

    // Picker remains open and Carol remains checked
    const cbAfterFail = host.querySelector<HTMLInputElement>('input[type="checkbox"]');
    expect(cbAfterFail).not.toBeNull();
    expect(cbAfterFail!.checked).toBe(true);

    // Retry succeeds -> closes picker
    await act(async () => {
      findButton(host, "邀请（1）").click();
    });
    await vi.waitFor(() => {
      expect(host.querySelector('input[type="checkbox"]')).toBeNull();
    });
  });

  it("discards stale reload across conversation switch and session change", async () => {
    const g1 = makeGroupConv("g1", "Group 1");
    const g2 = makeGroupConv("g2", "Group 2");
    const g1DetailDef = deferred<ConversationDetail>();
    const g1ListDef = deferred<ConversationView[]>();
    const g2Detail = makeDetail("g2", "Group 2", "me", [me, carol]);

    const detailSpy = vi.spyOn(convs, "detail").mockImplementation((id) => {
      if (id === "g1") return g1DetailDef.promise;
      return Promise.resolve(g2Detail);
    });
    vi.spyOn(convs, "list").mockImplementation(() => {
      if (getState().conversations[0]?.id === "g1" && detailSpy.mock.calls.length === 1) {
        return g1ListDef.promise;
      }
      return Promise.resolve([g2]);
    });

    await act(async () => {
      root.render(<GroupInfo conv={g1} onClose={vi.fn()} />);
    });

    // Switch to g2 before g1 reload finishes
    await act(async () => {
      root.render(<GroupInfo conv={g2} onClose={vi.fn()} />);
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Carol"));

    // Now resolve stale g1 reload -> must NOT overwrite g2 detail or store conversations
    await act(async () => {
      g1DetailDef.resolve(makeDetail("g1", "Stale Group 1", "me", [me, bob]));
      g1ListDef.resolve([makeGroupConv("stale-1", "Stale List")]);
    });
    expect(host.textContent).toContain("Carol");
    expect(host.textContent).not.toContain("Bob");
    expect(getState().conversations.map((c) => c.id)).toEqual(["g2"]);

    // Also test session() change invalidates an in-flight reload
    const g3 = makeGroupConv("g3", "Group 3");
    const g3DetailDef = deferred<ConversationDetail>();
    vi.spyOn(convs, "detail").mockReturnValueOnce(g3DetailDef.promise);
    vi.spyOn(convs, "list").mockResolvedValueOnce([g3]);

    await act(async () => {
      root.render(<GroupInfo conv={g3} onClose={vi.fn()} />);
    });
    clearSession();
    await act(async () => {
      g3DetailDef.resolve(makeDetail("g3", "Group 3", "me", [me, bob]));
    });
    expect(host.textContent).not.toContain("Bob");
  });

  it("discards stale leave, dissolve, act error, and updatePref across conversation switch and session change", async () => {
    const g1 = makeGroupConv("g1", "Group 1");
    const g2 = makeGroupConv("g2", "Group 2");
    const onClose = vi.fn();

    vi.spyOn(convs, "detail").mockImplementation((id) =>
      Promise.resolve(makeDetail(id, id === "g1" ? "Group 1" : "Group 2", "me", [me, bob])),
    );
    vi.spyOn(convs, "list").mockResolvedValue([g1, g2]);

    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g1} onClose={onClose} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Bob"));

    // 1. Stale leave across conv switch
    const leaveDef = deferred<"left" | "already_left">();
    mockWs.leaveGroup.mockReturnValueOnce(leaveDef.promise);
    await act(async () => {
      findButton(host, "退出群聊").click();
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="modal-ok"]')!.click();
    });
    expect(mockWs.leaveGroup).toHaveBeenCalledWith("g1");

    // Switch to g2 while leaveGroup("g1") is pending
    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g2} onClose={onClose} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Group 2"));

    // Resolve g1 leave with already_left -> must NOT alertDialog or call onClose
    await act(async () => {
      leaveDef.resolve("already_left");
    });
    expect(onClose).not.toHaveBeenCalled();
    expect(host.querySelector('[data-testid="modal"]')).toBeNull();

    // 2. Stale dissolve across conv switch
    const dissolveDef = deferred<void>();
    vi.spyOn(convs, "dissolve").mockReturnValueOnce(dissolveDef.promise);
    await act(async () => {
      findButton(host, "解散群聊").click();
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>('[data-testid="modal-ok"]')!.click();
    });
    expect(convs.dissolve).toHaveBeenCalledWith("g2");

    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g1} onClose={onClose} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Group 1"));

    await act(async () => {
      dissolveDef.resolve(undefined);
    });
    expect(onClose).not.toHaveBeenCalled();
    expect(getState().conversations.some((c) => c.id === "g2")).toBe(true);

    // 3. Stale act error across session change
    const renameDef = deferred<ConversationView>();
    vi.spyOn(convs, "rename").mockReturnValueOnce(renameDef.promise);
    await act(async () => {
      findButton(host, "改名").click();
    });
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="输入新的群聊名称"]')!,
        "X",
      );
    });
    await act(async () => {
      findButton(host, "保存").click();
    });
    clearSession();
    await act(async () => {
      renameDef.reject(new Error("不应弹窗"));
    });
    expect(host.querySelector('[data-testid="modal"]')).toBeNull();

    // 4. Stale updatePref across conv switch (and new conv pref switch remains usable)
    const prefDef1 = deferred<ConversationPref>();
    const prefSpy = vi
      .spyOn(convs, "setPref")
      .mockReturnValueOnce(prefDef1.promise)
      .mockResolvedValueOnce(
        makePref({ pinned_at: "2026-01-02T00:00:00Z", updated_at: "2026-01-02T00:00:00Z" }),
      );

    const pinSwitch1 = host.querySelectorAll<HTMLButtonElement>('button[role="switch"]')[0];
    await act(async () => {
      pinSwitch1.click();
    });
    expect(prefSpy).toHaveBeenCalledWith("g1", { pinned: true });

    await act(async () => {
      root.render(
        <>
          <GroupInfo conv={g2} onClose={onClose} />
          <DialogHost />
        </>,
      );
    });
    await vi.waitFor(() => expect(host.textContent).toContain("Group 2"));

    // Resolve g1 pref while on g2 -> g1 must remain unpinned
    await act(async () => {
      prefDef1.resolve(
        makePref({ pinned_at: "2026-01-02T00:00:00Z", updated_at: "2026-01-02T00:00:00Z" }),
      );
    });
    expect(getState().conversations.find((c) => c.id === "g1")?.preference?.pinned_at).toBeNull();

    // g2 pref switch works (prefBusy was reset on conv switch)
    const pinSwitch2 = host.querySelectorAll<HTMLButtonElement>('button[role="switch"]')[0];
    expect(pinSwitch2.disabled).toBe(false);
    await act(async () => {
      pinSwitch2.click();
    });
    await vi.waitFor(() => {
      expect(getState().conversations.find((c) => c.id === "g2")?.preference?.pinned_at).toBe(
        "2026-01-02T00:00:00Z",
      );
    });
  });
});

describe("ChatHeader search ordering & stale response cancellation (M-43)", () => {
  let host: HTMLDivElement;
  let root: Root;

  const c1 = makeGroupConv("c1", "Conv 1");
  const c2 = makeGroupConv("c2", "Conv 2");

  function renderHeader(conv: ConversationView, onJump = vi.fn()) {
    return (
      <ChatHeader
        conv={conv}
        readonly={false}
        isLocalSupDm={false}
        activeSupervisor={null}
        activeSupervisorHost={null}
        activeConvHasSupervisor={false}
        meetingBase=""
        pins={[]}
        onStartMeeting={vi.fn()}
        onToggleInfo={vi.fn()}
        onOpenSupDrawer={vi.fn()}
        onOpenSupConfig={vi.fn()}
        onUnpin={vi.fn()}
        onJump={onJump}
      />
    );
  }

  beforeEach(() => {
    vi.restoreAllMocks();
    vi.clearAllMocks();
    resetSessionState();
    resetBackLayers();
    localStorage.clear();
    sessionStorage.clear();
    setState({
      me: makeUser("me", "Me"),
      conversations: [c1, c2],
      wsReady: true,
    });
    host = document.createElement("div");
    document.body.appendChild(host);
    root = createRoot(host);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    host.remove();
    resetBackLayers();
  });

  it("ignores slower out-of-order search response and clears stale results on input clear", async () => {
    const firstDef = deferred<MessageView[]>();
    const secondDef = deferred<MessageView[]>();
    const thirdDef = deferred<MessageView[]>();
    const searchSpy = vi
      .spyOn(convs, "search")
      .mockImplementation((_cid, q) => {
        if (q === "first") return firstDef.promise;
        if (q === "second") return secondDef.promise;
        return thirdDef.promise;
      });

    await act(async () => {
      root.render(renderHeader(c1));
    });

    const toggleBtn = host.querySelector<HTMLButtonElement>('button[title="搜索聊天记录"]')!;
    await act(async () => {
      toggleBtn.click();
    });

    const input = host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!;
    await act(async () => {
      setInputValue(input, "first");
    });
    await act(async () => {
      setInputValue(input, "second");
    });
    expect(searchSpy).toHaveBeenCalledTimes(2);

    // Faster "second" arrives first
    await act(async () => {
      secondDef.resolve([makeMsg("m2", "c1", "second result")]);
    });
    expect(host.querySelector(".sr-item")?.textContent).toContain("second result");

    // Slower "first" arrives later -> must NOT overwrite "second result"
    await act(async () => {
      firstDef.resolve([makeMsg("m1", "c1", "first stale")]);
    });
    expect(host.querySelector(".sr-item")?.textContent).toContain("second result");
    expect(host.textContent).not.toContain("first stale");

    // Start "third", then clear input -> resolving "third" must NOT resurrect results
    await act(async () => {
      setInputValue(input, "third");
    });
    await act(async () => {
      setInputValue(input, "   ");
    });
    expect(host.querySelector(".sr-item")).toBeNull();

    await act(async () => {
      thirdDef.resolve([makeMsg("m3", "c1", "third stale")]);
    });
    expect(host.querySelector(".sr-item")).toBeNull();
    expect(host.textContent).not.toContain("third stale");
  });

  it("cancels in-flight search across toggle close/reopen, sr-item click, back-layer close, conv switch, and session change", async () => {
    const onJump = vi.fn();
    let activeDef = deferred<MessageView[]>();
    vi.spyOn(convs, "search").mockImplementation(() => activeDef.promise);

    await act(async () => {
      root.render(renderHeader(c1, onJump));
    });

    const toggle = () =>
      host.querySelector<HTMLButtonElement>('button[title="搜索聊天记录"]')!.click();

    // 1. Toggle close then immediately reopen -> old search must not populate newly opened panel
    await act(async () => toggle());
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "stale-toggle",
      );
    });
    const toggleDef = activeDef;
    await act(async () => toggle()); // close
    await act(async () => toggle()); // reopen
    await act(async () => {
      toggleDef.resolve([makeMsg("m-t", "c1", "should not appear after toggle")]);
    });
    expect(host.querySelector(".sr-item")).toBeNull();

    // 2. Result click closes search and invalidates a subsequent in-flight search
    activeDef = deferred<MessageView[]>();
    const fastDef = activeDef;
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "fast",
      );
    });
    await act(async () => {
      fastDef.resolve([makeMsg("m-fast", "c1", "jump target", 7)]);
    });
    expect(host.querySelector(".sr-item")).not.toBeNull();

    activeDef = deferred<MessageView[]>();
    const slowAfterFast = activeDef;
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "slow-before-jump",
      );
    });
    await act(async () => {
      host.querySelector<HTMLButtonElement>(".sr-item")!.click();
    });
    expect(onJump).toHaveBeenCalledWith("m-fast", 7);

    // Reopen search and resolve slowAfterFast -> must stay clean
    await act(async () => toggle());
    await act(async () => {
      slowAfterFast.resolve([makeMsg("m-slow", "c1", "stale after jump")]);
    });
    expect(host.querySelector(".sr-item")).toBeNull();

    // 3. Back-layer close via consumeBack()
    activeDef = deferred<MessageView[]>();
    const backDef = activeDef;
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "back-query",
      );
    });
    await act(async () => {
      expect(consumeBack()).toBe(true);
    });
    await act(async () => toggle());
    await act(async () => {
      backDef.resolve([makeMsg("m-back", "c1", "stale after back")]);
    });
    expect(host.querySelector(".sr-item")).toBeNull();

    // 4. Conversation switch while in-flight (both resolve and reject paths)
    activeDef = deferred<MessageView[]>();
    const convSwitchDef = activeDef;
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "conv-switch",
      );
    });
    await act(async () => {
      root.render(renderHeader(c2, onJump));
    });
    await act(async () => toggle());
    await act(async () => {
      convSwitchDef.reject(new Error("network"));
    });
    expect(host.textContent).not.toContain("无结果");

    // 5. Session change while in-flight
    activeDef = deferred<MessageView[]>();
    const sessDef = activeDef;
    await act(async () => {
      setInputValue(
        host.querySelector<HTMLInputElement>('input[placeholder="搜索聊天记录"]')!,
        "sess-change",
      );
    });
    clearSession();
    await act(async () => {
      sessDef.resolve([makeMsg("m-sess", "c2", "stale cross-session")]);
    });
    expect(host.querySelector(".sr-item")).toBeNull();
  });
});
