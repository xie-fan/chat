import { useEffect, useRef, useState, type RefObject } from "react";
import { convs, getServer, session } from "../../api";
import { useShallow } from "zustand/react/shallow";
import {
  absorbAvatarUsers,
  applyGroupLeft,
  applyPrefUpdate,
  convAvatarText,
  convTitle,
  isMuted,
  isPersonalAgentActiveDm,
  isPersonalAgentDm,
  isPinned,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setState,
  useAppStore,
} from "../../store";
import type {
  AttachmentView,
  ConversationDetail,
  ConversationView,
  MessageView,
  PrefUpdate,
} from "../../types";
import { leaveGroup, refreshCatalogs } from "../../ws";
import Avatar from "../Avatar";
import { alertDialog, confirmDialog } from "../Modal";
import { hasOpenModalDialog } from "../useLightDismissDialog";
import { useMobileLayout } from "../useMobileViewport";
import { useSwipeBack } from "../useSwipeBack";
import { BotIcon, CpuIcon, FolderSyncIcon, XIcon } from "../icons";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import AnnouncementEditor from "./AnnouncementEditor";
import ConvMedia from "./ConvMedia";
import { openPersonalAgentModelSettings } from "./personalAgentChat";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

export default function GroupInfo({
  conv,
  maskRef,
  onClose,
  onPreview,
}: {
  conv: ConversationView;
  maskRef?: RefObject<HTMLElement | null>;
  onClose: () => void;
  /** V2 P3-1：文件与图片页签里点缩略图或文件条目 → 外层预览弹窗 */
  onPreview?: (att: AttachmentView, m?: MessageView) => void;
}) {
  const { me, friends, online, personalAgent, personalAgentAccountKey } = useAppStore(
    useShallow((s) => ({
      me: s.me,
      friends: s.friends,
      online: s.online,
      personalAgent: s.personalAgent,
      personalAgentAccountKey: s.personalAgentAccountKey,
    })),
  );
  const pa = selectPersonalAgent(
    { personalAgent, personalAgentAccountKey },
    personalAgentAccountKeyOf(getServer(), me?.id),
  );
  const isPaDm = isPersonalAgentDm(pa, conv.id);
  const isPaActive = isPersonalAgentActiveDm(pa, conv.id);
  const panelRef = useRef<HTMLElement>(null);
  const isMobile = useMobileLayout();
  useSwipeBack({
    ref: panelRef,
    scrimRef: maskRef,
    enabled: isMobile,
    canStart: () => !hasOpenModalDialog(),
    onBack: onClose,
  });
  const [detail, setDetail] = useState<ConversationDetail | null>(null);
  const [tab, setTab] = useState<"info" | "media">("info");
  const [renaming, setRenaming] = useState(false);
  const [newName, setNewName] = useState("");
  const [adding, setAdding] = useState(false);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [editingAnn, setEditingAnn] = useState(false);
  const [prefBusy, setPrefBusy] = useState(false);
  const [mutBusy, setMutBusy] = useState(false);

  const convRef = useRef(conv.id);
  convRef.current = conv.id;
  const reloadGenRef = useRef(0);
  const mutGenRef = useRef(0);
  const prefBusyRef = useRef(false);
  const prefGenRef = useRef(0);
  const mutBusyRef = useRef(false);

  const isGroup = conv.kind === "group";
  const isOwner = detail?.owner_id === me?.id;
  const memberIds = new Set(detail?.members.map((m) => m.user.id));
  const invitable = friends.filter((f) => !memberIds.has(f.user.id));
  const title = isPaDm && pa?.display_name ? pa.display_name : convTitle(conv, me?.id);
  const pinned = isPinned(conv);
  const muted = isMuted(conv);

  const reload = async () => {
    if (!isGroup) return;
    const targetConv = conv.id;
    const sess = session();
    const reqGen = ++reloadGenRef.current;
    const [d, l] = await Promise.all([convs.detail(targetConv), convs.list()]);
    if (reqGen !== reloadGenRef.current || targetConv !== convRef.current || sess !== session()) {
      return;
    }
    setDetail(d);
    setState((cur) => ({
      conversations: l,
      avatars: absorbAvatarUsers(cur.avatars, [
        ...d.members.map((m) => m.user),
        ...l.map((c) => c.peer),
      ]),
    }));
  };

  useEffect(() => {
    setRenaming(false);
    setNewName("");
    setAdding(false);
    setPicked(new Set());
    setEditingAnn(false);
    setDetail(null);
    setTab("info");
    mutBusyRef.current = false;
    setMutBusy(false);
    prefBusyRef.current = false;
    setPrefBusy(false);
    ++prefGenRef.current;
    ++reloadGenRef.current;
    ++mutGenRef.current;
    if (isGroup) reload().catch(console.warn);
    return () => {
      ++prefGenRef.current;
      ++reloadGenRef.current;
      ++mutGenRef.current;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [conv.id, isGroup]);

  const showErr = (e: unknown) =>
    void alertDialog(e instanceof Error ? e.message : "操作失败");
  const act = async (fn: () => Promise<unknown>): Promise<boolean> => {
    if (mutBusyRef.current) return false;
    const targetConv = conv.id;
    const sess = session();
    const gen = ++mutGenRef.current;
    mutBusyRef.current = true;
    setMutBusy(true);
    try {
      await fn();
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return false;
      }
      await reload();
      return gen === mutGenRef.current && targetConv === convRef.current && sess === session();
    } catch (e) {
      if (gen === mutGenRef.current && targetConv === convRef.current && sess === session()) {
        showErr(e);
      }
      return false;
    } finally {
      if (gen === mutGenRef.current) {
        mutBusyRef.current = false;
        setMutBusy(false);
      }
    }
  };

  const updatePref = async (body: PrefUpdate) => {
    if (prefBusyRef.current || prefBusy) return;
    const targetConv = conv.id;
    const sess = session();
    const gen = mutGenRef.current;
    const prefGen = ++prefGenRef.current;
    prefBusyRef.current = true;
    setPrefBusy(true);
    try {
      const pref = await convs.setPref(targetConv, body);
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return;
      }
      setState((cur) => applyPrefUpdate(cur, targetConv, pref));
    } catch (e) {
      if (gen === mutGenRef.current && targetConv === convRef.current && sess === session()) {
        showErr(e);
      }
    } finally {
      if (prefGen === prefGenRef.current) {
        prefBusyRef.current = false;
        setPrefBusy(false);
      }
    }
  };

  const leave = async () => {
    if (mutBusyRef.current) return;
    const targetConv = conv.id;
    const sess = session();
    const gen = ++mutGenRef.current;
    mutBusyRef.current = true;
    setMutBusy(true);
    try {
      if (
        !(await confirmDialog(
          isOwner ? "你是群主，退出后将自动转让；确定退出？" : "退出该群？",
          { danger: true, okText: "退出" },
        ))
      ) {
        return;
      }
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return;
      }
      const res = await leaveGroup(targetConv);
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return;
      }
      if (res === "already_left") {
        void alertDialog("你已不在该群");
      }
      onClose();
    } catch (e) {
      if (gen === mutGenRef.current && targetConv === convRef.current && sess === session()) {
        showErr(e);
      }
    } finally {
      if (gen === mutGenRef.current) {
        mutBusyRef.current = false;
        setMutBusy(false);
      }
    }
  };

  const kick = async (userId: string, name: string) => {
    if (mutBusyRef.current) return;
    const targetConv = conv.id;
    const sess = session();
    const gen = mutGenRef.current;
    if (
      !(await confirmDialog(`确定将「${name}」移出群聊？`, { danger: true, okText: "移出" }))
    ) {
      return;
    }
    if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
      return;
    }
    await act(() => convs.kick(targetConv, userId));
  };

  const dissolve = async () => {
    if (mutBusyRef.current) return;
    const targetConv = conv.id;
    const sess = session();
    const gen = ++mutGenRef.current;
    mutBusyRef.current = true;
    setMutBusy(true);
    try {
      if (
        !(await confirmDialog(
          "解散后所有成员将被移出，消息记录保留但不可再发言。确定？",
          { danger: true, okText: "解散" },
        ))
      ) {
        return;
      }
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return;
      }
      await convs.dissolve(targetConv);
      if (gen !== mutGenRef.current || targetConv !== convRef.current || sess !== session()) {
        return;
      }
      setState((cur) => applyGroupLeft(cur, targetConv));
      onClose();
    } catch (e) {
      if (gen === mutGenRef.current && targetConv === convRef.current && sess === session()) {
        showErr(e);
      }
    } finally {
      if (gen === mutGenRef.current) {
        mutBusyRef.current = false;
        setMutBusy(false);
      }
    }
  };

  return (
    <aside ref={panelRef} className={cx("group-info")} data-testid="slide-over">
      <div className={cx("gi-head")}>
        <h3>
          {isGroup ? "群聊信息" : conv.kind === "self" ? "文件传输助手" : "会话详情"}
        </h3>
        <button type="button" className={cx("icon-btn")} onClick={onClose} aria-label="关闭">
          <XIcon size={16} />
        </button>
      </div>

      <div className={cx("gi-tabs")} role="tablist">
        <button
          role="tab"
          aria-selected={tab === "info"}
          className={cx(`gs-chip ${tab === "info" ? "on" : ""}`)}
          onClick={() => setTab("info")}
        >
          详情与设置
        </button>
        <button
          role="tab"
          aria-selected={tab === "media"}
          className={cx(`gs-chip ${tab === "media" ? "on" : ""}`)}
          onClick={() => setTab("media")}
        >
          文件与图片
        </button>
      </div>

      {tab === "media" && <ConvMedia conv={conv} onPreview={onPreview} />}

      {tab === "info" && (
        <>
          <div className={cx("gi-profile")}>
            {isPaDm && conv.peer ? (
              <Avatar
                userId={conv.peer.id}
                name={title}
                avatarVersion={conv.peer.avatar_version}
                hasAvatar={conv.peer.has_avatar}
              />
            ) : conv.kind === "dm" && conv.peer && !conv.peer.is_bot ? (
              <Avatar
                userId={conv.peer.id}
                name={conv.peer.display_name}
                avatarVersion={conv.peer.avatar_version}
                hasAvatar={conv.peer.has_avatar}
              />
            ) : conv.kind === "self" ? (
              <div className={cx("avatar self-avatar")}>
                <FolderSyncIcon size={20} />
              </div>
            ) : conv.kind === "dm" && isSupervisorUser(conv.peer) ? (
              <div className={cx("avatar sup-avatar")}>
                <CpuIcon size={20} />
              </div>
            ) : conv.kind === "dm" && conv.peer?.is_bot ? (
              <div className={cx("avatar bot-avatar")}>
                <BotIcon />
              </div>
            ) : (
              <div className={cx("avatar")}>{convAvatarText(conv)}</div>
            )}
            <div className={cx("grow")}>
              <div className={cx("gi-profile-title")}>
                <span>{title}</span>
                {isPaDm && <span className="sup-inline-badge">个人 Agent</span>}
                {!isPaDm && conv.kind === "dm" && isSupervisorUser(conv.peer) && (
                  <span className="sup-inline-badge">主管</span>
                )}
              </div>
              <div className={cx("muted")} style={{ fontSize: 12 }}>
                {isPaDm
                  ? isPaActive
                    ? "跨设备个人 Agent · 唯一私聊"
                    : "个人 Agent · 已停用"
                  : conv.kind === "self"
                    ? "个人设备间同步文件与便签"
                    : isGroup
                      ? `${conv.member_count} 名成员`
                      : isSupervisorUser(conv.peer)
                        ? "机器主管"
                        : conv.peer?.is_bot
                          ? "机器人会话"
                          : `@${conv.peer?.username ?? ""}`}
              </div>
            </div>
            {isGroup && detail && isOwner && !renaming && (
              <button
                type="button"
                className="btn-ghost"
                onClick={() => {
                  setNewName(detail.name ?? "");
                  setRenaming(true);
                }}
              >
                改名
              </button>
            )}
          </div>
          {isPaDm && (
            <button
              type="button"
              className={cx("gi-pa-entry")}
              data-testid="gi-pa-settings-btn"
              onClick={() => {
                onClose();
                openPersonalAgentModelSettings();
              }}
            >
              <div>
                <div style={{ fontWeight: 500, fontSize: 13 }}>个人 Agent 设置与模型</div>
                <div className={cx("muted")} style={{ fontSize: 11 }}>
                  修改昵称、头像、性格、默认 Harness 与模型
                </div>
              </div>
              <span className={cx("gi-pa-entry-act")}>前往设置</span>
            </button>
          )}
          {isGroup && detail && renaming && (
            <div className={cx("gi-name")}>
              <div className={cx("row")}>
                <input
                  className={cx("grow")}
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  placeholder="输入新的群聊名称"
                />
                <button
                  type="button"
                  className={cx("primary")}
                  disabled={mutBusy || !newName.trim()}
                  onClick={async () => {
                    const trimmed = newName.trim();
                    if (!trimmed || mutBusyRef.current) return;
                    const targetConv = conv.id;
                    const sess = session();
                    const expectedGen = mutGenRef.current + 1;
                    if (
                      (await act(() => convs.rename(targetConv, trimmed))) &&
                      expectedGen === mutGenRef.current &&
                      targetConv === convRef.current &&
                      sess === session()
                    ) {
                      setRenaming(false);
                    }
                  }}
                >
                  保存
                </button>
                <button type="button" onClick={() => setRenaming(false)}>
                  取消
                </button>
              </div>
            </div>
          )}

          <div className={cx("gi-switch-row")}>
            <div>
              <div style={{ fontWeight: 500, fontSize: 13 }}>置顶会话</div>
              <div className={cx("muted")} style={{ fontSize: 11 }}>
                固定在消息列表顶部
              </div>
            </div>
            <button
              type="button"
              role="switch"
              aria-checked={pinned}
              disabled={prefBusy}
              className={cx(`toggle-switch${pinned ? " on" : ""}`)}
              onClick={() => void updatePref({ pinned: !pinned })}
            />
          </div>

          {conv.kind !== "self" && (
            <div className={cx("gi-switch-row")}>
              <div>
                <div style={{ fontWeight: 500, fontSize: 13 }}>消息免打扰</div>
                <div className={cx("muted")} style={{ fontSize: 11 }}>
                  仅 @我 时弹出提醒
                </div>
              </div>
              <button
                type="button"
                role="switch"
                aria-checked={muted}
                disabled={prefBusy}
                className={cx(`toggle-switch${muted ? " on" : ""}`)}
                onClick={() =>
                  void updatePref({ mute: muted ? { mode: "none" } : { mode: "forever" } })
                }
              />
            </div>
          )}

          {isGroup && detail && (
            <>
              <div className={cx("gi-ann")}>
                <h4>群公告</h4>
                {editingAnn && conv.owner_id === me?.id ? (
                  <AnnouncementEditor
                    key={conv.id}
                    initial={conv.announcement?.text ?? ""}
                    onCancel={() => setEditingAnn(false)}
                    onSave={async (text) => {
                      const targetConv = conv.id;
                      const sess = session();
                      await convs.setAnnouncement(targetConv, text);
                      if (targetConv !== convRef.current || sess !== session()) return;
                      await refreshCatalogs();
                      if (targetConv !== convRef.current || sess !== session()) return;
                      setEditingAnn(false);
                    }}
                  />
                ) : (
                  <>
                    <pre className={cx("ann-text")}>{conv.announcement?.text || "暂无公告"}</pre>
                    {conv.announcement?.updated_by_name && (
                      <div className={cx("muted")}>
                        由 {conv.announcement.updated_by_name} 更新于{" "}
                        {conv.announcement.updated_at
                          ? new Date(conv.announcement.updated_at).toLocaleString()
                          : ""}
                      </div>
                    )}
                    {conv.owner_id === me?.id && (
                      <button type="button" onClick={() => setEditingAnn(true)}>
                        编辑
                      </button>
                    )}
                  </>
                )}
              </div>

              <div className={cx("gi-members")}>
                <div className={cx("row between")}>
                  <h4>成员（{detail.members.length}）</h4>
                  <button type="button" onClick={() => setAdding(!adding)}>拉好友</button>
                </div>
                {adding && (
                  <div className={cx("gi-add")}>
                    {invitable.length === 0 && <div className={cx("muted")}>没有可邀请的好友</div>}
                    {invitable.map((f) => (
                      <label className={cx("row pick")} key={f.user.id}>
                        <input
                          type="checkbox"
                          checked={picked.has(f.user.id)}
                          onChange={() => {
                            const n = new Set(picked);
                            if (n.has(f.user.id)) n.delete(f.user.id);
                            else n.add(f.user.id);
                            setPicked(n);
                          }}
                        />
                        <span>{f.user.display_name}</span>
                      </label>
                    ))}
                    {invitable.length > 0 && (
                      <button
                        type="button"
                        className={cx("primary")}
                        disabled={picked.size === 0 || mutBusy}
                        onClick={async () => {
                          if (picked.size === 0 || mutBusyRef.current) return;
                          const ids = [...picked];
                          const targetConv = conv.id;
                          const sess = session();
                          const expectedGen = mutGenRef.current + 1;
                          if (
                            (await act(() => convs.addMembers(targetConv, ids))) &&
                            expectedGen === mutGenRef.current &&
                            targetConv === convRef.current &&
                            sess === session()
                          ) {
                            setAdding(false);
                            setPicked(new Set());
                          }
                        }}
                      >
                        邀请（{picked.size}）
                      </button>
                    )}
                  </div>
                )}
                {detail.members.map((m) => (
                  <div className={cx("gi-member-row")} key={m.user.id}>
                    <Avatar
                      userId={m.user.id}
                      name={m.user.display_name}
                      avatarVersion={m.user.avatar_version}
                      hasAvatar={m.user.has_avatar}
                      size="sm"
                    >
                      {online[m.user.id] && <i className={cx("online-dot")} />}
                    </Avatar>
                    <div className={cx("gi-member-name")}>
                      <span className={cx("gi-member-label")}>{m.user.display_name}</span>
                      {m.role === "owner" && <span className={cx("tag")}>群主</span>}
                      {m.user.account_kind === "supervisor" ? (
                        <span className={cx("tag")}>主管</span>
                      ) : (
                        m.user.is_bot && <span className={cx("tag")}>机器人</span>
                      )}
                    </div>
                    {isOwner && m.user.id !== me?.id && (
                      <div className={cx("gi-member-ops")}>
                        {!m.user.is_bot &&
                          (!m.user.account_kind || m.user.account_kind === "human") && (
                            <button
                              type="button"
                              disabled={mutBusy}
                              onClick={() => void act(() => convs.transfer(conv.id, m.user.id))}
                            >
                              转让群主
                            </button>
                          )}
                        <button
                          type="button"
                          className={cx("danger")}
                          disabled={mutBusy}
                          onClick={() => void kick(m.user.id, m.user.display_name)}
                        >
                          移出
                        </button>
                      </div>
                    )}
                  </div>
                ))}
              </div>

              <div className={cx("gi-actions")}>
                <button
                  type="button"
                  className={cx("danger")}
                  disabled={mutBusy}
                  onClick={() => void leave()}
                >
                  退出群聊
                </button>
                {isOwner && (
                  <button
                    type="button"
                    className={cx("danger")}
                    disabled={mutBusy}
                    onClick={() => void dissolve()}
                  >
                    解散群聊
                  </button>
                )}
              </div>
            </>
          )}
        </>
      )}
    </aside>
  );
}
