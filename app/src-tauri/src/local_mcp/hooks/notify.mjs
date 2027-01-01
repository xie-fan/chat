// Included in each standalone hook. Resolve the current desktop binding on every event.
function canonicalHarness(raw) {
  const low = String(raw || "").trim().toLowerCase();
  if (!low) return "";
  if (low === "codex" || low.startsWith("codex")) return "codex";
  if (low === "claude" || low.startsWith("claude")) return "claude";
  if (low === "pi" || low.startsWith("pi-") || low.includes("-pi-")) return "pi";
  if (low === "deepseek" || low.startsWith("deepseek") || low === "dsh" || low.startsWith("dsh-")) return "deepseek";
  if (low === "antigravity" || low.startsWith("antigravity")) return "antigravity";
  return "";
}

function effectiveKind(kind, payload, event) {
  const explicit = typeof payload?.kind === "string" && payload.kind.trim()
    ? payload.kind.trim().toLowerCase()
    : String(kind || "").trim().toLowerCase();
  if (explicit) return explicit;
  const ev = payload?.hook_event_name || payload?.hookEventName || event || "";
  return ["Stop", "agent_end", "turn/end"].includes(ev) ? "done" : "approval";
}

function allocateStableEventId() {
  const rand = globalThis.crypto?.randomUUID?.()
    ?? (Date.now().toString(36) + "-" + Math.random().toString(36).slice(2, 12));
  return "hk-" + rand;
}

async function notify(harness, kind, payload, event = "") {
  const env = globalThis.process?.env;
  const managedExec = env?.CHAT_PA_MANAGED_EXEC === "1";
  const managedExecutor = canonicalHarness(env?.CHAT_PA_MANAGED_EXECUTOR);
  const targetExecutor = canonicalHarness(payload?.harness || harness);
  const resolvedKind = effectiveKind(kind, payload, event);
  const managedMatch = Boolean(
    managedExec && managedExecutor && (!targetExecutor || managedExecutor === targetExecutor),
  );
  // 主动派发的 CLI 子进程结束由宿主进程直接回报结果，源头抑制冗余 done Hook，避免双路竞态；保留 approval/question。
  if (managedMatch && resolvedKind === "done") return;

  const bodyObj = payload && typeof payload === "object" && !Array.isArray(payload) ? { ...payload } : {};
  if (managedMatch) {
    if (env?.CHAT_PA_MANAGED_TASK_ID && !bodyObj.managed_task_id && !bodyObj.managedTaskId) {
      bodyObj.managed_task_id = env.CHAT_PA_MANAGED_TASK_ID;
    }
    if (env?.CHAT_PA_MANAGED_OP_ID && !bodyObj.managed_op_id && !bodyObj.managedOpId) {
      bodyObj.managed_op_id = env.CHAT_PA_MANAGED_OP_ID;
    }
  }
  const hasEventId = (bodyObj.event_id != null && String(bodyObj.event_id).trim() !== "")
    || (bodyObj.eventId != null && String(bodyObj.eventId).trim() !== "");
  if (!hasEventId) {
    bodyObj.event_id = allocateStableEventId();
  }
  const serialized = JSON.stringify(bodyObj);

  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 3000);
  try {
    const { port, local_secret } = JSON.parse(await readConfig(controller.signal));
    if (!Number.isInteger(port) || port < 1 || port > 65535 || !local_secret) return;
    const url = new URL("http://127.0.0.1:" + port + "/hook/notify");
    if (harness) url.searchParams.set("harness", harness);
    if (kind) url.searchParams.set("kind", kind);
    if (event) url.searchParams.set("event", event);
    // 首次上报前已分配稳定 event_id，遇到瞬时网络/5xx 故障重试时复用完全相同的 body 与 event_id。
    for (let attempt = 0; attempt < 2; attempt++) {
      try {
        const response = await fetch(url, {
          method: "POST",
          redirect: "error",
          headers: { Authorization: "Bearer " + local_secret, "Content-Type": "application/json" },
          body: serialized,
          signal: controller.signal,
        });
        await response?.body?.cancel?.();
        if (!response || response.ok || typeof response.status !== "number" || response.status < 500) return;
      } catch {
        if (controller.signal.aborted || attempt === 1) return;
      }
    }
  } catch {
    // A missing config or offline desktop must not interrupt the harness.
  } finally {
    clearTimeout(timer);
  }
}
