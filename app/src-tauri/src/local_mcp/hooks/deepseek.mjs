// @chat-notify-managed v1
import { promises as fs } from "node:fs";

export const name = "chat-notify";
export const inject = [];

function readConfig(signal) {
  return fs.readFile(__CHAT_CONFIG__, { encoding: "utf8", signal });
}

function sessionId(session) {
  const id = session?.id ?? session?.header?.id;
  return typeof id === "string" && id.trim() ? id.trim() : undefined;
}

function sessionKey(session) {
  return sessionId(session) ?? session;
}

function internalTurn(turn) {
  return turn?.sawInternal && !turn.sawUser;
}

function isSubagent(session) {
  const header = session?.header ?? session?.meta;
  return header?.origin === "subagent" || header?.parentSession || (header?.delegationDepth ?? 0) > 0;
}

export function apply(ctx) {
  const turns = new Map();
  function cwd(session) {
    return ctx.get?.("workingDirectory")?.get?.(session) ?? session?.header?.cwd ?? session?.cwd;
  }

  ctx.on("session/event", (session, event) => {
    if (!["turn/start", "user/message", "assistant/message", "turn/end"].includes(event?.type)) return;
    if (isSubagent(session)) return;
    const key = sessionKey(session);
    let turn = turns.get(key);
    if (event.type === "turn/start" || !turn) {
      turn = { texts: [], sawUser: false, sawInternal: false };
      turns.set(key, turn);
      if (turns.size > 64) turns.delete(turns.keys().next().value);
    }
    switch (event.type) {
      case "user/message": {
        const kind = event.data?.source?.kind;
        if (!kind || kind === "user") turn.sawUser = true;
        else turn.sawInternal = true;
        break;
      }
      case "assistant/message": {
        const content = event.data?.message?.content;
        const text = typeof content === "string" ? content : (Array.isArray(content) ? content : [])
          .filter(part => part?.type === "text").map(part => part.text).join("");
        if (text.trim()) turn.texts = [text];
        break;
      }
      case "turn/end": {
        turns.delete(key);
        const reason = event.data?.reason;
        if (internalTurn(turn) ||
            ["aborted", "interrupted", "forked"].includes(reason?.kind)) return;
        void notify("DeepSeek Harness", "done", {
          cwd: cwd(session),
          session_id: sessionId(session),
          turn_id: event.data?.turnId ?? event.data?.turn_id,
          last_assistant_message: turn.texts.at(-1), reason,
          error: reason?.kind === "error" ? reason.error?.message || reason.error?.code : undefined,
          hook_event_name: "turn/end",
        });
        break;
      }
    }
  });

  // The desktop answerer terminates the waterfall. Delegate before inspecting the request.
  ctx.on("approval/request", (request, next) => {
    const result = next();
    const session = request?.agent?.session;
    if (!isSubagent(session) && !internalTurn(turns.get(sessionKey(session)))) {
      void notify("DeepSeek Harness", "approval", {
        cwd: cwd(session), session_id: sessionId(session), tool_name: request?.toolName,
        reason: request?.reason, hook_event_name: "approval/request",
      });
    }
    return result;
  }, { prepend: true });
}
