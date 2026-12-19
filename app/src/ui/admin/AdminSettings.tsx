import { useCallback, useEffect, useRef, useState } from "react";
import { admin, getServer } from "../../api";
import { inviteLink } from "../../invite";
import type { InviteView, RegistrationMode } from "../../types";
import { confirmDialog } from "../Modal";
import { bindStyles } from "../../styles/cx";
import styles from "./AdminPanel.module.css";

const cx = bindStyles(styles);

const MODES: { v: RegistrationMode; label: string }[] = [
  { v: "open", label: "开放注册" },
  { v: "invite", label: "仅限邀请" },
  { v: "closed", label: "关闭注册" },
];

function fmtTime(s: string | null) {
  return s ? new Date(s).toLocaleString() : "永久";
}

/** 状态标签：usable 由服务端算好，这里只补充不可用的原因 */
function inviteStatus(i: InviteView): { text: string; usable: boolean } {
  if (i.revoked_at) return { text: "已撤销", usable: false };
  if (i.expires_at && Date.parse(i.expires_at) <= Date.now())
    return { text: "已过期", usable: false };
  if (i.max_uses != null && i.uses >= i.max_uses) return { text: "已用完", usable: false };
  return { text: "可用", usable: i.usable };
}

export type AdminPart = "register" | "invites" | "quota" | "push" | "meeting" | "update";

