// Included in each standalone hook. Resolve the current desktop binding on every event.
async function notify(harness, kind, payload, event = "") {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 3000);
  try {
    const { port, local_secret } = JSON.parse(await readConfig(controller.signal));
    if (!Number.isInteger(port) || port < 1 || port > 65535 || !local_secret) return;
    const url = new URL("http://127.0.0.1:" + port + "/hook/notify");
    if (harness) url.searchParams.set("harness", harness);
    if (kind) url.searchParams.set("kind", kind);
    if (event) url.searchParams.set("event", event);
    const response = await fetch(url, {
      method: "POST",
      redirect: "error",
      headers: { Authorization: "Bearer " + local_secret, "Content-Type": "application/json" },
      body: JSON.stringify(payload),
      signal: controller.signal,
    });
    await response.body?.cancel();
  } catch {
    // A missing config or offline desktop must not interrupt the harness.
  } finally {
    clearTimeout(timer);
  }
}
