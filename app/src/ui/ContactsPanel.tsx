import { useMemo, useState } from "react";
import { auth, friends, getServer } from "../api";
import { useShallow } from "zustand/react/shallow";
import {
  isPersonalAgentUser,
  personalAgentAccountKeyOf,
  selectPersonalAgent,
  setState,
  useAppStore,
} from "../store";
import type { FriendView, UserPublic } from "../types";
import { openConversation } from "../ws";
import Avatar from "./Avatar";
import EmptyState from "./EmptyState";
import { confirmDialog } from "./Modal";
import { SkeletonLines } from "./Skeleton";
import { AZ_INDEX, groupFriendsByLetter } from "./contactsAz";
import { SearchIcon, TrashIcon } from "./icons";
import { isSupervisorUser } from "./supervisor/supervisorMeta";
import { bindStyles } from "../styles/cx";
import styles from "./ContactsPanel.module.css";

const cx = bindStyles(styles);

/** 搜索结果行：已是好友的给「发消息」，非好友走加好友流程 */
export function FoundUserRow({
  u,
  friendList,
  picked,
  msg,
  onPick,
  onMsg,
  onSend,
  onDm,
}: {
  u: UserPublic;
  friendList: FriendView[];
  picked: boolean;
  msg: string;
  onPick: () => void;
  onMsg: (v: string) => void;
  onSend: () => void;
  onDm: () => void;
}) {
  const isFriend = friendList.some((f) => f.user.id === u.id);
  return (
    <div className={cx("row found contact-row-card")} data-testid="contact-found-row">
      <Avatar
        userId={u.id}
        name={u.display_name}
        avatarVersion={u.avatar_version}
        hasAvatar={u.has_avatar}
      />
      <div className={cx("grow")}>
        <div>{u.display_name}</div>
        <div className={cx("muted")}>@{u.username}</div>
      </div>
      {isFriend ? (
        <>
          <span className={cx("muted")}>已是好友</span>
          <button className={cx("primary")} onClick={onDm}>
            发消息
          </button>
        </>
      ) : picked ? (
        <>
          <input
            placeholder="验证消息（可选）"
            value={msg}
            onChange={(e) => onMsg(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && onSend()}
          />
          <button className={cx("primary")} onClick={onSend}>
            发送
          </button>
        </>
      ) : (
        <button className={cx("primary")} onClick={onPick}>
          加好友
        </button>
      )}
    </div>
  );
}

export async function reloadContacts() {
  const [f, r] = await Promise.all([friends.list(), friends.requests()]);
  setState({ friends: f, friendsLoaded: true, requests: r });
}

export default function ContactsPanel() {
  const { me, conversations, friends: friendList, requests, online, personalAgent, personalAgentAccountKey } = useAppStore(
    useShallow((s) => ({
      me: s.me,
      conversations: s.conversations,
      friends: s.friends,
      requests: s.requests,
      online: s.online,
      personalAgent: s.personalAgent,
      personalAgentAccountKey: s.personalAgentAccountKey,
    })),
  );
  const pa = selectPersonalAgent(
    { personalAgent, personalAgentAccountKey },
    personalAgentAccountKeyOf(getServer(), me?.id),
  );
  const [q, setQ] = useState("");
  const [results, setResults] = useState<UserPublic[] | null>(null);
  const [picked, setPicked] = useState<UserPublic | null>(null);
  const [msg, setMsg] = useState("");
  const [hint, setHint] = useState("");
  const [searching, setSearching] = useState(false);
  const [activeLetter, setActiveLetter] = useState<string | null>(null);

  const search = async () => {
    setResults(null);
    setPicked(null);
    setHint("");
    if (!q.trim()) return;
    setSearching(true);
    try {
      const r = await auth.searchUser(q.trim());
      setResults(r);
      if (r.length === 0) setHint("没有匹配的用户");
    } catch {
      setHint("搜索失败");
    } finally {
      setSearching(false);
    }
  };

  const sendReq = async () => {
    if (!picked) return;
    try {
      await friends.sendRequest(picked.username, msg);
      setHint("已发送好友请求");
      setPicked(null);
      setResults(null);
      setQ("");
      setMsg("");
      void reloadContacts();
    } catch (e) {
      setHint(e instanceof Error ? e.message : "发送失败");
    }
  };

  const openDm = (u: UserPublic) => {
    const c = conversations.find((x) => x.kind === "dm" && x.peer?.id === u.id);
    if (c) openConversation(c.id);
    else {
      setState({ activeConv: null, tab: "chats" });
    }
  };

  const removeFriend = async (u: UserPublic) => {
    if (
      !(await confirmDialog(`删除好友 ${u.display_name}？会话将变为只读。`, {
        danger: true,
        okText: "删除",
      }))
    )
      return;
    await friends.remove(u.id);
    await reloadContacts();
  };

  const groups = useMemo(() => groupFriendsByLetter(friendList), [friendList]);
  const present = useMemo(() => new Set(groups.map((g) => g.letter)), [groups]);

  const jump = (letter: string) => {
    setActiveLetter(letter);
    document.getElementById(`contact-letter-${letter}`)?.scrollIntoView({
      block: "start",
      behavior: "smooth",
    });
  };

  return (
    <main className={cx("contacts")} data-testid="contacts-panel">
      <div className={cx("contacts-layout contacts-inner")}>
        <div className={cx("contacts-main")} style={{ display: "flex", flexDirection: "column", gap: 18 }}>
          <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between" }}>
            <h2 style={{ margin: 0 }}>联系人与团队成员</h2>
            <span className={cx("status-pill")}>共 {friendList.length} 位好友</span>
          </div>

          <div className={cx("bento-grid")}>
            <section className={cx("bento-card")}>
              <h3>
                <span>添加好友</span>
              </h3>
              <div className={cx("row")} style={{ gap: 8 }}>
                <div className={cx("conv-search-bar")} style={{ flex: 1 }}>
                  <span className={cx("conv-search-icon")}>
                    <SearchIcon size={14} />
                  </span>
                  <input
                    className={cx("search")}
                    placeholder="搜索用户名或昵称"
                    value={q}
                    onChange={(e) => setQ(e.target.value)}
                    onKeyDown={(e) => e.key === "Enter" && search()}
                  />
                </div>
                <button className={cx("btn-accent")} onClick={search}>
                  搜索
                </button>
              </div>
              {searching && <SkeletonLines rows={2} />}
              {!searching && results?.length === 0 && (
                <EmptyState
                  variant="search"
                  title="没有匹配的用户"
                  hint="换个关键词试试"
                  testId="empty-search"
                />
              )}
              {results?.map((u) => (
                <FoundUserRow
                  key={u.id}
                  u={u}
                  friendList={friendList}
                  picked={picked?.id === u.id}
                  msg={msg}
                  onPick={() => setPicked(u)}
                  onMsg={setMsg}
                  onSend={sendReq}
                  onDm={() => openDm(u)}
                />
              ))}
              {hint && <div className={cx("muted")}>{hint}</div>}
            </section>

            <section className={cx("bento-card")}>
              <h3>
                <span>
                  新的朋友{" "}
                  {requests.incoming.length > 0 && `(${requests.incoming.length})`}
                </span>
              </h3>
              {requests.incoming.length === 0 && requests.outgoing.length === 0 && (
                <div className={cx("empty-inline")} data-testid="empty-requests">
                  暂无好友请求
                </div>
              )}
              {requests.incoming.map((r) => (
                <div className={cx("row contact-row-card")} key={r.id}>
                  <Avatar
                    userId={r.user.id}
                    name={r.user.display_name}
                    avatarVersion={r.user.avatar_version}
                    hasAvatar={r.user.has_avatar}
                  />
                  <div className={cx("grow")}>
                    <div>{r.user.display_name}</div>
                    <div className={cx("muted")}>{r.message || "请求加你为好友"}</div>
                  </div>
                  <button
                    className={cx("primary")}
                    onClick={() => friends.accept(r.id).then(reloadContacts)}
                  >
                    接受
                  </button>
                  <button onClick={() => friends.decline(r.id).then(reloadContacts)}>拒绝</button>
                </div>
              ))}
              {requests.outgoing.map((r) => (
                <div className={cx("row contact-row-card")} key={r.id}>
                  <Avatar
                    userId={r.user.id}
                    name={r.user.display_name}
                    avatarVersion={r.user.avatar_version}
                    hasAvatar={r.user.has_avatar}
                  />
                  <div className={cx("grow")}>
                    <div>{r.user.display_name}</div>
                    <div className={cx("muted")}>等待对方通过</div>
                  </div>
                </div>
              ))}
            </section>
          </div>

          <section className={cx("bento-card")} data-testid="contacts-book">
            <h3>我的好友（{friendList.length}）</h3>
            {friendList.length === 0 ? (
              <EmptyState
                variant="contacts"
                title="还没有好友"
                hint="搜索用户名添加一位朋友"
                testId="empty-friends"
              />
            ) : (
              groups.map((g) => (
                <div key={g.letter}>
                  <div className={cx("contact-letter")} id={`contact-letter-${g.letter}`}>
                    {g.letter}
                  </div>
                  {g.friends.map((f) => {
                    const u = f.user;
                    const isPaUser = isPersonalAgentUser(pa, u.id);
                    return (
                      <div className={cx("row contact-row-card")} key={u.id}>
                        <Avatar
                          userId={u.id}
                          name={isPaUser && pa?.display_name ? pa.display_name : u.display_name}
                          avatarVersion={u.avatar_version}
                          hasAvatar={u.has_avatar}
                        >
                          {online[u.id] && <i className={cx("online-dot")} />}
                        </Avatar>
                        <div className={cx("contact-meta")}>
                          <div className={cx("contact-name")}>
                            {isPaUser && pa?.display_name ? pa.display_name : u.display_name}
                          </div>
                          <div className={cx("contact-sub muted")}>
                            @{u.username} ·{" "}
                            {isPaUser
                              ? pa?.enabled
                                ? "个人 Agent"
                                : "个人 Agent · 已停用"
                              : isSupervisorUser(u)
                                ? online[u.id]
                                  ? "机器主管 · 在线"
                                  : "机器主管 · 离线"
                                : u.is_bot
                                  ? "机器人"
                                  : online[u.id]
                                    ? "在线"
                                    : "离线"}
                          </div>
                        </div>
                        <div className={cx("contact-row-ops")}>
                          <button className={cx("primary contact-dm-btn")} onClick={() => openDm(u)}>
                            发消息
                          </button>
                          {!isPaUser && (
                            <button
                              type="button"
                              className={cx("danger contact-del-btn")}
                              title="删除好友"
                              aria-label={`删除好友 ${u.display_name}`}
                              onClick={() => removeFriend(u)}
                            >
                              <TrashIcon size={14} />
                              <span className={cx("contact-del-txt")}>删除</span>
                            </button>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              ))
            )}
          </section>
        </div>

        {friendList.length > 0 && (
          <nav className={cx("az-index")} aria-label="通讯录字母索引" data-testid="contacts-az">
            {AZ_INDEX.map((L) => (
              <button
                key={L}
                type="button"
                className={cx(activeLetter === L ? "on" : "")}
                disabled={!present.has(L)}
                onClick={() => present.has(L) && jump(L)}
                title={L}
              >
                {L}
              </button>
            ))}
          </nav>
        )}
      </div>
    </main>
  );
}
