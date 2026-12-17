// @vitest-environment happy-dom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { bootstrap } from "../api";
import { getState, resetSessionState, setState } from "../store";
import type { ConversationView } from "../types";
import { runBootstrap, stopWs } from "../ws";
import ChatScreen from "./ChatScreen";

const group: ConversationView = {
  id: "group", kind: "group", name: "Group", owner_id: "me", member_count: 2,
  peer: null, last_seq: 3, unread_count: 0, has_mention: false, last_message: null,
  created_at: "2026-01-01",
};

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("fetch", vi.fn(async (url: string) =>
    Response.json(url.endsWith("/pins") ? [] : { members: [] }),
  ));
  setState(resetSessionState());
  setState({
    me: { id: "me", username: "me", display_name: "Me", role: "user", last_seen_at: null },
    conversations: [group], activeConv: group.id, tab: "chats",
    historyLoaded: { group: true, other: true },
  });
});

afterEach(() => {
  stopWs();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("unlocks both mobile layers for a dangling selection and opens another chat without remounting", async () => {
  vi.spyOn(window, "innerWidth", "get").mockReturnValue(390);
  const container = document.createElement("div");
  const root = createRoot(container);
  try {
    await act(async () => root.render(<ChatScreen />));
    const rail = container.querySelector<HTMLElement>("nav")!;
    const list = container.querySelector<HTMLElement>('aside[data-testid="conv-list"]')!;
    expect(rail.inert).toBe(true);
    expect(list.inert).toBe(true);

    await act(async () => setState({ conversations: [{ ...group, id: "other" }] }));
    expect(getState().activeConv).toBe(group.id);
    expect(container.querySelector('[data-testid="chat-empty"]')).not.toBeNull();
    expect(rail.inert).toBe(false);
    expect(list.inert).toBe(false);

    await act(async () => list.querySelector<HTMLButtonElement>('[data-testid="conv-item-trigger"]')!.click());
    expect(getState().activeConv).toBe("other");
    expect(container.querySelector('[data-testid="chat-empty"]')).toBeNull();
    expect(rail.inert).toBe(true);
    expect(list.inert).toBe(true);
  } finally {
    await act(async () => root.unmount());
  }
});

it("marks the active conversation read on foreground return and protects it from a stale catalog", async () => {
  const focus = vi.spyOn(document, "hasFocus").mockReturnValue(false);
  const unread = { ...group, unread_count: 2, has_mention: true };
  setState({ conversations: [unread] });
  document.dispatchEvent(new Event("visibilitychange"));
  expect(getState().conversations[0].unread_count).toBe(2);
  focus.mockReturnValue(true);
  window.dispatchEvent(new Event("focus"));
  expect(getState().conversations[0].unread_count).toBe(0);
  vi.spyOn(bootstrap, "fetch").mockResolvedValue({ conversations: [unread] });
  await runBootstrap();
  expect(getState().conversations[0]).toMatchObject({ unread_count: 0, has_mention: false });
});
