import type { StateCreator } from "zustand";
import type { HarnessMessageView, HarnessSessionView } from "../types";

export interface HarnessState {
  harnessSessions: HarnessSessionView[];
  harnessLoaded: boolean;
  activeHarnessSessionId: string | null;
  harnessMessages: Record<string, HarnessMessageView[]>;
}

export const initialHarnessState = (): HarnessState => ({
  harnessSessions: [],
  harnessLoaded: false,
  activeHarnessSessionId: null,
  harnessMessages: {},
});

export function createHarnessSlice<S extends HarnessState>(): StateCreator<
  S,
  [],
  [],
  HarnessState
> {
  return () => initialHarnessState();
}

/** 严格按最近消息时间倒序排列（不分项目、不分分组）。 */
export function sortHarnessSessions(list: HarnessSessionView[]): HarnessSessionView[] {
  return [...list].sort((a, b) => {
    const tDiff = b.last_message_at.localeCompare(a.last_message_at);
    if (tDiff !== 0) return tDiff;
    const cDiff = b.created_at.localeCompare(a.created_at);
    if (cDiff !== 0) return cDiff;
    return a.id.localeCompare(b.id);
  });
}

export function upsertHarnessSession(
  list: HarnessSessionView[],
  session: HarnessSessionView,
): HarnessSessionView[] {
  const idx = list.findIndex((s) => s.id === session.id);
  const next =
    idx >= 0 ? list.map((s, i) => (i === idx ? session : s)) : [session, ...list];
  return sortHarnessSessions(next);
}

export function upsertHarnessMessage(
  list: HarnessMessageView[],
  msg: HarnessMessageView,
): HarnessMessageView[] {
  const idx = list.findIndex((m) => m.id === msg.id || m.seq === msg.seq);
  const next =
    idx >= 0 ? list.map((m, i) => (i === idx ? msg : m)) : [...list, msg];
  return next.sort((a, b) => a.seq - b.seq);
}

export function applyHarnessEvent(
  s: HarnessState,
  event: string,
  data: Record<string, unknown>,
): Partial<HarnessState> {
  switch (event) {
    case "session_upserted": {
      const sess = data.session as HarnessSessionView | undefined;
      if (!sess?.id) return {};
      return {
        harnessSessions: upsertHarnessSession(s.harnessSessions, sess),
        harnessLoaded: true,
      };
    }
    case "message_created": {
      const sess = data.session as HarnessSessionView | undefined;
      const msg = data.message as HarnessMessageView | undefined;
      if (!sess?.id) return {};
      const nextSessions = upsertHarnessSession(s.harnessSessions, sess);
      if (!msg?.id) {
        return { harnessSessions: nextSessions, harnessLoaded: true };
      }
      const existing = s.harnessMessages[sess.id];
      const shouldStore = Boolean(existing) || s.activeHarnessSessionId === sess.id;
      return {
        harnessSessions: nextSessions,
        harnessLoaded: true,
        ...(shouldStore
          ? {
              harnessMessages: {
                ...s.harnessMessages,
                [sess.id]: upsertHarnessMessage(existing ?? [], msg),
              },
            }
          : {}),
      };
    }
    case "session_deleted": {
      const id = typeof data.id === "string" ? data.id : "";
      if (!id) return {};
      const nextMessages = { ...s.harnessMessages };
      delete nextMessages[id];
      return {
        harnessSessions: s.harnessSessions.filter((x) => x.id !== id),
        activeHarnessSessionId:
          s.activeHarnessSessionId === id ? null : s.activeHarnessSessionId,
        harnessMessages: nextMessages,
      };
    }
    case "sessions_cleaned": {
      const ids = Array.isArray(data.deleted_ids)
        ? data.deleted_ids.filter((x): x is string => typeof x === "string")
        : [];
      if (ids.length === 0) return {};
      const rm = new Set(ids);
      const nextMessages = { ...s.harnessMessages };
      for (const id of rm) delete nextMessages[id];
      return {
        harnessSessions: s.harnessSessions.filter((x) => !rm.has(x.id)),
        activeHarnessSessionId:
          s.activeHarnessSessionId && rm.has(s.activeHarnessSessionId)
            ? null
            : s.activeHarnessSessionId,
        harnessMessages: nextMessages,
      };
    }
    default:
      return {};
  }
}

export function harnessRailSummary(sessions: HarnessSessionView[]): {
  unread: number;
  waiting: number;
} {
  let unread = 0;
  let waiting = 0;
  for (const s of sessions) {
    if (s.status !== "done") {
      unread += Math.max(0, s.unread_count || 0);
      if (s.status === "waiting") waiting += 1;
    }
  }
  return { unread, waiting };
}
