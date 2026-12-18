import { useEffect, useRef, useState } from "react";
import { harnessApi, isDesktopShell, session } from "../../api";
import { localMcpApi } from "../../localMcp";
import { applyHarnessEvent, setState, useAppSelector } from "../../store";
import { bindStyles } from "../../styles/cx";
import type { HarnessMachineView, HarnessPolicy, LocalMcpState } from "../../types";
import { refreshHarnessMachines, updateHarnessMachine } from "../../ws";
import { CheckIcon, CopyIcon, TrashIcon } from "../icons";
import { confirmDialog } from "../Modal";
import styles from "./HarnessSettings.module.css";

const cx = bindStyles(styles);

let lastCopyAnnounced = "";

async function copyWithFallback(text: string): Promise<boolean> {
  if (!text) return false;
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // fall through to legacy copy
  }
  const previousFocus = document.activeElement as HTMLElement | null;
  const field = document.createElement("textarea");
  field.value = text;
  field.setAttribute("readonly", "");
  field.style.cssText = "position:fixed;inset-block-start:0;opacity:0";
  document.body.append(field);
  field.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    field.remove();
    previousFocus?.focus?.({ preventScroll: true });
  }
}

function CopyTextButton({
  text,
  label,
  ariaLabel,
  testId,
}: {
  text: string;
  label: string;
  ariaLabel?: string;
  testId?: string;
}) {
  const [state, setCopyState] = useState<"idle" | "ok" | "fail">("idle");
  const [liveText, setLiveText] = useState("");
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current) clearTimeout(timerRef.current);
    },
    [],
  );

  const onCopy = async () => {
    if (timerRef.current) clearTimeout(timerRef.current);
    const ok = await copyWithFallback(text);
    setCopyState(ok ? "ok" : "fail");
    let msg = ok ? "已复制" : "复制失败";
    if (msg === lastCopyAnnounced) msg += "\u00A0";
    lastCopyAnnounced = msg;
    setLiveText("");
    requestAnimationFrame(() => setLiveText(msg));
    timerRef.current = setTimeout(() => {
      setCopyState("idle");
      setLiveText("");
    }, 2000);
  };

  return (
    <span className={cx("copy-wrap")}>
      <button
        type="button"
        className={cx("ghost-btn")}
        data-testid={testId}
        data-copied={state === "ok" ? "" : undefined}
        data-failed={state === "fail" ? "" : undefined}
        aria-label={ariaLabel}
        onClick={() => void onCopy()}
      >
        {state === "ok" ? <CheckIcon size={14} /> : <CopyIcon />}
        <span>{label}</span>
      </button>
      <span
        role="status"
        className={cx(
          `copy-tip${state !== "idle" ? " copy-tip-visible" : ""}${state === "fail" ? " copy-tip-failed" : ""}`,
        )}
      >
        {liveText}
      </span>
    </span>
  );
}

const rules = [
  "任务完成、需要确认或需要审批时，调用一次 chat_notify，kind 分别用 done、question、approval。",
  "通知为单向，发送后正常结束。收到 skipped: true 时停止重试，无需等待 Chat 回复。",
  "仅当用户明确要求本次任务始终通知 Chat 时，才传 force: true。",
].join("\n");

function Snippet({ title, text }: { title: string; text: string }) {
  return (
    <div className={styles.snippet}>
      <details>
        <summary>{title}</summary>
        <pre>{text}</pre>
      </details>
      <CopyTextButton label="复制" ariaLabel={`复制${title}`} text={text} />
    </div>
  );
}

