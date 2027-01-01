import { Suspense, useCallback, useEffect, useState } from "react";
import { admin } from "../../api";
import { useAppStore } from "../../store";
import type { AdminOverview, AdminUserView } from "../../types";
import AdminSettings from "./AdminSettings";
import Avatar from "../Avatar";
import BackupPanel from "./BackupPanel";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import SettingsShell from "../SettingsShell";
import { DatabaseIcon, PollIcon, ServerIcon, SparklesIcon, UsersIcon, WarningIcon } from "../icons";
import { alertDialog, confirmDialog } from "../Modal";
import { bindStyles } from "../../styles/cx";
import styles from "./AdminPanel.module.css";

const cx = bindStyles(styles);
const AdminModelsPanel = retryableLazy(() => import("./AdminModelsPanel"));

const PAGE = 50;

function fmtBytes(n: number) {
  if (n >= 1 << 30) return `${(n / (1 << 30)).toFixed(1)} GB`;
  if (n >= 1 << 20) return `${(n / (1 << 20)).toFixed(1)} MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${n} B`;
}

function fmtTime(s: string | null) {
  return s ? new Date(s).toLocaleString() : "—";
}

export default function AdminPanel() {
  const me = useAppStore((s) => s.me);
  const [ov, setOv] = useState<AdminOverview | null>(null);
  const [q, setQ] = useState("");
  const [offset, setOffset] = useState(0);
  const [users, setUsers] = useState<AdminUserView[]>([]);
  const [err, setErr] = useState("");

  const load = useCallback(async () => {
    try {
      const [o, u] = await Promise.all([admin.overview(), admin.users(q, offset)]);
      setOv(o);
      setUsers(u);
      setErr("");
    } catch (e) {
      setErr(e instanceof Error ? e.message : "加载失败");
    }
  }, [q, offset]);

  useEffect(() => {
    void load();
  }, [load]);

  const act = async (fn: () => Promise<unknown>) => {
    try {
      await fn();
      await load();
    } catch (e) {
      void alertDialog(e instanceof Error ? e.message : "操作失败");
    }
  };

  const resetPw = (u: AdminUserView) => {
    const pw = window.prompt(`为 ${u.display_name}（@${u.username}）设置新密码（6-72 位）：`);
    if (!pw) return;
    void act(() => admin.resetPassword(u.id, pw));
  };

  const stat = (label: string, v: string | number) => (
    <div className={cx("ad-stat")}>
      <b>{v}</b>
      <span>{label}</span>
    </div>
  );

  const errLine = err && <div className={cx("auth-err")}>{err}</div>;

  const overview = (
    <>
      {errLine}
      {ov && (
        <div className={cx("ad-cards")}>
          {stat("用户总数", ov.user_count)}
          {stat("管理员", ov.admin_count)}
          {stat("已禁用", ov.disabled_count)}
          {stat("在线用户 / 连接", `${ov.online_users} / ${ov.online_conns}`)}
          {stat("消息总数", ov.message_count)}
          {stat("会话（私聊/群）", `${ov.dm_count} / ${ov.group_count}`)}
          {stat("附件", `${ov.attachment_count}（${fmtBytes(ov.attachment_bytes)}）`)}
        </div>
      )}
    </>
  );

  const userList = (
    <>
      {errLine}
      <div className={cx("card")}>
        <div className={cx("ad-toolbar")}>
          <input
            placeholder="搜索用户名/昵称"
            value={q}
            onChange={(e) => {
              setQ(e.target.value);
              setOffset(0);
            }}
          />
          <button onClick={() => void load()}>刷新</button>
        </div>
        <div className={cx("ad-table")}>
          <div className={cx("ad-row ad-head")}>
            <span>用户</span>
            <span>角色/状态</span>
            <span>注册时间</span>
            <span>最后在线</span>
            <span>存储</span>
            <span>操作</span>
          </div>
          {users.map((u) => (
            <div key={u.id} className={cx("ad-row")}>
              <span className={cx("ad-user")}>
                <Avatar className={cx("ad-avatar")} userId={u.id} name={u.display_name} avatarVersion={u.avatar_version} hasAvatar={u.has_avatar} size="sm" />
                <span className={cx("ad-user-meta")}>
                  <b>{u.display_name}</b>
                  <small>@{u.username}</small>
                </span>
              </span>
              <span className={cx("ad-flags")}>
                {u.role === "admin" && <em className={cx("ad-badge ad-admin")}>管理员</em>}
                {u.disabled_at && <em className={cx("ad-badge ad-off")}>已禁用</em>}
                {u.online && <em className={cx("ad-badge ad-on")}>在线</em>}
                {!u.online && !u.disabled_at && u.role !== "admin" && (
                  <em className={cx("ad-badge")}>普通用户</em>
                )}
              </span>
              <span className={cx("muted ad-cell")} data-label="注册">
                {fmtTime(u.created_at)}
              </span>
              <span className={cx("muted ad-cell")} data-label="最后在线">
                {u.online ? "现在" : fmtTime(u.last_seen_at)}
              </span>
              {/* V2 P2-1：该用户附件已用存储（按 storage_path 去重） */}
              <span className={cx("muted ad-cell")} data-label="存储">
                {fmtBytes(u.storage_bytes ?? 0)}
              </span>
              <span className={cx("ad-actions")}>
                {u.id !== me?.id && (
                  <>
                    {u.role === "user" ? (
                      <button onClick={() => void act(() => admin.setRole(u.id, "admin"))}>
                        设为管理员
                      </button>
                    ) : (
                      <button
                        onClick={() => {
                          void (async () => {
                            if (
                              await confirmDialog(`撤销 ${u.display_name} 的管理员权限？`, {
                                danger: true,
                                okText: "撤销",
                              })
                            )
                              void act(() => admin.setRole(u.id, "user"));
                          })();
                        }}
                      >
                        撤销管理员
                      </button>
                    )}
                    {u.disabled_at ? (
                      <button onClick={() => void act(() => admin.enable(u.id))}>启用</button>
                    ) : (
                      u.role !== "admin" && (
                        <button
                          className={cx("danger")}
                          onClick={() => {
                            void (async () => {
                              if (
                                await confirmDialog(
                                  `禁用 ${u.display_name}？其将被立即踢下线且无法登录`,
                                  { danger: true, okText: "禁用" },
                                )
                              )
                                void act(() => admin.disable(u.id));
                            })();
                          }}
                        >
                          禁用
                        </button>
                      )
                    )}
                  </>
                )}
                <button onClick={() => resetPw(u)}>重置密码</button>
              </span>
            </div>
          ))}
          {users.length === 0 && <div className={cx("muted ad-empty")}>没有匹配的用户</div>}
        </div>
        <div className={cx("ad-pager")}>
          <button disabled={offset === 0} onClick={() => setOffset(Math.max(0, offset - PAGE))}>
            上一页
          </button>
          <span className={cx("muted")}>
            {users.length > 0
              ? `${offset + 1} - ${offset + users.length}`
              : `${offset} - ${offset}`}
          </span>
          <button disabled={users.length < PAGE} onClick={() => setOffset(offset + PAGE)}>
            下一页
          </button>
        </div>
      </div>
    </>
  );

  const dangerZone = (
    <div className={cx("ad-danger-zone")} data-testid="admin-danger-zone">
      <div className={cx("ad-danger-banner")}>
        <strong>危险操作区</strong>
        <p>以下操作可能立即踢下线用户或覆盖全部数据，请确认后再执行。</p>
      </div>
      <div className={cx("card ad-danger-card")}>
        <h3>禁用用户与权限撤销</h3>
        <p className={cx("muted")} style={{ margin: 0 }}>
          在「人员与准入 → 用户列表」中可对目标用户执行禁用或撤销管理员操作，禁用后对方将立即下线且无法登录。
        </p>
      </div>
      <div className={cx("card ad-danger-card")}>
        <h3>恢复数据备份</h3>
        <BackupPanel mode="restore" embedded />
      </div>
    </div>
  );

  return (
    <SettingsShell
      title="管理后台"
      header={
        ov ? (
          <div className={cx("ad-hub-grid")}>
            {stat("用户总数", ov.user_count)}
            {stat("在线用户", ov.online_users)}
            {stat("消息总数", ov.message_count)}
            {stat("附件占用", fmtBytes(ov.attachment_bytes))}
          </div>
        ) : undefined
      }
      sections={[
        {
          id: "overview",
          label: "概览",
          summary: ov ? `在线 ${ov.online_users}` : undefined,
          icon: PollIcon,
          render: () => overview,
        },
        {
          id: "people",
          label: "人员与准入",
          icon: UsersIcon,
          children: [
            {
              id: "users",
              label: "用户列表",
              summary: ov ? `${ov.user_count} 人` : undefined,
              wide: true,
              render: () => userList,
            },
            { id: "register", label: "注册模式", render: () => <AdminSettings part="register" /> },
            {
              id: "invites",
              label: "邀请码",
              wide: true,
              render: () => <AdminSettings part="invites" />,
            },
          ],
        },
        {
          id: "services",
          label: "服务与集成",
          icon: ServerIcon,
          children: [
            { id: "push", label: "推送 ntfy", render: () => <AdminSettings part="push" /> },
            { id: "meeting", label: "视频会议", render: () => <AdminSettings part="meeting" /> },
            { id: "update", label: "客户端更新", render: () => <AdminSettings part="update" /> },
            { id: "quota", label: "存储配额", render: () => <AdminSettings part="quota" /> },
          ],
        },
        {
          id: "models",
          label: "模型与权限",
          icon: () => <SparklesIcon size={18} />,
          wide: true,
          render: () => (
            <LazyErrorBoundary label="模型与权限">
              <Suspense fallback={<LazyFallback label="正在加载模型与权限…" />}>
                <AdminModelsPanel />
              </Suspense>
            </LazyErrorBoundary>
          ),
        },
        { id: "data", label: "数据备份", icon: DatabaseIcon, render: () => <BackupPanel /> },
        {
          id: "danger",
          label: "危险操作区",
          icon: WarningIcon,
          render: () => dangerZone,
        },
      ]}
    />
  );
}
