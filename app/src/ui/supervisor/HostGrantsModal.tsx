import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { acp, ApiError, auth, session } from "../../api";
import { useShallow } from "zustand/react/shallow";
import { getState, resolveEffectiveHostRoleInfo, useAppStore } from "../../store";
import type { AcpHost, HostGrantView, HostRole, UserPublic } from "../../types";
import {
  applyLocalHostGrantsPatch,
  beginHostGrantMutation,
  getHostGrantEventGen,
  getHostGrantFetchGen,
  hasCurrentFullHostGrants,
  refreshHostGrants,
} from "../../ws";
import Avatar from "../Avatar";
import ModalDialog from "../ModalDialog";
import { SearchIcon, TrashIcon, XIcon } from "../icons";
import { hostRoleLabel, hostRoleRank } from "./supervisorMeta";

const cx = bindStyles(styles);

function formatGrantError(e: unknown, fallback: string): string {
  if (e instanceof ApiError && e.status === 409 && e.code === "last_owner") {
    return "至少需要保留一名 Owner，无法降级或移除最后一位所有者。";
  }
  return e instanceof Error ? e.message : fallback;
}

export default function HostGrantsModal({
  host,
  onClose,
}: {
  host: AcpHost;
  onClose: () => void;
}) {
  const titleId = useId();
  const { rawGrants, meId, storeHost } = useAppStore(useShallow((s) => ({
    rawGrants: s.hostGrants[host.id],
    meId: s.me?.id,
    storeHost: s.acpHosts.find((x) => x.id === host.id) ?? null,
  })));
  const grants: HostGrantView[] = rawGrants ?? [];
  const liveHost = storeHost ?? host;
  const accessTrackRef = useRef({
    hostId: host.id,
    sawHostInStore: Boolean(storeHost),
    sawRole: Boolean(liveHost.my_role),
  });
  if (accessTrackRef.current.hostId !== host.id) {
    accessTrackRef.current = {
      hostId: host.id,
      sawHostInStore: Boolean(storeHost),
      sawRole: Boolean(liveHost.my_role),
    };
  } else {
    if (storeHost) accessTrackRef.current.sawHostInStore = true;
    if (liveHost.my_role) accessTrackRef.current.sawRole = true;
  }
  const hostRemovedFromStore = accessTrackRef.current.sawHostInStore && !storeHost;
  const {
    role: effectiveRole,
    version: bestVersion,
    grantsKnown,
    pairedGrantsVer,
    myGrantRole,
  } = useAppStore(useShallow((s) => resolveEffectiveHostRoleInfo(s, host)));
  const grantsCanJudgeAccess =
    !effectiveRole ||
    (pairedGrantsVer !== null && (bestVersion === null || pairedGrantsVer >= bestVersion));
  const grantsOmitMe = Boolean(
    grantsKnown && grantsCanJudgeAccess && myGrantRole === undefined,
  );
  const protocolConfirmedNoRole =
    !effectiveRole &&
    (bestVersion !== null ||
      liveHost.owner_count !== undefined ||
      liveHost.is_team !== undefined ||
      accessTrackRef.current.sawRole);
  const isAccessRevoked = hostRemovedFromStore || grantsOmitMe || protocolConfirmedNoRole;
  const isOwner = !isAccessRevoked && hostRoleRank(effectiveRole) >= 3;

  const [loading, setLoading] = useState(true);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [err, setErr] = useState("");
  const [searchErr, setSearchErr] = useState("");
  const [q, setQ] = useState("");
  const [searching, setSearching] = useState(false);
  const [candidates, setCandidates] = useState<UserPublic[] | null>(null);
  const [newRole, setNewRole] = useState<HostRole>("operator");
  const errSeqRef = useRef(0);
  const searchSeqRef = useRef(0);
  const opSeqRef = useRef(0);

  const showErr = useCallback((msg: string): number => {
    const seq = ++errSeqRef.current;
    setErr(msg);
    return seq;
  }, []);

  const loadGrants = useCallback(async () => {
    setLoading(true);
    const errSeq = showErr("");
    try {
      const res = await refreshHostGrants(host.id);
      if (res === null && getState().hostGrants[host.id] === undefined && errSeq === errSeqRef.current) {
        setErr("未能同步到最新授权列表，请重试");
      }
    } catch (e) {
      if (errSeq === errSeqRef.current) {
        setErr(formatGrantError(e, "加载授权成员失败"));
      }
    } finally {
      setLoading(false);
    }
  }, [host.id, showErr]);

  useEffect(() => {
    if (isAccessRevoked) {
      onClose();
    }
  }, [isAccessRevoked, onClose]);

  useEffect(() => {
    void loadGrants();
  }, [loadGrants]);

  const runSearch = async () => {
    const kw = q.trim();
    const searchSeq = ++searchSeqRef.current;
    setCandidates(null);
    setSearchErr("");
    if (!kw) {
      setSearching(false);
      return;
    }
    setSearching(true);
    try {
      const rows = await auth.searchUser(kw);
      if (searchSeq !== searchSeqRef.current) return;
      const existing = new Set(grants.map((g) => g.user.id));
      setCandidates(
        rows.filter((u) => !u.is_bot && u.account_kind !== "supervisor" && !existing.has(u.id)),
      );
    } catch (e) {
      if (searchSeq === searchSeqRef.current) {
        setSearchErr(formatGrantError(e, "搜索用户失败"));
      }
    } finally {
      if (searchSeq === searchSeqRef.current) {
        setSearching(false);
      }
    }
  };

  const settlePatchRefresh = async (
    syncPromise: Promise<HostGrantView[] | null> | null,
    actionDoneText: string,
  ) => {
    if (!syncPromise) return;
    const errSeq = errSeqRef.current;
    try {
      const synced = await syncPromise;
      if (errSeq !== errSeqRef.current) return;
      if (synced === null && !hasCurrentFullHostGrants(host.id)) {
        setErr(`${actionDoneText}，但未能同步最新授权列表，请重试`);
      }
    } catch (e) {
      if (errSeq !== errSeqRef.current) return;
      if (!hasCurrentFullHostGrants(host.id)) {
        setErr(`${actionDoneText}，但同步最新授权列表失败：${formatGrantError(e, "请重试")}`);
      }
    }
  };

  const settleFailureRefresh = async (
    syncPromise: Promise<HostGrantView[] | null> | null,
    baseErr: string,
  ) => {
    const errSeq = showErr(baseErr);
    if (!syncPromise) return;
    try {
      const synced = await syncPromise;
      if (errSeq !== errSeqRef.current) return;
      if (synced === null && !hasCurrentFullHostGrants(host.id)) {
        setErr(`${baseErr}；未能同步最新授权列表，请重试`);
      }
    } catch (re) {
      if (errSeq !== errSeqRef.current) return;
      if (!hasCurrentFullHostGrants(host.id)) {
        setErr(`${baseErr}；同步最新授权列表失败：${formatGrantError(re, "请重试")}`);
      }
    }
  };

  const addMember = async (user: UserPublic) => {
    const opSeq = ++opSeqRef.current;
    setBusyId(user.id);
    showErr("");
    const beforeEvGen = getHostGrantEventGen(host.id);
    const beforeFetchGen = getHostGrantFetchGen(host.id);
    const beforeSess = session();
    const endMutation = beginHostGrantMutation(host.id);
    let failRefreshPromise: Promise<HostGrantView[] | null> | null = null;
    try {
      let added: HostGrantView;
      let version: number | null;
      try {
        ({ grant: added, version } = await acp.upsertGrantWithVersion(host.id, user.id, newRole));
      } catch (e) {
        endMutation({
          reconcile: true,
          onRefresh: (p) => {
            failRefreshPromise = p;
          },
        });
        throw e;
      }
      endMutation({ reconcile: false });
      let syncPromise: Promise<HostGrantView[] | null> | null = null;
      applyLocalHostGrantsPatch(
        host.id,
        beforeEvGen,
        beforeSess,
        (prev) => [...prev.filter((g) => g.user.id !== user.id), added],
        {
          version,
          beforeFetchGen,
          targetUserId: user.id,
          onRefresh: (p) => {
            syncPromise = p;
          },
        },
      );
      setCandidates((prev) => prev?.filter((u) => u.id !== user.id) ?? null);
      await settlePatchRefresh(syncPromise, "已添加成员授权");
    } catch (e) {
      await settleFailureRefresh(failRefreshPromise, formatGrantError(e, "添加授权失败"));
    } finally {
      endMutation({ reconcile: true });
      setBusyId((cur) => (opSeq === opSeqRef.current && cur === user.id ? null : cur));
    }
  };

  const changeRole = async (userId: string, role: HostRole) => {
    const opSeq = ++opSeqRef.current;
    setBusyId(userId);
    showErr("");
    const beforeEvGen = getHostGrantEventGen(host.id);
    const beforeFetchGen = getHostGrantFetchGen(host.id);
    const beforeSess = session();
    const endMutation = beginHostGrantMutation(host.id);
    let failRefreshPromise: Promise<HostGrantView[] | null> | null = null;
    try {
      let updated: HostGrantView;
      let version: number | null;
      try {
        ({ grant: updated, version } = await acp.upsertGrantWithVersion(host.id, userId, role));
      } catch (e) {
        endMutation({
          reconcile: true,
          onRefresh: (p) => {
            failRefreshPromise = p;
          },
        });
        throw e;
      }
      endMutation({ reconcile: false });
      let syncPromise: Promise<HostGrantView[] | null> | null = null;
      applyLocalHostGrantsPatch(
        host.id,
        beforeEvGen,
        beforeSess,
        (prev) => prev.map((g) => (g.user.id === userId ? updated : g)),
        {
          version,
          beforeFetchGen,
          targetUserId: userId,
          onRefresh: (p) => {
            syncPromise = p;
          },
        },
      );
      await settlePatchRefresh(syncPromise, "角色已修改");
    } catch (e) {
      await settleFailureRefresh(failRefreshPromise, formatGrantError(e, "修改角色失败"));
    } finally {
      endMutation({ reconcile: true });
      setBusyId((cur) => (opSeq === opSeqRef.current && cur === userId ? null : cur));
    }
  };

  const removeMember = async (userId: string) => {
    const opSeq = ++opSeqRef.current;
    setBusyId(userId);
    showErr("");
    const beforeEvGen = getHostGrantEventGen(host.id);
    const beforeFetchGen = getHostGrantFetchGen(host.id);
    const beforeSess = session();
    const endMutation = beginHostGrantMutation(host.id);
    let failRefreshPromise: Promise<HostGrantView[] | null> | null = null;
    try {
      let version: number | null;
      try {
        ({ version } = await acp.deleteGrantWithVersion(host.id, userId));
      } catch (e) {
        endMutation({
          reconcile: true,
          onRefresh: (p) => {
            failRefreshPromise = p;
          },
        });
        throw e;
      }
      endMutation({ reconcile: false });
      let syncPromise: Promise<HostGrantView[] | null> | null = null;
      applyLocalHostGrantsPatch(
        host.id,
        beforeEvGen,
        beforeSess,
        (prev) => prev.filter((g) => g.user.id !== userId),
        {
          version,
          beforeFetchGen,
          targetUserId: userId,
          onRefresh: (p) => {
            syncPromise = p;
          },
        },
      );
      await settlePatchRefresh(syncPromise, "已移除授权");
    } catch (e) {
      await settleFailureRefresh(failRefreshPromise, formatGrantError(e, "移除授权失败"));
    } finally {
      endMutation({ reconcile: true });
      setBusyId((cur) => (opSeq === opSeqRef.current && cur === userId ? null : cur));
    }
  };

  return (
    <ModalDialog labelledBy={titleId} onClose={onClose} data-testid="host-grants-modal">
      <div className={cx("acp-modal sup-modal")}>
        <div className={cx("st-card-head")}>
          <div>
            <h3 id={titleId}>团队授权 · @{host.name}</h3>
            <div className={cx("st-card-sub")}>
              Owner 可管理授权/主管/凭据；Operator 可执行任务与审批；Viewer 仅可查看过程
            </div>
          </div>
          <button type="button" className={cx("icon-btn")} aria-label="关闭" onClick={onClose}>
            <XIcon size={16} />
          </button>
        </div>

        {err && <div className={cx("auth-err")}>{err}</div>}

        {isOwner && (
          <div className={cx("sup-grant-add")}>
            <div className={cx("row")} style={{ gap: 8 }}>
              <div className={cx("conv-search-bar")} style={{ flex: 1 }}>
                <span className={cx("conv-search-icon")}>
                  <SearchIcon size={14} />
                </span>
                <input
                  className={cx("search")}
                  placeholder="搜索用户名或昵称添加成员"
                  value={q}
                  onChange={(e) => setQ(e.target.value)}
                  onKeyDown={(e) => e.key === "Enter" && void runSearch()}
                />
              </div>
              <select
                className={cx("acp-select")}
                aria-label="授予角色"
                value={newRole}
                onChange={(e) => setNewRole(e.target.value as HostRole)}
              >
                <option value="viewer">Viewer</option>
                <option value="operator">Operator</option>
                <option value="owner">Owner</option>
              </select>
              <button
                type="button"
                className={cx("btn-accent")}
                disabled={searching || !q.trim()}
                onClick={() => void runSearch()}
              >
                {searching ? "搜索中…" : "搜索"}
              </button>
            </div>

            {searchErr && <div className={cx("auth-err")}>{searchErr}</div>}

            {candidates !== null && (
              <div className={cx("sup-grant-results")}>
                {candidates.length === 0 ? (
                  <div className={cx("muted")} style={{ fontSize: 12, padding: "6px 2px" }}>
                    没有可添加的匹配用户
                  </div>
                ) : (
                  candidates.map((u) => (
                    <div key={u.id} className={cx("sup-grant-row")}>
                      <Avatar
                        size="sm"
                        userId={u.id}
                        name={u.display_name}
                        avatarVersion={u.avatar_version}
                        hasAvatar={u.has_avatar}
                      />
                      <div className={cx("grow")} style={{ minWidth: 0 }}>
                        <div className={cx("sup-grant-name")}>{u.display_name}</div>
                        <div className={cx("muted")} style={{ fontSize: 12 }}>
                          @{u.username}
                        </div>
                      </div>
                      <button
                        type="button"
                        className={cx("btn-accent sup-mini-btn")}
                        disabled={busyId === u.id}
                        onClick={() => void addMember(u)}
                      >
                        授予 {hostRoleLabel(newRole)}
                      </button>
                    </div>
                  ))
                )}
              </div>
            )}
          </div>
        )}

        <div className={cx("sup-grant-list")}>
          {loading && rawGrants === undefined ? (
            <div className={cx("muted sup-empty-pad")}>正在加载授权列表…</div>
          ) : rawGrants === undefined ? (
            <div
              className={cx("muted sup-empty-pad")}
              style={{ display: "flex", flexDirection: "column", alignItems: "center", gap: 8 }}
            >
              <span>未能加载授权列表</span>
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                onClick={() => void loadGrants()}
              >
                重试
              </button>
            </div>
          ) : rawGrants.length === 0 ? (
            <div className={cx("muted sup-empty-pad")}>暂无授权记录</div>
          ) : (
            rawGrants.map((g) => {
              const isMe = g.user.id === meId;
              const hideDelete = isMe || g.role === "owner";
              return (
                <div key={g.user.id} className={cx("sup-grant-row")}>
                  <Avatar
                    size="sm"
                    userId={g.user.id}
                    name={g.user.display_name}
                    avatarVersion={g.user.avatar_version}
                    hasAvatar={g.user.has_avatar}
                  />
                  <div className={cx("grow")} style={{ minWidth: 0 }}>
                    <div className={cx("sup-grant-name")}>
                      {g.user.display_name}
                      {isMe && (
                        <span className={cx("acp-chip")} style={{ marginLeft: 6 }}>
                          我
                        </span>
                      )}
                    </div>
                    <div className={cx("muted")} style={{ fontSize: 12 }}>
                      @{g.user.username}
                    </div>
                  </div>
                  {isOwner ? (
                    <>
                      <select
                        className={cx("acp-select")}
                        aria-label={`${g.user.username} 角色`}
                        value={g.role}
                        disabled={busyId === g.user.id}
                        onChange={(e) =>
                          void changeRole(g.user.id, e.target.value as HostRole)
                        }
                      >
                        <option value="viewer">Viewer</option>
                        <option value="operator">Operator</option>
                        <option value="owner">Owner</option>
                      </select>
                      {!hideDelete ? (
                        <button
                          type="button"
                          className={cx("icon-btn")}
                          title="移除授权"
                          aria-label={`移除 ${g.user.username}`}
                          disabled={busyId === g.user.id}
                          onClick={() => void removeMember(g.user.id)}
                        >
                          <TrashIcon size={14} />
                        </button>
                      ) : (
                        <span style={{ width: 28, flexShrink: 0 }} aria-hidden="true" />
                      )}
                    </>
                  ) : (
                    <span className={cx("acp-chip")}>{hostRoleLabel(g.role)}</span>
                  )}
                </div>
              );
            })
          )}
        </div>
      </div>
    </ModalDialog>
  );
}