function Snippets({ local }: { local: LocalMcpState }) {
  const [event, setEvent] = useState("PermissionRequest");
  const base = `http://127.0.0.1:${local.port}`;
  const auth = `Bearer ${local.local_secret}`;
  const mcp = { mcpServers: { chat: { type: "http", url: base + "/mcp", headers: { Authorization: auth } } } };
  const command = `node -e "fetch('${base}/hook/notify',{method:'POST',headers:{Authorization:'${auth}','Content-Type':'application/json'},body:JSON.stringify({content:'Claude Code 正在等待审批',harness:'Claude Code'})})"`;
  const hook = { hooks: { [event]: [{
    ...(event === "Notification" && { matcher: "permission_prompt" }),
    hooks: [{ type: "command", command, timeout: 8 }],
  }] } };
  return (
    <section>
      <h3>接入配置</h3>
      <Snippet title="本机 MCP 配置 JSON" text={JSON.stringify(mcp, null, 2)} />
      <label className={styles.row}>Claude Code 触发事件
        <select aria-label="Claude Code 触发事件" value={event} onChange={(e) => setEvent(e.target.value)}>
          <option>PermissionRequest</option><option>Notification</option>
        </select>
      </label>
      <Snippet title="Hook 审批提醒示例（Node.js 18+）" text={JSON.stringify(hook, null, 2)} />
      <Snippet title="通用 Rules 模板（Claude Code / Codex / Antigravity / Pi）" text={rules} />
    </section>
  );
}

type Run = (action: () => Promise<void>) => void;

function LocalServer({ local, run }: { local: LocalMcpState; run: Run }) {
  const binding = local.binding;
  const [name, setName] = useState(binding?.machine_name ?? local.hostname);
  const [port, setPort] = useState(String(local.port));
  const online = binding?.enabled && local.running;
  useEffect(() => setName(binding?.machine_name ?? local.hostname), [binding?.machine_name, local.hostname]);
  useEffect(() => setPort(String(local.port)), [local.port]);

  const rename = async () => {
    if (!binding || !name.trim() || name.trim() === binding.machine_name) return;
    await updateHarnessMachine(binding.machine_id, { name: name.trim() });
  };
  const toggle = async () => {
    if (!binding) return localMcpApi.register(name.trim());
    const gen = session();
    if (!binding.enabled) await rename();
    if (gen !== session()) return;
    await localMcpApi.options({ enabled: !binding.enabled }, binding.machine_id);
    if (binding.enabled && gen === session()) await harnessApi.away(binding.machine_id);
  };
  const savePort = async () => {
    if (!Number.isInteger(+port) || +port < 1 || +port > 65535) throw new Error("端口范围为 1 至 65535");
    await localMcpApi.port(+port);
  };

  return (
    <>
      <section>
        <div className={styles.row}>
          <div><h3>本机 MCP 服务</h3>
            <span role="status" className={online ? styles.online : styles.muted}>
              {local.error ? "监听失败" : online ? `运行中 · 127.0.0.1:${local.port}` : "未启用"}
            </span>
          </div>
          <input type="checkbox" role="switch" aria-label="启用本机 MCP" checked={!!binding?.enabled}
            disabled={!binding?.enabled && !name.trim()} onChange={() => run(toggle)} />
        </div>
        {local.error && <p role="alert">{local.error}</p>}
        <div className={styles.row}>
          <label>机器名称<input value={name} maxLength={60} onChange={(e) => setName(e.target.value)} /></label>
          {binding && <button disabled={!name.trim() || name.trim() === binding.machine_name}
            onClick={() => run(rename)}>保存名称</button>}
        </div>
        <div className={styles.row}>
          <label>端口<input type="number" min={1} max={65535} value={port} onChange={(e) => setPort(e.target.value)} /></label>
          <button disabled={local.running && +port === local.port} onClick={() => run(savePort)}>
            {local.error && +port === local.port ? "重试监听" : "应用端口"}
          </button>
        </div>
        <label className={styles.row}>锁屏、睡眠或退出时自动离开
          <input type="checkbox" role="switch" checked={binding?.auto_away_on_lock ?? true} disabled={!binding}
            onChange={(e) => run(() => localMcpApi.options({ auto_away_on_lock: e.target.checked }))} />
        </label>
        <label className={styles.row}>从托盘打开或切回 Chat 并操作时自动在场
          <input type="checkbox" role="switch" checked={binding?.auto_present_on_focus ?? true} disabled={!binding}
            onChange={(e) => run(() => localMcpApi.options({ auto_present_on_focus: e.target.checked }))} />
        </label>
      </section>
      {online && <Snippets local={local} />}
    </>
  );
}

