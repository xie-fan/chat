import { memo, useEffect, useRef, useState } from "react";
import { convs, getServer, session } from "../../api";
import {
  convAvatarText,
  convTitle,
  isPersonalAgentActiveDm,
  isPersonalAgentDm,
  isPersonalAgentEnabled,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setState,
  useAppSelector,
} from "../../store";
import type {
  AcpHost,
  ConversationView,
  MessageView,
  PinEntry,
  SupervisorView,
} from "../../types";
import Avatar from "../Avatar";
import {
  BotIcon,
  ChevronLeftIcon,
  CpuIcon,
  FolderSyncIcon,
  GearIcon,
  SearchIcon,
  VideoIcon,
} from "../icons";
import { isSupervisorUser } from "../supervisor/supervisorMeta";
import AnnouncementBar from "./AnnouncementBar";
import PinnedBar from "./PinnedBar";
import { pushBackLayer } from "./backStack";
import type { SupDrawerState } from "./chatTypes";
import { openPersonalAgentModelSettings } from "./personalAgentChat";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

interface ChatHeaderProps {
  conv: ConversationView;
  readonly: boolean;
  isLocalSupDm: boolean;
  activeSupervisor: SupervisorView | null;
  activeSupervisorHost: AcpHost | null;
  activeConvHasSupervisor: boolean;
  meetingBase: string;
  pins: PinEntry[];
  onStartMeeting: () => void;
  onToggleInfo: () => void;
  onOpenSupDrawer: (state: SupDrawerState) => void;
  onOpenSupConfig: () => void;
  onUnpin: (messageId: string) => Promise<void>;
  onJump: (id: string, seq: number) => void;
}

