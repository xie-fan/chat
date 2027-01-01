// @vitest-environment happy-dom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  clearSession,
  resetPersonalAgentUnsupported,
  saveSession,
  setServer,
} from "../api";
import {
  getState,
  isPersonalAgentActiveDm,
  isPersonalAgentDm,
  isPersonalAgentEnabled,
  isPersonalAgentUser,
  personalAgentAccountKeyOf,
  resetSessionState,
  selectPersonalAgent,
  setState,
} from "../store";
import type { PersonalAgentView, UserPublic } from "../types";
import {
  applyPersonalAgentView,
  refreshPersonalAgent,
  startWs,
  stopWs,
} from "../ws";

const alice: UserPublic = {
  id: "u-alice",
  username: "alice",
  display_name: "Alice",
  role: "user",
  last_seen_at: null,
};

const bob: UserPublic = {
  id: "u-bob",
  username: "bob",
  display_name: "Bob",
  role: "user",
  last_seen_at: null,
};

function makeView(overrides: Partial<PersonalAgentView> = {}): PersonalAgentView {
  return {
    enabled: true,
    agent_user_id: "pa-user-1",
    dm_id: "pa-dm-1",
    username: "pa_1234567890abcdef",
    display_name: "个人 Agent",
    persona: "",
    default_harness: "auto",
    has_avatar: false,
    avatar_version: 0,
    primary_model_id: null,
    summary_model_id: null,
    summary_follows_primary: true,
    effective_summary_model_id: null,
    stt_model_id: null,
    updated_at: "2027-01-01T00:00:01Z",
    ...overrides,
  };
}

class FakeWebSocket {
  static OPEN = 1;
  static all: FakeWebSocket[] = [];
  readyState = FakeWebSocket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(_url: string) {
    FakeWebSocket.all.push(this);
  }
  send(_data: string) {}
  close() {
    this.readyState = 3;
  }
  frame(obj: unknown) {
    this.onmessage?.({ data: JSON.stringify(obj) });
  }
}

beforeEach(async () => {
  localStorage.clear();
  sessionStorage.clear();
  resetPersonalAgentUnsupported();
  FakeWebSocket.all = [];
  setServer("https://pa-test.example");
  await saveSession({
    access_token: "tok-a",
    refresh_token: "ref-a",
    access_expires_in: 3600,
    user: alice,
  });
  setState(resetSessionState());
  setState({ me: alice });
});

