import { bindStyles } from "../../styles/cx";
import styles from "./MePanel.module.css";
import { Suspense, useEffect, useState } from "react";
import { auth, getServer } from "../../api";
import { clearRecent } from "../../localCache";
import { notifyEnabled } from "../../notify";
import {
  personalAgentAccountKeyOf,
  pushToast,
  selectPersonalAgent,
  setState,
  useAppSelector,
  useAppStore,
} from "../../store";
import { readThemeChoice } from "../../theme";
import { stopWs, takePendingMeSection } from "../../ws";
import Avatar from "../Avatar";
import { LazyFallback } from "../ChunkErrorBoundary";
import { LazyErrorBoundary, retryableLazy } from "../LazyErrorBoundary";
import SettingsShell from "../SettingsShell";
import { ArchiveIcon, BellIcon, BotIcon, CpuIcon, SlidersIcon, SparklesIcon, TerminalIcon, UserIcon } from "../icons";
import AccountSwitcherCard from "./AccountSwitcherCard";
import AgentSettingsSection from "./AgentSettingsSection";
import AutostartSetting from "./AutostartSetting";
import AvatarSetting from "./AvatarSetting";
import BotSettings from "./BotSettings";
import NotifySettings from "./NotifySettings";
import PushSettings from "./PushSettings";
import SecuritySettings from "./SecuritySettings";
import ServerSetting from "./ServerSetting";
import SetRow, { SetGroup } from "./SetRow";
import StorageUsage from "./StorageUsage";
import ThemeSetting from "./ThemeSetting";
import UpdateSetting from "./UpdateSetting";

const cx = bindStyles(styles);
const PersonalAgentSettings = retryableLazy(() => import("./PersonalAgentSettings"));
const LocalHarnessSettings = retryableLazy(() => import("./LocalHarnessSettings"));
const HarnessWorkspace = retryableLazy(() => import("../harness/HarnessWorkspace"));

/** 设置中心：通用设置、账号与安全（含多账号切换）、个人 Agent、本机与 Harness、消息通知、机器人接入、内置 Agent 与旧机器历史 */
export default function MePanel() {
  const me = useAppSelector((s) => s.me);
  const hostCount = useAppSelector((s) => s.acpHosts.length);
  const machineCount = useAppSelector((s) => s.harnessMachines.length);
  const paStatus = useAppSelector((s) => s.personalAgentStatus);
  const paSettingsJump = useAppSelector((s) => s.personalAgentSettingsJump);
  const accountKey = personalAgentAccountKeyOf(getServer(), me?.id);
  const personalAgent = useAppSelector((s) => selectPersonalAgent(s, accountKey));
  const [jumpTarget, setJumpTarget] = useState<{ id: string; seq: number } | null>(() => {
    const pending = takePendingMeSection();
    if (pending) return pending;
    return paSettingsJump > 0 ? { id: "personal-agent", seq: paSettingsJump } : null;
  });
  useEffect(() => {
    const onSection = () => {
      const pending = takePendingMeSection();
      if (!pending) return;
      setJumpTarget((prev) => ({
        id: pending.id,
        seq: Math.max((prev?.seq ?? 0) + 1, pending.seq),
      }));
    };
    window.addEventListener("chat:me-section", onSection);
    return () => window.removeEventListener("chat:me-section", onSection);
  }, []);
  useEffect(() => {
    if (paSettingsJump <= 0) return;
    setJumpTarget((prev) => ({
      id: "personal-agent",
      seq: Math.max((prev?.seq ?? 0) + 1, paSettingsJump),
    }));
    setState({ personalAgentSettingsJump: 0 });
  }, [paSettingsJump]);
  const themeChoice = readThemeChoice(localStorage);
  const themeSummary = themeChoice === "dark" ? "深色" : themeChoice === "light" ? "浅色" : "跟随系统";
  const paSummary =
    paStatus === "unsupported"
      ? "暂不支持"
      : personalAgent?.enabled
        ? personalAgent.display_name || "已启用"
        : "未启用";

  return (
    <SettingsShell
      title="设置"
      jumpTarget={jumpTarget}
      header={
        me ? (
          <div className={cx("me-hub-card")}>
            <Avatar
              userId={me.id}
              name={me.display_name}
              avatarVersion={me.avatar_version}
              hasAvatar={me.has_avatar}
            />
            <div className={cx("me-hub-meta")}>
              <div className={cx("me-hub-name")}>
                <span>{me.display_name}</span>
                {me.role === "admin" && <span className={cx("account-tag")}>管理员</span>}
              </div>
              <div className={cx("muted")}>@{me.username}</div>
            </div>
          </div>
        ) : undefined
      }
      sections={[
        {
          id: "general",
          label: "通用设置",
          summary: themeSummary,
          icon: SlidersIcon,
          render: () => <GeneralSection />,
        },
        {
          id: "account",
          label: "账号与安全",
          summary: me ? `@${me.username}` : undefined,
          icon: UserIcon,
          render: () => <AccountSection />,
        },
        {
          id: "personal-agent",
          label: "个人 Agent",
          summary: paSummary,
          icon: () => <SparklesIcon size={18} />,
          render: () => (
            <LazyErrorBoundary label="个人 Agent">
              <Suspense fallback={<LazyFallback label="正在加载个人 Agent 设置…" />}>
                <PersonalAgentSettings />
              </Suspense>
            </LazyErrorBoundary>
          ),
        },
        {
          id: "local-harness",
          label: "本机与 Harness",
          summary: hostCount > 0 ? `${hostCount} 台电脑` : undefined,
          icon: () => <TerminalIcon size={18} />,
          wide: true,
          render: () => (
            <LazyErrorBoundary label="本机与 Harness">
              <Suspense fallback={<LazyFallback label="正在加载本机与 Harness 设置…" />}>
                <LocalHarnessSettings
                  onOpenHistory={() =>
                    setJumpTarget((prev) => ({
                      id: "machine-history",
                      seq: (prev?.seq ?? 0) + 1,
                    }))
                  }
                />
              </Suspense>
            </LazyErrorBoundary>
          ),
        },
        {
          id: "notify",
          label: "消息通知",
          summary: notifyEnabled() ? "已开启" : "已关闭",
          icon: BellIcon,
          render: () => (
            <SetGroup>
              <NotifySettings />
              <PushSettings />
            </SetGroup>
          ),
        },
        {
          id: "bots",
          label: "机器人接入",
          icon: BotIcon,
          render: () => (
            <SetGroup>
              <BotSettings />
            </SetGroup>
          ),
        },
        {
          id: "agents",
          label: "内置 Agent",
          summary: hostCount > 0 ? `${hostCount} 台宿主机` : undefined,
          icon: () => <CpuIcon size={18} />,
          wide: true,
          render: () => <AgentSettingsSection />,
        },
        {
          id: "machine-history",
          label: "旧机器历史",
          summary: machineCount > 0 ? `${machineCount} 台机器` : undefined,
          icon: ArchiveIcon,
          wide: true,
          render: () => (
            <div
              style={{
                display: "flex",
                height: "min(700px, calc(100dvh - 150px))",
                minHeight: 420,
                border: "1px solid var(--border-color)",
                borderRadius: 14,
                overflow: "hidden",
              }}
            >
              <LazyErrorBoundary label="旧机器历史">
                <Suspense fallback={<LazyFallback label="正在加载旧机器通知历史…" />}>
                  <HarnessWorkspace embedded />
                </Suspense>
              </LazyErrorBoundary>
            </div>
          ),
        },
      ]}
    />
  );
}

