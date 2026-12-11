import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { BACK_PRIORITY, pushBackLayer } from "./chat/backStack";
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
  /** 表格类内容用宽版 */
  wide?: boolean;
  /** 有 children 的是分组（可折叠的一级菜单），本身没有内容 */
  render?: () => ReactNode;
  children?: SettingsSection[];
};

const leaves = (xs: SettingsSection[]): SettingsSection[] =>
  xs.flatMap((x) => (x.children ? leaves(x.children) : [x]));

/** 微信设置式布局：左边分类（可两级）、右边当前分类的内容。窄屏先只列分类，点进去再看内容，左上角返回。 */
export default function SettingsShell({ sections }: { sections: SettingsSection[] }) {
  const all = leaves(sections);
  const [id, setId] = useState(all[0].id);
  // 只影响窄屏：true = 正在看某个分类的内容
  const [opened, setOpened] = useState(false);
  // 折叠起来的分组；默认全部展开
  const [folded, setFolded] = useState<Set<string>>(new Set());
  const cur = all.find((x) => x.id === id) ?? all[0];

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
      className={cx(`st-nav-item${sub ? " sub" : ""}${x.id === cur.id ? " on" : ""}`)}
      onClick={() => {
        setId(x.id);
        setOpened(true);
      }}
    >
      {x.icon && <x.icon />}
      {x.label}
    </button>
  );

  return (
    <main className={cx(`st-shell${opened ? " opened" : ""}`)}>
      <nav ref={navRef} className={cx("st-nav")}>
        {sections.map((x) => {
          if (!x.children) return item(x, false);
          const open = !folded.has(x.id);
          return (
            <div key={x.id} className={cx("st-nav-group")}>
              <button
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
                {x.icon && <x.icon />}
                {x.label}
                <span className={cx("st-caret")}>›</span>
              </button>
              {open && x.children.map((c) => item(c, true))}
            </div>
          );
        })}
      </nav>
      <div ref={scrimRef} className={cx("st-swipe-scrim")} aria-hidden="true" />
      <div ref={bodyRef} className={cx("st-body")}>
        <div className={cx(`st-page${cur.wide ? " wide" : ""}`)}>
          <h2 className={cx("st-head")}>
            <button className={cx("chat-back")} aria-label="返回" onClick={() => setOpened(false)}>
              ‹
            </button>
            {cur.label}
          </h2>
          {cur.render?.()}
        </div>
      </div>
    </main>
  );
}
