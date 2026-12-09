import type { UserPublic } from "../types";
import { createStore } from "./createStore";

export interface PresenceState {
  online: Record<string, boolean>;
  /** conv_id -> { user, ts } 正在输入 */
  typing: Record<string, { user: UserPublic; ts: number }>;
}

const initialPresenceState = (): PresenceState => ({
  online: {},
  typing: {},
});

export const presenceStore = createStore<PresenceState>(initialPresenceState);

export const usePresenceStore = presenceStore.useStore;

export function clearTypingForConv(convId: string): void {
  presenceStore.setState((s) => {
    if (!(convId in s.typing)) return {};
    const next = { ...s.typing };
    delete next[convId];
    return { typing: next };
  });
}
