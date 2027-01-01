import { bindStyles } from "../../styles/cx";
import styles from "./ConvList.module.css";
import { memo, useEffect, useMemo, useRef, useState } from "react";
import { convs, getServer } from "../../api";
import { useShallow } from "zustand/react/shallow";
import {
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
  shallowEqual,
  sortConversations,
  useAppSelector,
} from "../../store";
import type { DraftEntry } from "../../drafts";
import type { ConversationView, PrefUpdate } from "../../types";
import { openConversation } from "../../ws";
import Avatar from "../Avatar";
import InteractiveRow from "../InteractiveRow";
import EmptyState from "../EmptyState";
import Skeleton from "../Skeleton";
import { BotIcon, CpuIcon, FolderSyncIcon, PlusIcon, SearchIcon } from "../icons";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import CtxMenu from "./CtxMenu";
import { convPreview } from "./convPreview";
import { fmtTime } from "./fmtTime";
import NewGroupModal from "./NewGroupModal";
import SearchPanel from "./SearchPanel";

const cx = bindStyles(styles);

/** 静音状态的悬浮说明 */
function muteLabel(c: ConversationView): string {
  const p = c.preference;
  if (!p) return "已静音";
  if (p.mute_forever) return "已永久静音";
  if (p.muted_until && Date.parse(p.muted_until) > Date.now())
    return `静音至 ${new Date(p.muted_until).toLocaleString()}`;
  return "已静音";
}