const ChatHeader = memo(function ChatHeader({
  conv,
  readonly,
  isLocalSupDm,
  activeSupervisor,
  activeSupervisorHost,
  activeConvHasSupervisor,
  meetingBase,
  pins,
  onStartMeeting,
  onToggleInfo,
  onOpenSupDrawer,
  onOpenSupConfig,
  onUnpin,
  onJump,
}: ChatHeaderProps) {
  const meId = useAppSelector((s) => s.me?.id);
  const wsReady = useAppSelector((s) => s.wsReady);
  const paAccountKey = personalAgentAccountKeyOf(getServer(), meId);
  const personalAgent = useAppSelector((s) => selectPersonalAgent(s, paAccountKey));
  const paEnabled = isPersonalAgentEnabled(personalAgent);
  const isPaDm = isPersonalAgentDm(personalAgent, conv.id);
  const isPaActive = isPersonalAgentActiveDm(personalAgent, conv.id);
  const paHostLabel = useAppSelector((s) => {
    if (!isPaActive) return "";
    const linked = s.harnessMachines.filter((m) => m.online && m.host_id);
    if (linked.length === 1) return `${linked[0].name}已连`;
    if (linked.length > 1) return `${linked.length} 台电脑已连`;
    return "";
  });
  const peerId = conv.kind === "dm" ? conv.peer?.id : undefined;
  const peerOnline = useAppSelector((s) => (peerId ? !!s.online[peerId] : false));

  const [showSearch, setShowSearch] = useState(false);
  const [searchQ, setSearchQ] = useState("");
  const [searchRes, setSearchRes] = useState<MessageView[] | null>(null);
  const convIdRef = useRef(conv.id);
  convIdRef.current = conv.id;
  const searchReqGenRef = useRef(0);

  useEffect(() => {
    ++searchReqGenRef.current;
    setShowSearch(false);
    setSearchQ("");
    setSearchRes(null);
    return () => {
      ++searchReqGenRef.current;
    };
  }, [conv.id]);

  useEffect(() => {
    if (!showSearch) {
      ++searchReqGenRef.current;
      return;
    }
    return pushBackLayer(() => {
      ++searchReqGenRef.current;
      setShowSearch(false);
      setSearchQ("");
      setSearchRes(null);
    });
  }, [showSearch]);

  const doSearch = (q: string) => {
    setSearchQ(q);
    const trimmed = q.trim();
    if (!trimmed) {
      ++searchReqGenRef.current;
      setSearchRes(null);
      return;
    }
    const reqGen = ++searchReqGenRef.current;
    const targetConv = conv.id;
    const sess = session();
    convs
      .search(targetConv, trimmed)
      .then((res) => {
        if (
          reqGen === searchReqGenRef.current &&
          targetConv === convIdRef.current &&
          sess === session()
        ) {
          setSearchRes(res);
        }
      })
      .catch(() => {
        if (
          reqGen === searchReqGenRef.current &&
          targetConv === convIdRef.current &&
          sess === session()
        ) {
          setSearchRes([]);
        }
      });
  };

  const title =
    isPaDm && personalAgent?.display_name ? personalAgent.display_name : convTitle(conv, meId);

  return (
    <>
      <header className={cx("chat-head")} data-testid="chat-head">
        <button
          type="button"
          className="chat-back"
          aria-label="返回"
          onClick={() => setState({ activeConv: null })}
        >
          <ChevronLeftIcon size={20} />
        </button>
        {isPaDm && conv.peer ? (
          <Avatar
            size="sm"
            userId={conv.peer.id}
            name={title}
            avatarVersion={conv.peer.avatar_version}
            hasAvatar={conv.peer.has_avatar}
          >
            {isPaActive && wsReady && <i className="online-dot" />}
          </Avatar>
        ) : conv.kind === "dm" && conv.peer && !conv.peer.is_bot ? (
          <Avatar
            size="sm"
            userId={conv.peer.id}
            name={conv.peer.display_name}
            avatarVersion={conv.peer.avatar_version}
            hasAvatar={conv.peer.has_avatar}
          >
            {peerOnline && <i className="online-dot" />}
          </Avatar>
        ) : conv.kind === "self" ? (
          <div className="avatar sm self-avatar">
            <FolderSyncIcon size={16} />
          </div>
        ) : conv.kind === "dm" && isSupervisorUser(conv.peer) ? (
          <div className="avatar sm sup-avatar">
            <CpuIcon size={16} />
            {peerOnline && <i className="online-dot" />}
          </div>
        ) : conv.kind === "dm" && conv.peer?.is_bot ? (
          <div className="avatar sm bot-avatar">
            <BotIcon />
          </div>
        ) : (
          <div className="avatar sm">{convAvatarText(conv)}</div>
        )}
        <div className={cx("chat-head-main")}>
          <div className={cx("chat-title")}>
            <span className={cx("chat-title-text")}>{title}</span>
            {isPaDm && (
              <span className="sup-inline-badge" data-testid="pa-header-badge">
                <span>
                  <span className={cx("pa-badge-prefix")}>个人 </span>Agent
                </span>
              </span>
            )}
            {!isPaDm && conv.kind === "dm" && isSupervisorUser(conv.peer) && (
              <span className="sup-inline-badge">主管</span>
            )}
          </div>
          <div className={cx("chat-status")}>
            {isPaDm
              ? isPaActive
                ? wsReady
                  ? paHostLabel
                    ? `跨设备在线 · ${paHostLabel}`
                    : "跨设备在线"
                  : "离线 · 重连中"
                : "个人 Agent · 已停用"
              : conv.kind === "self"
                ? "在你的设备间同步消息与文件"
                : conv.kind === "dm"
                  ? isSupervisorUser(conv.peer)
                    ? isLocalSupDm && !wsReady
                      ? "机器主管 · 本机离线直连（纯文本）"
                      : peerOnline || isLocalSupDm
                        ? isLocalSupDm
                          ? "机器主管 · 本机在线"
                          : "机器主管 · 在线"
                        : "机器主管 · 离线"
                    : conv.peer?.is_bot
                      ? "机器人"
                      : peerOnline
                        ? "在线"
                        : conv.peer?.last_seen_at
                          ? `最后在线 ${new Date(conv.peer.last_seen_at).toLocaleString()}`
                          : "离线"
                  : `${conv.member_count} 名成员`}
          </div>
        </div>

        <div className={cx("chat-head-actions")}>
          {isPaDm && (
            <button
              type="button"
              className={cx("icon-btn chat-head-btn")}
              title="个人 Agent 设置与模型"
              aria-label="个人 Agent 设置与模型"
              data-testid="chat-pa-settings-btn"
              onClick={openPersonalAgentModelSettings}
            >
              <GearIcon />
            </button>
          )}

          {!isPaDm && activeConvHasSupervisor && (
            <>
              {!paEnabled && (
                <button
                  type="button"
                  className={cx("icon-btn chat-head-btn sup-head-btn")}
                  title="查看推理记录"
                  data-testid="chat-subagents-btn"
                  onClick={() =>
                    onOpenSupDrawer({
                      open: true,
                      tab: "subagents",
                      runId: null,
                    })
                  }
                >
                  <CpuIcon size={15} />
                  <span>推理记录</span>
                </button>
              )}
              {activeSupervisorHost && conv.kind === "dm" && (
                <button
                  type="button"
                  className={cx("icon-btn chat-head-btn")}
                  title="内置 Agent 配置"
                  aria-label="内置 Agent 配置"
                  data-testid="chat-supervisor-config-btn"
                  onClick={onOpenSupConfig}
                >
                  <GearIcon />
                </button>
              )}
            </>
          )}

          {meetingBase &&
            !isPaDm &&
            conv.kind !== "self" &&
            !readonly &&
            !(
              conv.kind === "dm" &&
              (conv.peer?.is_bot ||
                conv.peer?.account_kind === "bot" ||
                conv.peer?.account_kind === "supervisor" ||
                Boolean(activeSupervisor))
            ) && (
              <button
                type="button"
                className={cx("icon-btn chat-head-btn chat-head-label-btn")}
                title="发起会议"
                aria-label="发起会议"
                onClick={onStartMeeting}
              >
                <VideoIcon size={15} />
                <span>发起会议</span>
              </button>
            )}
          <button
            className={cx("icon-btn chat-head-btn")}
            title="搜索聊天记录"
            aria-label="搜索聊天记录"
            onClick={() => {
              ++searchReqGenRef.current;
              setShowSearch((v) => !v);
              setSearchQ("");
              setSearchRes(null);
            }}
          >
            <SearchIcon size={16} />
          </button>
          <button
            className={cx("icon-btn chat-head-btn")}
            title={conv.kind === "group" ? "群聊信息" : "会话详情与文件"}
            aria-label={conv.kind === "group" ? "群聊信息" : "会话详情与文件"}
            onClick={onToggleInfo}
          >
            ⋯
          </button>
        </div>
      </header>

      {conv.kind === "group" && (
        <AnnouncementBar
          key={conv.id}
          convId={conv.id}
          announcement={conv.announcement}
          canEdit={conv.owner_id === meId}
        />
      )}
      <PinnedBar
        convId={conv.id}
        pins={pins}
        readonly={readonly}
        onUnpin={onUnpin}
        onJump={onJump}
      />

      {showSearch && (
        <div className={cx("search-panel")}>
          <input
            autoFocus
            placeholder="搜索聊天记录"
            value={searchQ}
            onChange={(e) => doSearch(e.target.value)}
          />
          <div className={cx("search-res")}>
            {searchRes?.length === 0 && <div className="msg-sys">无结果</div>}
            {searchRes?.map((m) => (
              <button
                type="button"
                key={m.id}
                className="sr-item"
                onClick={() => {
                  ++searchReqGenRef.current;
                  setShowSearch(false);
                  setSearchQ("");
                  setSearchRes(null);
                  onJump(m.id, m.seq);
                }}
              >
                <span className="sr-sender">{m.sender_name}</span>
                <span className="sr-content">{m.content}</span>
                <span className="sr-time">
                  {new Date(m.created_at).toLocaleDateString()}
                </span>
              </button>
            ))}
          </div>
        </div>
      )}
    </>
  );
});

export default ChatHeader;
