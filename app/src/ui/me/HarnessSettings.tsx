import { useEffect, useRef, useState } from "react";
import { harnessApi, isDesktopShell, session } from "../../api";
import { localMcpApi } from "../../localMcp";
import { applyHarnessEvent, setState, useAppSelector } from "../../store";
import { bindStyles } from "../../styles/cx";
import type { HarnessHookStatus, HarnessMachineView, HarnessPolicy, LocalMcpState } from "../../types";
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
  "已配置自动通知 Hook 时，普通任务完成由 Hook 通知，避免重复发送 done。没有对应 Hook 的 Harness 可调用一次 chat_notify 发送 done 或 approval。",
  "发送本机附件（file_path）或任务中途需要确认（kind: question）时调用 chat_notify。仅当用户明确要求始终通知时传 force: true。",
  "通知为单向，发送后正常结束。收到 skipped: true 时停止重试，无需等待 Chat 回复。",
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
  // 路径在 shell 的双引号和 Node 的单引号内各解析一次，用 JS 转义保留特殊字符。
  const path = local.config_path.replace(/[\\'"%$!\x60\r\n]/g, (c) => "\\x" + c.charCodeAt(0).toString(16).padStart(2, "0"));
  const command = [
    `node -e "try{const config=require('${path}');`,
    "fetch('http://127.0.0.1:'+config.port+'/hook/notify',{method:'POST',redirect:'error',signal:AbortSignal.timeout(3000),",
    "headers:{Authorization:'Bearer '+config.local_secret,'Content-Type':'application/json'},",
    `body:JSON.stringify({harness:'Claude Code',kind:'approval'})}).catch(()=>{})}catch{}"`,
  ].join("");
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
      <Snippet title="通用 Rules 模板（Claude Code / Codex / Antigravity / Pi / DeepSeek Harness）" text={rules} />
    </section>
  );
}

type Run = (action: () => Promise<void>) => void;

function useMountedRef() {
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => { mounted.current = false; };
  }, []);
  return mounted;
}

const hookLabels = { installed: "已配置", outdated: "需更新", not_installed: "未配置", error: "配置异常" };

function HookSettings({ run }: { run: Run }) {
  const mounted = useMountedRef();
  const [hooks, setHooks] = useState<HarnessHookStatus[] | null>(null);
  const [error, setError] = useState("");
  useEffect(() => {
    let active = true;
    void localMcpApi.listHooks().then(
      (items) => { if (active) setHooks(items); },
      (e) => { if (active) setError(String(e)); },
    );
    return () => { active = false; };
  }, []);

  const update = (action: () => Promise<HarnessHookStatus[]>) => run(async () => {
    setError("");
    try {
      const items = await action();
      if (mounted.current) setHooks(items);
    } catch (e) {
      if (mounted.current) setError(String(e));
    }
  });
  const install = (id: HarnessHookStatus["id"] | "all") => update(() => localMcpApi.installHook(id));
  const loading = hooks === null && !error;
  const canInstall = hooks?.some(({ detected, status }) => detected && (status === "not_installed" || status === "outdated"));
  return (
    <section>
      <div className={cx("row hookHeader")}>
        <h3>自动通知 Hook</h3>
        <button disabled={loading} onClick={() => update(localMcpApi.listHooks)}>重新检测</button>
        <button disabled={!canInstall} onClick={() => install("all")}>一键配置全部</button>
      </div>
      {loading && <p className={styles.muted} role="status">正在检测本机工具…</p>}
      {error && <p role="alert">{error}</p>}
      {hooks?.map(({ id, name, status, detected, events, config_path, note }) => {
        const installed = status === "installed";
        const outdated = status === "outdated";
        const failed = status === "error";
        const action = failed ? "重试" : outdated ? "更新" : "配置";
        return (
          <div key={id} className={styles.hook}>
            <div>
              <strong>{name}</strong>
              <span className={failed ? styles.hookError : installed ? styles.online : styles.muted}>
                {!detected && status === "not_installed" ? "未检测到" : hookLabels[status]}
              </span>
              <small>{events.join(" · ")}</small>
              <small title={config_path}>{config_path}</small>
              {note && <small role={failed ? "alert" : undefined}>{note}</small>}
            </div>
            {(failed || outdated || (detected && !installed)) &&
              <button aria-label={action + " " + name} onClick={() => install(id)}>{action}</button>}
            {(installed || outdated) &&
              <button aria-label={"卸载 " + name} onClick={() => update(() => localMcpApi.uninstallHook(id))}>卸载</button>}
          </div>
        );
      })}
    </section>
  );
}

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
      <HookSettings run={run} />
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
  const mounted = useMountedRef();
  const desktop = __IS_DESKTOP_TARGET__ && isDesktopShell();
  const machines = useAppSelector((s) => s.harnessMachines);
  const local = useAppSelector((s) => s.localMcp);
  const localError = useAppSelector((s) => s.localMcpError);
  const days = useAppSelector((s) => s.harnessCleanupDays);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    void refreshHarnessMachines().catch((e) => { if (mounted.current) setError(String(e)); });
  }, [mounted]);
  const run: Run = (action) => {
    if (busy) return;
    setBusy(true);
    setError("");
    void action()
      .catch((e) => { if (mounted.current) setError(String(e)); })
      .finally(() => { if (mounted.current) setBusy(false); });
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