const ConvList = memo(function ConvList({ inert = false }: { inert?: boolean }) {
  const asideRef = useRef<HTMLElement>(null);
  useEffect(() => {
    const el = asideRef.current;
    if (!el) return;
    el.inert = inert;
    return () => {
      el.inert = false;
    };
  }, [inert]);
  const conversations = useAppSelector((s) => s.conversations);
  const meId = useAppSelector((s) => s.me?.id);
  const wsReady = useAppSelector((s) => s.wsReady);
  const activeConv = useAppSelector((s) => s.activeConv);
  const online = useAppSelector((s) => s.online);
  const typingMap = useAppSelector((s) => s.typing);
  const paAccountKey = personalAgentAccountKeyOf(getServer(), meId);
  const personalAgent = useAppSelector((s) => selectPersonalAgent(s, paAccountKey));
  // 忽略当前激活会话的草稿变化（convPreview 对 active 会话隐藏草稿）
  const inactiveDrafts = useAppSelector(
    (s) => {
      const out: Record<string, (typeof s.drafts)[string]> = {};
      for (const [k, v] of Object.entries(s.drafts)) {
        if (k !== s.activeConv) out[k] = v;
      }
      return out;
    },
    shallowEqual,
  );
  const [q, setQ] = useState("");
  const [showNewGroup, setShowNewGroup] = useState(false);
  const [menu, setMenu] = useState<{ x: number; y: number; c: ConversationView } | null>(null);
  const [menuBusy, setMenuBusy] = useState(false);
  const [menuErr, setMenuErr] = useState<string | null>(null);

  const chats = useMemo(() => sortConversations(conversations), [conversations]);

  const list = chats.filter((c) => {
    const title =
      isPersonalAgentDm(personalAgent, c.id) && personalAgent?.display_name
        ? personalAgent.display_name
        : convTitle(c, meId);
    return !q.trim() || title.toLowerCase().includes(q.trim().toLowerCase());
  });

  const openMenu = (e: React.MouseEvent, c: ConversationView) => {
    e.preventDefault();
    e.stopPropagation();
    setMenuErr(null);
    setMenu({ x: e.clientX, y: e.clientY, c });
  };

  const submitPref = async (id: string, body: PrefUpdate) => {
    if (menuBusy) return;
    setMenuBusy(true);
    setMenuErr(null);
    try {
      const pref = await convs.setPref(id, body);
      setState((cur) => applyPrefUpdate(cur, id, pref));
      setMenu(null);
    } catch (e) {
      setMenuErr(e instanceof Error ? e.message : "设置失败");
    } finally {
      setMenuBusy(false);
    }
  };

  useEffect(() => {
    if (!menu) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setMenu(null);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [menu]);

  const muteOneHour = () => new Date(Date.now() + 3600_000).toISOString();

  const muteToday = () => {
    const end = new Date();
    end.setHours(24, 0, 0, 0);
    return end.toISOString();
  };

  return (
    <aside ref={asideRef} className={cx("conv-list")} data-testid="conv-list">
      <div className={cx("conv-header-wrap")}>
        <div className={cx("conv-head-top")}>
          <div className={cx("conv-head-title-row")}>
            <h2 className={cx("conv-head-title")}>消息会话</h2>
            <span className={cx(`status-pill${wsReady ? " online" : ""}`)}>
              <i className={cx(`dot${wsReady ? " on" : ""}`)} />
              <span>{wsReady ? "在线" : "重连中"}</span>
            </span>
          </div>
          <button
            type="button"
            className={cx("conv-new-btn")}
            title="发起群聊"
            onClick={() => setShowNewGroup(true)}
          >
            <PlusIcon size={14} />
            <span>发起群聊</span>
          </button>
        </div>

        <div className={cx("conv-search-bar")}>
          <span className={cx("conv-search-icon")}>
            <SearchIcon size={14} />
          </span>
          <input
            className={cx("search")}
            placeholder="搜索会话或聊天记录"
            value={q}
            onChange={(e) => setQ(e.target.value)}
          />
        </div>
      </div>

      {!wsReady && <div className={cx("offline-banner")}>离线，正在重连…</div>}

      {q.trim() ? (
        <SearchPanel q={q} />
      ) : (
        <div className={cx("conv-scroll")}>
          {list.length === 0 && !wsReady && <Skeleton rows={5} />}
          {list.length === 0 && wsReady && (
            <EmptyState
              variant="chats"
              title="还没有会话"
              detail="去「通讯录」加好友或点击右上角发起群聊"
            />
          )}
          {list.map((c) => {
            const isPa = isPersonalAgentDm(personalAgent, c.id);
            const isPaActive = isPersonalAgentActiveDm(personalAgent, c.id);
            const title =
              isPa && personalAgent?.display_name ? personalAgent.display_name : convTitle(c, meId);
            const peerOnline = c.kind === "dm" && c.peer && online[c.peer.id];
            const typing = typingMap[c.id];
            const typingFresh = typing && Date.now() - typing.ts < 5000;
            const muted = isMuted(c);
            const pv = convPreview(c, {
              draft: inactiveDrafts[c.id],
              active: activeConv === c.id,
              typing: !!typingFresh,
              meId,
            });
            return (
              <InteractiveRow
                key={c.id}
                className={cx(`conv-item${activeConv === c.id ? " on" : ""}${menu?.c.id === c.id ? " menu-open" : ""}`)}
                triggerClassName={cx("conv-item-trigger")}
                triggerProps={{ "data-testid": "conv-item-trigger" }}
                data-testid="conv-item"
                data-active={activeConv === c.id ? "true" : undefined}
                onActivate={() => openConversation(c.id)}
                onContextMenu={(e) => openMenu(e, c)}
                actions={
                  <button
                    type="button"
                    className={cx(`icon-btn conv-menu-btn${menu?.c.id === c.id ? " open" : ""}`)}
                    title="会话操作"
                    aria-label="会话操作"
                    onClick={(e) => {
                      e.stopPropagation();
                      const r = e.currentTarget.getBoundingClientRect();
                      setMenuErr(null);
                      setMenu({ x: r.right, y: r.bottom, c });
                    }}
                  >
                    ⋯
                  </button>
                }
              >
                {isPa && c.peer ? (
                  <Avatar
                    userId={c.peer.id}
                    name={title}
                    avatarVersion={c.peer.avatar_version}
                    hasAvatar={c.peer.has_avatar}
                  >
                    {isPaActive && wsReady && <i className={cx("online-dot")} />}
                  </Avatar>
                ) : c.kind === "dm" && c.peer && !c.peer.is_bot ? (
                  <Avatar
                    userId={c.peer.id}
                    name={c.peer.display_name}
                    avatarVersion={c.peer.avatar_version}
                    hasAvatar={c.peer.has_avatar}
                  >
                    {peerOnline && <i className={cx("online-dot")} />}
                  </Avatar>
                ) : c.kind === "self" ? (
                  <div className={cx("avatar self-avatar")}>
                    <FolderSyncIcon size={20} />
                  </div>
                ) : c.kind === "dm" && isSupervisorUser(c.peer) ? (
                  <div className={cx("avatar sup-avatar")}>
                    <CpuIcon size={18} />
                    {peerOnline && <i className={cx("online-dot")} />}
                  </div>
                ) : c.kind === "dm" && c.peer?.is_bot ? (
                  <div className={cx("avatar bot-avatar")}>
                    <BotIcon />
                  </div>
                ) : (
                  <div className={cx("avatar")}>{convAvatarText(c)}</div>
                )}

                <div className={cx("conv-mid")}>
                  <div className={cx("conv-title-row")}>
                    {isPinned(c) && (
                      <span className={cx("conv-flag")} title="已置顶">
                        📌
                      </span>
                    )}
                    <span className={cx("conv-title")}>{title}</span>
                    {isPa && (
                      <span className={cx("sup-inline-badge")} data-testid="pa-conv-badge">
                        个人 Agent
                      </span>
                    )}
                    {!isPa && c.kind === "dm" && isSupervisorUser(c.peer) && (
                      <span className={cx("sup-inline-badge")}>主管</span>
                    )}
                    {muted && (
                      <span className={cx("conv-flag")} title={muteLabel(c)}>
                        🔕
                      </span>
                    )}
                  </div>
                  <div className={cx("conv-sub")}>
                    {c.has_mention && c.unread_count > 0 && (
                      <span className={cx("mention-tag")}>[有人@我]</span>
                    )}
                    {pv.kind === "draft" && <span className={cx("draft-tag")}>[草稿]</span>}
                    {pv.text}
                  </div>
                </div>

                <div className={cx("conv-right")}>
                  <div className={cx("conv-time")}>
                    {fmtTime(c.last_message?.created_at ?? c.created_at)}
                  </div>
                  {c.unread_count > 0 && (
                    <div className={cx(`unread ${muted ? "muted" : ""}`)}>
                      {c.unread_count > 99 ? "99+" : c.unread_count}
                    </div>
                  )}
                </div>
              </InteractiveRow>
            );
          })}
        </div>
      )}

      {showNewGroup && <NewGroupModal onClose={() => setShowNewGroup(false)} />}

      {menu && (
        <CtxMenu x={menu.x} y={menu.y} label="会话操作" onClose={() => setMenu(null)}>
          <button
            type="button"
            role="menuitem"
            className={cx("ctx-item")}
            disabled={menuBusy}
            onClick={() => void submitPref(menu.c.id, { pinned: !isPinned(menu.c) })}
          >
            {isPinned(menu.c) ? "取消置顶" : "置顶会话"}
          </button>
          {menu.c.kind !== "self" &&
            (isMuted(menu.c) ? (
              <button
                type="button"
                role="menuitem"
                className={cx("ctx-item")}
                disabled={menuBusy}
                onClick={() => void submitPref(menu.c.id, { mute: { mode: "none" } })}
              >
                取消静音{menu.c.preference?.mute_forever ? "（永久）" : ""}
              </button>
            ) : (
              <>
                <button
                  type="button"
                  role="menuitem"
                  className={cx("ctx-item")}
                  disabled={menuBusy}
                  onClick={() =>
                    void submitPref(menu.c.id, {
                      mute: { mode: "until", until: muteOneHour() },
                    })
                  }
                >
                  静音 1 小时
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className={cx("ctx-item")}
                  disabled={menuBusy}
                  onClick={() =>
                    void submitPref(menu.c.id, {
                      mute: { mode: "until", until: muteToday() },
                    })
                  }
                >
                  今天内静音
                </button>
                <button
                  type="button"
                  role="menuitem"
                  className={cx("ctx-item")}
                  disabled={menuBusy}
                  onClick={() =>
                    void submitPref(menu.c.id, { mute: { mode: "forever" } })
                  }
                >
                  永久静音
                </button>
              </>
            ))}
          {menuErr && <div className={cx("ctx-err")}>{menuErr}</div>}
        </CtxMenu>
      )}
    </aside>
  );
});

export default ConvList;
