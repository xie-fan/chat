import type { StateCreator } from "zustand";
import type { HarnessMachineView, HarnessMessageView, HarnessPresence, LocalMcpState } from "../types";

export interface HarnessState {
  harnessMachines: HarnessMachineView[];
  harnessLoaded: boolean;
  activeHarnessMachineId: string | null;
  harnessMessages: Record<string, HarnessMessageView[]>;
  harnessPresence: HarnessPresence;
  harnessCleanupDays: number;
  localMcp: LocalMcpState | null;
  localMcpError: string;
}

export const initialHarnessState = (): HarnessState => ({
  harnessMachines: [],
  harnessLoaded: false,
  activeHarnessMachineId: null,
  harnessMessages: {},
  harnessPresence: { present_token_id: null, present_updated_at: null },
  harnessCleanupDays: 7,
  localMcp: null,
  localMcpError: "",
});

export function createHarnessSlice<S extends HarnessState>(): StateCreator<S, [], [], HarnessState> {
  return () => initialHarnessState();
}

export function accountBinding(local: LocalMcpState | null, server: string, userId?: string | null) {
  const owner = local?.account;
  return owner && owner.server_url === server && owner.user_id === userId ? local.binding : null;
}

// chrono 会省略整秒的小数部分，也可能输出微秒。保留同一毫秒内事件的先后次序。
function timestamp(value: string | null) {
  if (!value) return -Infinity;
  const ms = Date.parse(value);
  if (!Number.isFinite(ms)) return -Infinity;
  const micros = /\.\d{3}(\d{1,3})/.exec(value)?.[1] ?? "";
  return ms * 1000 + Number(micros.padEnd(3, "0"));
}

export function latestPresence(current: HarnessPresence, incoming: HarnessPresence) {
  return timestamp(current.present_updated_at) > timestamp(incoming.present_updated_at) ? current : incoming;
}

export function sortHarnessMachines(list: HarnessMachineView[]) {
  return [...list].sort((a, b) =>
    timestamp(b.last_message_at) - timestamp(a.last_message_at) ||
    timestamp(b.created_at) - timestamp(a.created_at) || a.id.localeCompare(b.id),
  );
}

export function upsertHarnessMachine(list: HarnessMachineView[], machine: HarnessMachineView) {
  return sortHarnessMachines([...list.filter((m) => m.id !== machine.id), machine]);
}

export function upsertHarnessMessage(list: HarnessMessageView[], message: HarnessMessageView) {
  return [...list.filter((m) => m.id !== message.id && m.seq !== message.seq), message]
    .sort((a, b) => a.seq - b.seq);
}

export function applyHarnessEvent(
  state: HarnessState,
  event: string,
  data: Record<string, unknown>,
): Partial<HarnessState> {
  switch (event) {
    case "presence_updated": {
      const presence = data as unknown as HarnessPresence;
      if (latestPresence(state.harnessPresence, presence) !== presence) return {};
      return {
        harnessPresence: presence,
        harnessMachines: state.harnessMachines.map((m) => ({
          ...m, is_present: m.id === presence.present_token_id,
        })),
      };
    }
    case "machine_upserted":
    case "message_created": {
      const machine = data.machine as HarnessMachineView | undefined;
      if (!machine?.id) return {};
      const harnessMachines = upsertHarnessMachine(state.harnessMachines, machine);
      const message = data.message as HarnessMessageView | undefined;
      const previous = state.harnessMessages[machine.id];
      if (!message?.id || message.machine_id !== machine.id || (!previous && state.activeHarnessMachineId !== machine.id)) {
        return { harnessMachines };
      }
      return {
        harnessMachines,
        harnessMessages: {
          ...state.harnessMessages,
          [machine.id]: upsertHarnessMessage(previous ?? [], message),
        },
      };
    }
    case "machine_deleted":
    case "machine_cleared": {
      const id = data.machine_id;
      if (typeof id !== "string") return {};
      const harnessMessages = { ...state.harnessMessages };
      delete harnessMessages[id];
      if (event === "machine_cleared") return { harnessMessages };
      return {
        harnessMachines: state.harnessMachines.filter((m) => m.id !== id),
        activeHarnessMachineId: state.activeHarnessMachineId === id ? null : state.activeHarnessMachineId,
        harnessMessages,
      };
    }
    default:
      return {};
  }
}

export function harnessRailSummary(machines: HarnessMachineView[]) {
  return machines.reduce((total, machine) => total + Math.max(0, machine.unread_count), 0);
}