function AccountSection() {
  const me = useAppStore((s) => s.me);
  const [name, setName] = useState(me?.display_name ?? "");
  const [hint, setHint] = useState("");

  const save = async () => {
    try {
      const updated = await auth.updateMe(name.trim());
      setState({ me: updated });
      setHint("已保存");
    } catch (e) {
      setHint(e instanceof Error ? e.message : "保存失败");
    }
  };

  const logout = () => {
    auth.logout();
    stopWs();
    window.dispatchEvent(new Event("chat:logout"));
  };

  return (
    <div style={{ display: "flex", flexDirection: "column", gap: 16 }}>
      <section className={cx("card me-profile")}>
        <AvatarSetting />
        <div className={cx("grow")}>
          <div className={cx("me-name")}>{me?.display_name}</div>
          <div className={cx("muted")}>@{me?.username}</div>
          <div className={cx("row")}>
            <input
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="昵称"
              maxLength={50}
            />
            <button
              className={cx("primary")}
              disabled={!name.trim() || name.trim() === me?.display_name}
              onClick={save}
            >
              保存昵称
            </button>
          </div>
          {hint && <div className={cx("muted")}>{hint}</div>}
        </div>
      </section>

      <AccountSwitcherCard />

      <SetGroup>
        <SecuritySettings />
      </SetGroup>

      <section className={cx("card set-group set-logout-card")}>
        <button className={cx("set-logout")} onClick={logout}>
          退出当前账号
        </button>
      </section>
    </div>
  );
}

function GeneralSection() {
  return (
    <SetGroup>
      <ThemeSetting />
      <StorageUsage />
      <SetRow label="本地消息缓存" desc="清理此设备上保存的最近会话消息缓存">
        <button
          type="button"
          className={cx("btn-ghost")}
          onClick={() => {
            clearRecent();
            pushToast({ title: "本地缓存已清理", text: "已移除本设备上的会话缓存数据" });
          }}
        >
          清理缓存
        </button>
      </SetRow>
      <ServerSetting />
      <UpdateSetting />
      {__IS_DESKTOP_TARGET__ && <AutostartSetting />}
    </SetGroup>
  );
}
