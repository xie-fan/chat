// @chat-notify-managed v1
import { promises as fs } from "node:fs";

function readConfig(signal) {
  return fs.readFile(__CHAT_CONFIG__, { encoding: "utf8", signal });
}

function isSubagent(ctx) {
  return ctx?.agentKind === "sub" || ctx?.sessionManager?.getHeader?.()?.parentSession;
}

function sessionId(ctx) {
  const manager = ctx?.sessionManager;
  const id = manager?.getSessionId?.() ?? manager?.getHeader?.()?.id;
  return typeof id === "string" && id.trim() ? id.trim() : undefined;
}

function sessionKey(ctx) {
  const manager = ctx?.sessionManager;
  return sessionId(ctx) ?? manager ?? ctx;
}

function assistantText(message) {
  if (message?.role !== "assistant") return "";
  const content = message.content;
  const text = typeof content === "string" ? content : (Array.isArray(content) ? content : [])
    .filter(part => part?.type === "text").map(part => part.text).join("");
  return text.trim() ? text : "";
}

function lastAssistantText(messages) {
  if (!Array.isArray(messages)) return "";
  for (let i = messages.length - 1; i >= 0; i--) {
    const text = assistantText(messages[i]);
    if (text) return text;
  }
  return "";
}

export default function chatNotify(pi) {
  const assistants = new Map();
  const inflight = new Set();
  function send(kind, payload) {
    const pending = notify("Pi", kind, payload).finally(() => inflight.delete(pending));
    inflight.add(pending);
  }
  // Keep interactive callbacks synchronous, but let one-shot sessions finish their POSTs.
  pi.on("session_shutdown", () => Promise.allSettled(inflight));

  function reset(_event, ctx) {
    assistants.delete(sessionKey(ctx));
  }
  pi.on("before_agent_start", reset);
  pi.on("agent_start", reset);
  pi.on("message_end", (event, ctx) => {
    const message = event?.message;
    if (message?.role !== "assistant" || isSubagent(ctx)) return;
    const key = sessionKey(ctx);
    const text = assistantText(message) || assistants.get(key)?.text;
    assistants.set(key, { text, stopReason: message.stopReason, error: message.errorMessage });
    if (assistants.size > 64) assistants.delete(assistants.keys().next().value);
  });
  pi.on("agent_end", (event, ctx) => {
    if (isSubagent(ctx) || event?.willContinue === true) return;
    const key = sessionKey(ctx);
    const last = assistants.get(key);
    assistants.delete(key);
    if (event?.aborted || ctx?.signal?.aborted ||
        event?.stopReason === "aborted" || event?.canceled || event?.cancelled ||
        event?.reason === "aborted" || event?.reason?.kind === "aborted" ||
        last?.stopReason === "aborted" || event?.messages?.at(-1)?.stopReason === "aborted") return;
    send("done", {
      cwd: ctx?.cwd, session_id: sessionId(ctx),
      last_assistant_message: last?.text || lastAssistantText(event?.messages),
      hook_event_name: "agent_end",
      terminationReason: last?.stopReason === "error" ? "ERROR" : undefined, error: last?.error,
    });
  });
  pi.on("tool_approval_requested", (event, ctx) => {
    if (isSubagent(ctx)) return;
    send("approval", {
      cwd: ctx?.cwd, session_id: sessionId(ctx),
      tool_name: event?.toolName ?? event?.tool_name,
      reason: event?.reason, hook_event_name: "tool_approval_requested",
    });
  });
}