afterEach(() => {
  stopWs();
  clearSession();
  setState(resetSessionState());
  resetPersonalAgentUnsupported();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("personalAgent lightweight state and sync", () => {
  it("identifies personal agent strictly by ID, isolates per account, and absorbs avatar updates", () => {
    const view = makeView({ has_avatar: true, avatar_version: 3 });
    applyPersonalAgentView(view, { broadcast: false });

    const aliceKey = personalAgentAccountKeyOf("https://pa-test.example", alice.id);
    const bobKey = personalAgentAccountKeyOf("https://pa-test.example", bob.id);
    expect(selectPersonalAgent(getState(), aliceKey)?.dm_id).toBe("pa-dm-1");
    expect(selectPersonalAgent(getState(), bobKey)).toBeNull();

    // 严格按 ID 识别：绝不按名字或账号类型误判
    expect(isPersonalAgentEnabled(view)).toBe(true);
    expect(isPersonalAgentDm(view, "pa-dm-1")).toBe(true);
    expect(isPersonalAgentActiveDm(view, "pa-dm-1")).toBe(true);
    expect(isPersonalAgentDm(view, "other-dm-named-personal-agent")).toBe(false);
    expect(isPersonalAgentUser(view, "pa-user-1")).toBe(true);
    expect(isPersonalAgentUser(view, "other-bot-id")).toBe(false);

    const disabledView = makeView({ enabled: false });
    expect(isPersonalAgentDm(disabledView, "pa-dm-1")).toBe(true);
    expect(isPersonalAgentActiveDm(disabledView, "pa-dm-1")).toBe(false);

    // 头像版本自动并入 store.avatars
    expect(getState().avatars["pa-user-1"]).toEqual({ version: 3, has: true });

    // 切换账号自动清空上一个账号的个人 Agent 状态
    setState({ me: bob });
    expect(getState().personalAgent).toBeNull();
    expect(getState().personalAgentStatus).toBe("idle");
  });

  it("caches 404 unsupported per server without repeating requests, and recovers on another server", async () => {
    const fetchMock = vi.fn(async (url: string) => {
      if (url.startsWith("https://pa-test.example/v1/personal-agent")) {
        return new Response("Not Found", { status: 404 });
      }
      if (url.startsWith("https://pa-new.example/v1/personal-agent")) {
        return Response.json(makeView({ dm_id: "pa-dm-new" }));
      }
      return new Response("unexpected", { status: 500 });
    });
    vi.stubGlobal("fetch", fetchMock);

    await refreshPersonalAgent();
    expect(getState().personalAgentStatus).toBe("unsupported");
    expect(getState().personalAgent).toBeNull();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // 再次刷新（含重连 force）不再反复打旧服务器
    await refreshPersonalAgent({ force: true });
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // 切到支持个人 Agent 的新服务器后恢复正常
    setServer("https://pa-new.example");
    await saveSession({
      access_token: "tok-new",
      refresh_token: "ref-new",
      access_expires_in: 3600,
      user: alice,
    });
    setState({ me: alice });
    await refreshPersonalAgent();
    expect(getState().personalAgentStatus).toBe("ready");
    expect(getState().personalAgent?.dm_id).toBe("pa-dm-new");
  });

  it("coalesces concurrent initial loads and discards stale in-flight GET after local mutation", async () => {
    let resolveSlow!: (res: Response) => void;
    const slow = new Promise<Response>((r) => {
      resolveSlow = r;
    });
    const fetchMock = vi.fn(() => slow);
    vi.stubGlobal("fetch", fetchMock);

    const p1 = refreshPersonalAgent();
    const p2 = refreshPersonalAgent();
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // 在途 GET 返回之前，本地已保存了新配置
    applyPersonalAgentView(
      makeView({ display_name: "新名字", updated_at: "2027-01-01T00:00:10Z" }),
      { broadcast: false },
    );

    resolveSlow(
      Response.json(makeView({ display_name: "旧快照", updated_at: "2027-01-01T00:00:01Z" })),
    );
    await Promise.all([p1, p2]);

    expect(getState().personalAgent?.display_name).toBe("新名字");
  });

  it("syncs across WS invalidate('personal_agent') and BroadcastChannel two-window updates", async () => {
    let version = 1;
    vi.stubGlobal("WebSocket", FakeWebSocket);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        if (url.endsWith("/ws/ticket")) return Response.json({ ticket: "tk" });
        if (url.endsWith("/v1/bootstrap")) {
          return Response.json({
            me: alice,
            conversations: [],
            friends: [],
            requests: { incoming: [], outgoing: [] },
            supervisors: [],
          });
        }
        if (url.endsWith("/v1/personal-agent")) {
          version++;
          return Response.json(
            makeView({
              display_name: `WS-${version}`,
              updated_at: `2027-01-01T00:00:0${version}Z`,
            }),
          );
        }
        return new Response("unexpected", { status: 500 });
      }),
    );

    await startWs();
    const sock = FakeWebSocket.all[0];
    expect(sock).toBeDefined();

    // WS invalidate('personal_agent') 触发权威拉取并推进 personalAgentRevision
    const beforeRev = getState().personalAgentRevision;
    sock.frame({ type: "invalidate", what: "personal_agent" });
    await vi.waitFor(() => expect(getState().personalAgent?.display_name).toBe("WS-2"));
    expect(getState().personalAgentRevision).toBe(beforeRev + 1);

    // 另一同源窗口通过 BroadcastChannel 广播更新的配置（以及忽略其他账号与旧快照）
    if (typeof BroadcastChannel !== "undefined") {
      const sibling = new BroadcastChannel("chat:personal_agent");
      const aliceKey = personalAgentAccountKeyOf("https://pa-test.example", alice.id)!;
      const bobKey = personalAgentAccountKeyOf("https://pa-test.example", bob.id)!;

      // 其他账号广播必须被忽略
      sibling.postMessage({
        accountKey: bobKey,
        view: makeView({ display_name: "BobAgent", updated_at: "2027-01-01T00:09:00Z" }),
      });
      // 同账号更旧的广播必须被忽略
      sibling.postMessage({
        accountKey: aliceKey,
        view: makeView({ display_name: "StaleWin", updated_at: "2027-01-01T00:00:01Z" }),
      });
      // 同账号更新的广播立即生效
      sibling.postMessage({
        accountKey: aliceKey,
        view: makeView({ display_name: "WindowB", updated_at: "2027-01-01T00:05:00Z" }),
      });
      await vi.waitFor(() => expect(getState().personalAgent?.display_name).toBe("WindowB"));
      sibling.close();
    }
  });
});