/** 后台设置的一页，对应后台菜单的一个子项 */
export default function AdminSettings({ part }: { part: AdminPart }) {
  const [mode, setMode] = useState<RegistrationMode>("open");
  const [invites, setInvites] = useState<InviteView[]>([]);
  const [err, setErr] = useState("");
  const [saved, setSaved] = useState(false);
  const [switching, setSwitching] = useState(false);
  // V2 P2-1：每用户存储配额（MB 输入框字符串；0 = 不限）
  const [quota, setQuota] = useState("0");
  const [quotaSaving, setQuotaSaving] = useState(false);
  // V2 P3-3：ntfy 推送服务；令牌只写不读（输入框不回显，placeholder 提示是否已设置）
  const [ntfyBase, setNtfyBase] = useState("");
  const [ntfyToken, setNtfyToken] = useState("");
  const [ntfyTokenSet, setNtfyTokenSet] = useState(false);
  const [publicUrl, setPublicUrl] = useState("");
  const [pushSaving, setPushSaving] = useState(false);
  const [meetingUrl, setMeetingUrl] = useState("");
  const [meetingSaving, setMeetingSaving] = useState(false);
  const [updateRepo, setUpdateRepo] = useState("");
  const [updateSaving, setUpdateSaving] = useState(false);
  // 创建表单
  const [maxUses, setMaxUses] = useState<number | null>(1);
  const [expHours, setExpHours] = useState<number | null>(24 * 7);
  const [note, setNote] = useState("");
  const [creating, setCreating] = useState(false);
  const [copied, setCopied] = useState("");
  const copiedTimer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const load = useCallback(async () => {
    try {
      const [s, list] = await Promise.all([admin.settings(), admin.invites()]);
      setMode(s.registration_mode);
      setQuota(String(s.storage_quota_mb ?? 0));
      setNtfyBase(s.push_ntfy_base ?? "");
      setNtfyTokenSet(s.push_ntfy_token_set === true);
      setPublicUrl(s.public_url ?? "");
      setNtfyToken("");
      setMeetingUrl(s.meeting_base_url ?? "");
      setUpdateRepo(s.update_repo_url ?? "");
      setInvites(list);
      setErr("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载失败");
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const switchMode = async (v: RegistrationMode) => {
    if (v === mode || switching) return;
    setSwitching(true);
    setErr("");
    setSaved(false);
    try {
      const s = await admin.updateSettings({ registration_mode: v });
      setMode(s.registration_mode);
      setSaved(true);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setSwitching(false);
    }
  };

  // 存储配额：0-1048576 整数，0 = 不限；服务端也会再校验并返回文案
  const saveQuota = async () => {
    const q = Number(quota);
    if (!Number.isInteger(q) || q < 0 || q > 1048576) {
      setErr("配额必须是 0-1048576 的整数（0 = 不限）");
      return;
    }
    setQuotaSaving(true);
    setErr("");
    setSaved(false);
    try {
      const s = await admin.updateSettings({ storage_quota_mb: q });
      setQuota(String(s.storage_quota_mb ?? 0));
      setSaved(true);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setQuotaSaving(false);
    }
  };

  // ntfy 推送服务：地址类字段每次提交当前值；令牌只在输入了新值时发送（不回显）
  const savePush = async () => {
    setPushSaving(true);
    setErr("");
    setSaved(false);
    try {
      const patch: Parameters<typeof admin.updateSettings>[0] = {
        push_ntfy_base: ntfyBase.trim(),
        public_url: publicUrl.trim(),
      };
      const t = ntfyToken.trim();
      if (t) patch.push_ntfy_token = t;
      const s = await admin.updateSettings(patch);
      setNtfyBase(s.push_ntfy_base ?? "");
      setNtfyTokenSet(s.push_ntfy_token_set === true);
      setPublicUrl(s.public_url ?? "");
      setNtfyToken("");
      setSaved(true);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setPushSaving(false);
    }
  };

  const clearPushToken = async () => {
    if (
      !(await confirmDialog("清除 ntfy 访问令牌？自建服务器开了鉴权时推送会失败", {
        danger: true,
        okText: "清除",
      }))
    )
      return;
    setPushSaving(true);
    setErr("");
    try {
      const s = await admin.updateSettings({ push_ntfy_token: "" });
      setNtfyTokenSet(s.push_ntfy_token_set === true);
      setNtfyToken("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "清除失败");
    } finally {
      setPushSaving(false);
    }
  };

  const saveMeeting = async () => {
    setMeetingSaving(true);
    setErr("");
    setSaved(false);
    try {
      const s = await admin.updateSettings({ meeting_base_url: meetingUrl.trim() });
      setMeetingUrl(s.meeting_base_url ?? "");
      setSaved(true);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setMeetingSaving(false);
    }
  };
  const saveUpdateRepo = async () => {
    setUpdateSaving(true);
    setErr("");
    setSaved(false);
    try {
      const s = await admin.updateSettings({ update_repo_url: updateRepo.trim() });
      setUpdateRepo(s.update_repo_url ?? "");
      setSaved(true);
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setErr(e instanceof Error ? e.message : "保存失败");
    } finally {
      setUpdateSaving(false);
    }
  };
  const create = async () => {
    if (creating) return;
    setCreating(true);
    setErr("");
    try {
      await admin.createInvite({
        max_uses: maxUses,
        expires_in_hours: expHours,
        note: note.trim() || undefined,
      });
      setNote("");
      await load();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "创建失败");
    } finally {
      setCreating(false);
    }
  };

  const flashCopied = (what: string) => {
    setCopied(what);
    if (copiedTimer.current) clearTimeout(copiedTimer.current);
    copiedTimer.current = setTimeout(() => setCopied(""), 2000);
  };

  const copy = async (text: string, what: string) => {
    try {
      await navigator.clipboard.writeText(text);
      flashCopied(`${what}已复制`);
    } catch {
      // 剪贴板不可用（非安全上下文/权限被拒）→ 弹出手动复制
      window.prompt(`${what}复制失败，请手动复制：`, text);
    }
  };

  const copyLink = (i: InviteView) => {
    const link = inviteLink(getServer(), window.location.origin, i.code);
    // 没有可用的服务器基址（Tauri 未配置）时退化为只复制码
    void copy(link || i.code, link ? "邀请链接" : "邀请码");
  };

  const revoke = async (i: InviteView) => {
    if (
      !(await confirmDialog(`撤销邀请码 ${i.code}？已注册用户不受影响`, {
        danger: true,
        okText: "撤销",
      }))
    )
      return;
    try {
      await admin.revokeInvite(i.id);
      await load();
    } catch (e) {
      setErr(e instanceof Error ? e.message : "撤销失败");
    }
  };

  const errLine = err && <div className={cx("auth-err")}>{err}</div>;

  if (part === "quota")
    return (
      <div className={cx("card ad-settings")}>
        {errLine}
        <div className={cx("ad-form-stack")}>
          <label className={cx("ad-field")}>
            <span className={cx("ad-field-label")}>每用户存储配额（MB）</span>
            <div className={cx("row ad-quota")}>
              <input
                className={cx("ad-quota-input")}
                type="number"
                min={0}
                max={1048576}
                step={1}
                value={quota}
                disabled={quotaSaving}
                onChange={(e) => setQuota(e.target.value)}
              />
              <button
                className={cx("primary")}
                disabled={quotaSaving}
                onClick={() => void saveQuota()}
              >
                {quotaSaving ? "保存中…" : "保存配额"}
              </button>
              {saved && <span className={cx("muted ad-saved")}>已保存</span>}
            </div>
            <span className={cx("muted")}>填 0 表示不限制，上限 1048576 MB</span>
          </label>
        </div>
      </div>
    );

  if (part === "push")
    return (
      <div className={cx("card ad-settings")}>
        {errLine}
        <div className={cx("ad-push")}>
          <label className={cx("ad-field")}>
            <span className={cx("ad-field-label")}>ntfy 服务器地址</span>
            <input
              placeholder="如 https://ntfy.sh（留空则关闭推送）"
              value={ntfyBase}
              disabled={pushSaving}
              onChange={(e) => setNtfyBase(e.target.value)}
            />
          </label>
          <div className={cx("ad-field")}>
            <label className={cx("ad-field-label")} htmlFor="ad-ntfy-token">
              访问令牌（可选）
            </label>
            <div className={cx("row ad-inline-row")}>
              <input
                id="ad-ntfy-token"
                className={cx("grow")}
                type="password"
                placeholder={ntfyTokenSet ? "已设置，输入新值可更换" : "自建服务器开启鉴权时填写"}
                value={ntfyToken}
                disabled={pushSaving}
                onChange={(e) => setNtfyToken(e.target.value)}
              />
              {ntfyTokenSet && (
                <button disabled={pushSaving} onClick={() => void clearPushToken()}>
                  清除令牌
                </button>
              )}
            </div>
          </div>
          <label className={cx("ad-field")}>
            <span className={cx("ad-field-label")}>本服务对外访问地址（可选）</span>
            <input
              placeholder="如 https://chat.example.com（推送通知点击跳转用）"
              value={publicUrl}
              disabled={pushSaving}
              onChange={(e) => setPublicUrl(e.target.value)}
            />
          </label>
          <div className={cx("row ad-inline-row")}>
            <button className={cx("primary")} disabled={pushSaving} onClick={() => void savePush()}>
              {pushSaving ? "保存中…" : "保存推送设置"}
            </button>
            <span className={cx("muted")}>令牌只写不读；用户仅获取随机订阅地址</span>
            {saved && <span className={cx("muted ad-saved")}>已保存</span>}
          </div>
        </div>
      </div>
    );

  if (part === "meeting")
    return (
      <div className={cx("card ad-settings")}>
        {errLine}
        <div className={cx("ad-form-stack")}>
          <label className={cx("ad-field")}>
            <span className={cx("ad-field-label")}>视频会议服务地址</span>
            <div className={cx("row ad-quota")}>
              <input
                className={cx("grow")}
                value={meetingUrl}
                disabled={meetingSaving}
                placeholder="https://meet.jit.si（留空 = 关闭）"
                onChange={(e) => setMeetingUrl(e.target.value)}
              />
              <button
                className={cx("primary")}
                disabled={meetingSaving}
                onClick={() => void saveMeeting()}
              >
                {meetingSaving ? "保存中…" : "保存"}
              </button>
              {saved && <span className={cx("muted ad-saved")}>已保存</span>}
            </div>
            <span className={cx("muted")}>支持 Jitsi Meet 或自建会议实例地址；留空则隐藏发起会议入口</span>
          </label>
        </div>
      </div>
    );

  if (part === "update")
    return (
      <div className={cx("card ad-settings")}>
        {errLine}
        <div className={cx("ad-form-stack")}>
          <label className={cx("ad-field")}>
            <span className={cx("ad-field-label")}>客户端更新仓库地址</span>
            <div className={cx("row ad-quota")}>
              <input
                className={cx("grow")}
                value={updateRepo}
                disabled={updateSaving}
                placeholder="GitHub 仓库，如 xie-fan/chat 或完整仓库 URL"
                onChange={(e) => setUpdateRepo(e.target.value)}
              />
              <button
                className={cx("primary")}
                disabled={updateSaving}
                onClick={() => void saveUpdateRepo()}
              >
                {updateSaving ? "保存中…" : "保存"}
              </button>
              {saved && <span className={cx("muted ad-saved")}>已保存</span>}
            </div>
            <span className={cx("muted")}>
              客户端从该仓库最新 Release 拉取安装包（经本服务中转，兼容 Gitea）。留空使用默认配置，填 off 关闭。
            </span>
          </label>
        </div>
      </div>
    );

  if (part === "register")
    return (
      <div className={cx("card ad-settings")}>
        {errLine}
        <div className={cx("row ad-mode")}>
          {MODES.map((m) => (
            <label key={m.v} className={cx("ad-radio")}>
              <input
                type="radio"
                name="reg-mode"
                checked={mode === m.v}
                disabled={switching}
                onChange={() => void switchMode(m.v)}
              />
              {m.label}
            </label>
          ))}
          {switching && <span className={cx("muted")}>保存中…</span>}
          {saved && <span className={cx("muted ad-saved")}>已保存</span>}
        </div>
      </div>
    );

  return (
    <div className={cx("card ad-settings")}>
      {errLine}
      <div className={cx("ad-invite-form")}>
        <label className={cx("ad-field ad-inv-sel")}>
          <span className={cx("ad-field-label")}>使用次数</span>
          <select
            aria-label="使用次数"
            value={maxUses === null ? "inf" : String(maxUses)}
            onChange={(e) =>
              setMaxUses(e.target.value === "inf" ? null : Number(e.target.value))
            }
          >
            <option value="1">1 次</option>
            <option value="5">5 次</option>
            <option value="inf">不限次数</option>
          </select>
        </label>
        <label className={cx("ad-field ad-inv-sel")}>
          <span className={cx("ad-field-label")}>有效期</span>
          <select
            aria-label="有效期"
            value={expHours === null ? "inf" : String(expHours)}
            onChange={(e) =>
              setExpHours(e.target.value === "inf" ? null : Number(e.target.value))
            }
          >
            <option value="24">1 天</option>
            <option value="168">7 天</option>
            <option value="inf">永久</option>
          </select>
        </label>
        <label className={cx("ad-field ad-inv-note")}>
          <span className={cx("ad-field-label")}>备注（可选）</span>
          <input
            placeholder="用途或受邀人（100 字内）"
            value={note}
            maxLength={100}
            onChange={(e) => setNote(e.target.value)}
          />
        </label>
        <button className={cx("primary ad-inv-submit")} disabled={creating} onClick={() => void create()}>
          {creating ? "生成中…" : "生成邀请码"}
        </button>
      </div>
      {copied && <div className={cx("muted")}>{copied}</div>}

      <div className={cx("ad-table ad-invites")}>
        <div className={cx("ad-invite-row ad-head")}>
          <span>邀请码</span>
          <span>备注</span>
          <span>已用/上限</span>
          <span>过期时间</span>
          <span>状态</span>
          <span>创建人</span>
          <span>操作</span>
        </div>
        {invites.map((i) => {
          const st = inviteStatus(i);
          return (
            <div key={i.id} className={cx("ad-invite-row")}>
              <span className={cx("inv-code")}>{i.code}</span>
              <span className={cx("muted inv-note ad-cell")} data-label="备注" title={i.note}>
                {i.note || "—"}
              </span>
              <span className={cx("ad-cell")} data-label="次数">
                {i.uses} / {i.max_uses ?? "∞"}
              </span>
              <span className={cx("muted ad-cell")} data-label="过期">
                {fmtTime(i.expires_at)}
              </span>
              <span className={cx("inv-status")}>
                <em className={cx(`ad-badge ${st.usable ? "ad-on" : "ad-off"}`)}>{st.text}</em>
              </span>
              <span className={cx("muted ad-cell")} data-label="创建人">
                {i.created_by_name ?? "—"}
              </span>
              <span className={cx("ad-actions")}>
                {i.usable && (
                  <>
                    <button onClick={() => copyLink(i)}>复制链接</button>
                    <button onClick={() => void copy(i.code, "邀请码")}>复制邀请码</button>
                  </>
                )}
                {!i.revoked_at && (
                  <button className={cx("danger")} onClick={() => void revoke(i)}>
                    撤销
                  </button>
                )}
              </span>
            </div>
          );
        })}
        {invites.length === 0 && <div className={cx("muted ad-empty")}>还没有邀请码</div>}
      </div>
    </div>
  );
}
