import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { BACK_PRIORITY, pushBackLayer } from "./chat/backStack";
import { ChevronLeftIcon, ChevronRightIcon } from "./icons";
import { hasOpenModalDialog } from "./useLightDismissDialog";
import { useMobileLayout } from "./useMobileViewport";
import { useSwipeBack } from "./useSwipeBack";
import { bindStyles } from "../styles/cx";
import styles from "./SettingsShell.module.css";

const cx = bindStyles(styles);

export type SettingsSection = {
  id: string;
  label: string;
  /** 一级菜单显示图标，子菜单可省略 */
  icon?: () => ReactNode;
  /** 移动端列表项右侧摘要文本 */
  summary?: string;
  /** 表格类内容用宽版 */
  wide?: boolean;
  /** 有 children 的是分组（可折叠的一级菜单），本身没有内容 */
  render?: () => ReactNode;
  children?: SettingsSection[];
};

const leaves = (xs: SettingsSection[]): SettingsSection[] =>
  xs.flatMap((x) => (x.children ? leaves(x.children) : [x]));

/** 微信设置式布局：左边分类（可两级）、右边当前分类的内容。窄屏先只列分类，点进去再看内容，左上角返回。 */
export default function SettingsShell({
  sections,
  title,
  header,
  jumpTarget,
}: {
  sections: SettingsSection[];
  title?: string;
  /** 可选顶栏概览卡片（仅展示，不含 button 以保持导航焦点序） */
  header?: ReactNode;
  /** 可选页内跳转目标（每次递增 seq 触发跳转） */
  jumpTarget?: { id: string; seq: number } | null;
}) {
  const all = leaves(sections);
  const [id, setId] = useState(all[0].id);
  // 只影响窄屏：true = 正在看某个分类的内容
  const [opened, setOpened] = useState(false);
  // 折叠起来的分组；默认全部展开
  const [folded, setFolded] = useState<Set<string>>(new Set());
  const cur = all.find((x) => x.id === id) ?? all[0];

  useEffect(() => {
    if (!jumpTarget) return;
    setId(jumpTarget.id);
    setOpened(true);
  }, [jumpTarget]);

  const isMobile = useMobileLayout();
  const navRef = useRef<HTMLElement>(null);
  const scrimRef = useRef<HTMLDivElement>(null);
  const bodyRef = useRef<HTMLDivElement>(null);
  const closeSection = useCallback(() => setOpened(false), []);

  // 移动端设置子页：接入系统返回栈（page 级）与页内右滑返回
  useEffect(() => {
    if (!isMobile || !opened) return;
    return pushBackLayer(closeSection, { priority: BACK_PRIORITY.page });
  }, [isMobile, opened, closeSection]);

  // 移动端打开子页时对底层导航栏置 inert，避免焦点与读屏穿透到被遮挡的列表
  useEffect(() => {
    const nav = navRef.current;
    if (!nav) return;
    nav.inert = isMobile && opened;
    return () => {
      nav.inert = false;
    };
  }, [isMobile, opened]);

  useSwipeBack({
    ref: bodyRef,
    scrimRef,
    enabled: isMobile && opened,
    canStart: () => !hasOpenModalDialog(),
    onBack: closeSection,
  });

  const item = (x: SettingsSection, sub: boolean) => (
    <button
      key={x.id}
      type="button"
      className={cx(`st-nav-item${sub ? " sub" : ""}${x.id === cur.id ? " on" : ""}`)}
      onClick={() => {
        setId(x.id);
        setOpened(true);
      }}
    >
      {x.icon && (
        <span className={cx("st-nav-ico")}>
          <x.icon />
        </span>
      )}
      <span className={cx("st-nav-label")}>{x.label}</span>
      {x.summary && <span className={cx("st-nav-summary")}>{x.summary}</span>}
      <span className={cx("st-nav-chevron")} aria-hidden="true">
        <ChevronRightIcon size={15} />
      </span>
    </button>
  );

  return (
    <main className={cx(`st-shell${opened ? " opened" : ""}`)}>
      <nav ref={navRef} className={cx("st-nav")}>
        {title && <h2 className={cx("st-nav-title")}>{title}</h2>}
        {header && <div className={cx("st-nav-header")}>{header}</div>}
        <div className={cx("st-nav-list")}>
          {sections.map((x) => {
            if (!x.children) return item(x, false);
            const open = !folded.has(x.id);
            return (
              <div key={x.id} className={cx("st-nav-group")}>
                <button
                  type="button"
                  className={cx(`st-nav-item st-nav-parent${open ? " open" : ""}`)}
                  aria-expanded={open}
                  onClick={() =>
                    setFolded((f) => {
                      const n = new Set(f);
                      if (open) n.add(x.id);
                      else n.delete(x.id);
                      return n;
                    })
                  }
                >
                  {x.icon && (
                    <span className={cx("st-nav-ico")}>
                      <x.icon />
                    </span>
                  )}
                  <span className={cx("st-nav-label")}>{x.label}</span>
                  <span className={cx("st-caret")}>›</span>
                </button>
                {open && x.children.map((c) => item(c, true))}
              </div>
            );
          })}
        </div>
      </nav>
      <div ref={scrimRef} className={cx("st-swipe-scrim")} aria-hidden="true" />
      <div ref={bodyRef} className={cx("st-body")}>
        <div className={cx(`st-page${cur.wide ? " wide" : ""}`)}>
          <h2 className={cx("st-head")}>
            <button
              type="button"
              className={cx("chat-back")}
              aria-label="返回"
              onClick={() => setOpened(false)}
            >
              <ChevronLeftIcon size={20} />
            </button>
            <span className={cx("st-head-title")}>{cur.label}</span>
          </h2>
          {cur.render?.()}
        </div>
      </div>
    </main>
  );
}