function MachineRow({ machine, run }: { machine: HarnessMachineView; run: Run }) {
  const [name, setName] = useState(machine.name);
  const local = useAppSelector((s) => s.localMcp?.binding?.machine_id === machine.id);
  useEffect(() => setName(machine.name), [machine.name]);
  const update = (patch: { name?: string; send_policy?: HarnessPolicy }) => updateHarnessMachine(machine.id, patch);
  const remove = async () => {
    const gen = session();
    if (!await confirmDialog(`将删除「${machine.name}」的绑定、通知和附件。`, {
      title: "删除机器？", danger: true, okText: "删除",
    }) || gen !== session()) return;
    await harnessApi.deleteMachine(machine.id);
    if (gen !== session()) return;
    setState((s) => applyHarnessEvent(s, "machine_deleted", { machine_id: machine.id }));
    await refreshHarnessMachines();
  };
  return (
    <div className={styles.machine}>
      <div>
        <input aria-label={`机器名称 ${machine.name}`} value={name} maxLength={60} onChange={(e) => setName(e.target.value)} />
        <small>{local && "本机 · "}{machine.online ? "在线" : "离线"} · {machine.message_count} 条通知</small>
      </div>
      {name.trim() !== machine.name && <button disabled={!name.trim()} onClick={() => run(() => update({ name: name.trim() }))}>保存</button>}
      <select aria-label={`${machine.name} 发送策略`} value={machine.send_policy}
        onChange={(e) => run(() => update({ send_policy: e.target.value as HarnessPolicy }))}>
        <option value="auto">跟随位置</option><option value="always">永远接收</option><option value="muted">永久静音</option>
      </select>
      <button aria-label={`删除 ${machine.name}`} className={styles.remove} onClick={() => run(remove)}><TrashIcon /></button>
    </div>
  );
}

export default function HarnessSettings() {
  const desktop = isDesktopShell();
  const machines = useAppSelector((s) => s.harnessMachines);
  const local = useAppSelector((s) => s.localMcp);
  const localError = useAppSelector((s) => s.localMcpError);
  const days = useAppSelector((s) => s.harnessCleanupDays);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    void refreshHarnessMachines().catch((e) => setError(String(e)));
  }, []);
  const run: Run = (action) => {
    if (busy) return;
    setBusy(true);
    setError("");
    void action().catch((e) => setError(String(e))).finally(() => setBusy(false));
  };
  const retention = async (value: number) => {
    const gen = session();
    const result = await harnessApi.updateSettings(value);
    if (gen === session()) setState({ harnessCleanupDays: result.auto_cleanup_days });
  };

  return (
    <fieldset className={styles.settings} disabled={busy}>
      {(error || localError) && <p role="alert">{error || localError}</p>}
      {desktop ? local ? <LocalServer local={local} run={run} /> :
        !localError && <p>正在读取本机配置…</p> :
        <p className={styles.note}>MCP 服务在 Chat 桌面端运行。请在需要发送通知的电脑上打开「设置 → 本机 MCP」并启用服务。</p>}
      <section>
        <h3>已注册的机器</h3>
        {machines.length ? machines.map((machine) => <MachineRow key={machine.id} machine={machine} run={run} />) :
          <p className={styles.muted}>暂无已注册的机器</p>}
      </section>
      <section>
        <label className={styles.row}>
          <span>通知与附件保留时间</span>
          <select value={days} onChange={(e) => run(() => retention(Number(e.target.value)))}>
            {[3, 7, 30, 0].map((n) => <option value={n} key={n}>{n ? `${n} 天` : "仅手动"}</option>)}
          </select>
        </label>
      </section>
    </fieldset>
  );
}
