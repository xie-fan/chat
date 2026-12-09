import type { StateCreator } from "zustand";
import type { UserPublic } from "../types";

export interface PresenceState {
  online: Record<string, boolean>;
  /** conv_id -> { user, ts } 正在输入 */
  typing: Record<string, { user: UserPublic; ts: number }>;
}

export const initialPresenceState = (): PresenceState => ({
  online: {},
  typing: {},
});

export function createPresenceSlice<S extends PresenceState>(): StateCreator<
  S,
  [],
  [],
  PresenceState
> {
  return () => initialPresenceState();
}
