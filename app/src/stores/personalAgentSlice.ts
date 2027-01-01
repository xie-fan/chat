import type { StateCreator } from "zustand";
import type { PersonalAgentView } from "../types";

export type PersonalAgentStatus = "idle" | "loading" | "ready" | "unsupported" | "error";

export interface PersonalAgentTaskEventSignal {
  seq: number;
  convId: string;
  messageIds: string[];
  recalled?: boolean;
}

export interface PersonalAgentState {
  personalAgent: PersonalAgentView | null;
  personalAgentAccountKey: string | null;
  personalAgentStatus: PersonalAgentStatus;
  personalAgentError: string;
  personalAgentRevision: number;
  personalAgentSettingsJump: number;
  personalAgentTaskEvent: PersonalAgentTaskEventSignal | null;
}

export const initialPersonalAgentState = (): PersonalAgentState => ({
  personalAgent: null,
  personalAgentAccountKey: null,
  personalAgentStatus: "idle",
  personalAgentError: "",
  personalAgentRevision: 0,
  personalAgentSettingsJump: 0,
  personalAgentTaskEvent: null,
});

export function createPersonalAgentSlice<S extends PersonalAgentState>(): StateCreator<
  S,
  [],
  [],
  PersonalAgentState
> {
  return () => initialPersonalAgentState();
}

export function personalAgentAccountKeyOf(
  server: string,
  userId: string | null | undefined,
): string | null {
  return userId ? `${server}|${userId}` : null;
}

/** 仅返回与当前账号严格匹配的个人 Agent 状态；无 accountKey 约束时直接读当前视图。 */
export function selectPersonalAgent(
  state: Pick<PersonalAgentState, "personalAgent" | "personalAgentAccountKey">,
  accountKey?: string | null,
): PersonalAgentView | null {
  if (!state.personalAgent) return null;
  if (accountKey !== undefined && state.personalAgentAccountKey !== accountKey) return null;
  return state.personalAgent;
}

/** 严格按 dm_id 识别唯一个人 Agent 私聊（禁止按名字或 account_kind 猜测）。 */
export function isPersonalAgentDm(
  pa: PersonalAgentView | null | undefined,
  convId: string | null | undefined,
): boolean {
  return Boolean(convId && pa?.dm_id && pa.dm_id === convId);
}

/** 严格按 enabled + dm_id 识别当前启用中的个人 Agent 私聊。 */
export function isPersonalAgentActiveDm(
  pa: PersonalAgentView | null | undefined,
  convId: string | null | undefined,
): boolean {
  return Boolean(pa?.enabled && isPersonalAgentDm(pa, convId));
}

/** 严格按 agent_user_id 识别个人 Agent 账号。 */
export function isPersonalAgentUser(
  pa: PersonalAgentView | null | undefined,
  userId: string | null | undefined,
): boolean {
  return Boolean(userId && pa?.agent_user_id && pa.agent_user_id === userId);
}

export function isPersonalAgentEnabled(pa: PersonalAgentView | null | undefined): boolean {
  return Boolean(pa?.enabled && pa.dm_id && pa.agent_user_id);
}

export function paTimestamp(value: string | null | undefined): number {
  if (!value) return -Infinity;
  const ms = Date.parse(value);
  if (!Number.isFinite(ms)) return -Infinity;
  const micros = /\.\d{3}(\d{1,3})/.exec(value)?.[1] ?? "";
  return ms * 1000 + Number(micros.padEnd(3, "0"));
}

/** 跨窗口同步用：按 updated_at 与 avatar_version 判定 incoming 是否严格更新。 */
export function isNewerPersonalAgentView(
  current: PersonalAgentView | null,
  incoming: PersonalAgentView,
): boolean {
  if (!current) return true;
  if (!current.agent_user_id && incoming.agent_user_id) return true;
  const curTs = paTimestamp(current.updated_at);
  const nextTs = paTimestamp(incoming.updated_at);
  if (nextTs !== curTs) return nextTs > curTs;
  return incoming.avatar_version > current.avatar_version;
}
