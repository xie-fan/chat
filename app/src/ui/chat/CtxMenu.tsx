import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { hasOpenModalDialog } from "../useLightDismissDialog";
import { pushBackLayer } from "./backStack";
import { menuPos } from "./menuPos";
import { escClose } from "./msgMenu";

function getEnabledMenuItems(menuEl: HTMLElement): HTMLElement[] {
  return Array.from(menuEl.querySelectorAll<HTMLElement>('[role="menuitem"]')).filter(
    (el) => !el.hasAttribute("disabled") && el.getAttribute("aria-disabled") !== "true",
  );
}

function syncRovingTabIndex(menuEl: HTMLElement, activeEl: HTMLElement | null) {
  const all = menuEl.querySelectorAll<HTMLElement>('[role="menuitem"]');
  for (const el of all) {
    el.tabIndex = el === activeEl ? 0 : -1;
  }
}

/**
 * 右键菜单容器：遮罩 + 浮层。先按点击点渲染，useLayoutEffect 里量出真实尺寸后
 * 用 menuPos 翻转/夹紧到视口内（绘制前完成，不闪）。菜单内容变化（如错误条出现）
 * 会重测量并重夹紧。菜单体拦截 click：只让遮罩响应点外关闭，
 * 否则菜单内任何点击（含禁用项/错误条）都会冒泡到遮罩把菜单关掉。
 *
 * 无障碍支持（WCAG 2.1.1 / 2.4.3 / 4.1.2）：
 * - 暴露 `role="menu"`，打开时将焦点移至首个可用 `menuitem`
 * - 维护 roving `tabIndex`，支持 `ArrowDown` / `ArrowUp` / `Home` / `End` 导航
 * - 保留 `escClose` 捕获阶段 `Escape` 关闭，关闭/卸载时安全归还焦点至触发元素
 */
export default function CtxMenu(props: {
  x: number;
  y: number;
  onClose: () => void;
  label: string;
  children: React.ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const [pos, setPos] = useState({ x: props.x, y: props.y });
  const skipRestoreFocusRef = useRef(false);
  const restoringFocusRef = useRef(false);

  const prevFocusRef = useRef<HTMLElement | null | undefined>(undefined);
  if (prevFocusRef.current === undefined && typeof document !== "undefined") {
    const active = document.activeElement;
    prevFocusRef.current = active instanceof HTMLElement ? active : null;
  }

  const restoreTriggerFocus = (menuEl: HTMLDivElement | null) => {
    const prev = prevFocusRef.current;
    if (!prev || !prev.isConnected || menuEl?.contains(prev)) return false;
    restoringFocusRef.current = true;
    try {
      prev.focus();
      if (document.activeElement !== prev) {
        prev
          .closest(".interactive-row")
          ?.querySelector<HTMLElement>(".interactive-row-trigger")
          ?.focus();
      }
      return true;
    } catch {
      return false;
    } finally {
      restoringFocusRef.current = false;
    }
  };

  // 打开时初始化 roving tabIndex 并将焦点移至首个可用菜单项；关闭/卸载时归还焦点
  useEffect(() => {
    const menuEl = ref.current;
    if (menuEl) {
      const items = getEnabledMenuItems(menuEl);
      if (items.length > 0) {
        syncRovingTabIndex(menuEl, items[0]);
        items[0].focus();
      } else {
        menuEl.focus();
      }
    }
    return () => {
      if (skipRestoreFocusRef.current) return;
      const active = document.activeElement;
      const focusInMenuOrLost =
        active === null || active === document.body || Boolean(menuEl?.contains(active));
      if (focusInMenuOrLost && !hasOpenModalDialog()) {
        restoreTriggerFocus(menuEl);
      }
    };
  }, []);

  // Esc 关闭（MM2 fix3）：捕获阶段拦下 Escape——事件不再下沉到 textarea，
  // composer 的 Esc 处理（取消回复/编辑等）不会连发。菜单开着才挂。
  const onCloseRef = useRef(props.onClose);
  onCloseRef.current = props.onClose;
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => escClose(e, props.onClose);
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [props.onClose]);

  useEffect(() => pushBackLayer(() => onCloseRef.current()), []);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const r = el.getBoundingClientRect();
    const p = menuPos(
      props.x,
      props.y,
      r.width,
      r.height,
      window.innerWidth,
      window.innerHeight,
    );
    setPos((cur) => (cur.x === p.x && cur.y === p.y ? cur : p));
  });

  const handleMenuKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const menuEl = ref.current;
    if (e.key === "Tab") {
      // Tab / Shift+Tab 离开菜单时：先把菜单项移出 Tab 顺序并将焦点同步放回触发按钮，
      // 再由浏览器以触发按钮为起点执行默认 Tab 顺序移动，同时关闭菜单且卸载时不拉回。
      skipRestoreFocusRef.current = true;
      if (menuEl) syncRovingTabIndex(menuEl, null);
      restoreTriggerFocus(menuEl);
      props.onClose();
      return;
    }
    if (!menuEl) return;
    const items = getEnabledMenuItems(menuEl);
    if (items.length === 0) return;

    const currentIdx = items.indexOf(document.activeElement as HTMLElement);
    let nextIdx = -1;
    if (e.key === "ArrowDown") {
      nextIdx = currentIdx < 0 ? 0 : (currentIdx + 1) % items.length;
    } else if (e.key === "ArrowUp") {
      nextIdx = currentIdx < 0 ? items.length - 1 : (currentIdx - 1 + items.length) % items.length;
    } else if (e.key === "Home") {
      nextIdx = 0;
    } else if (e.key === "End") {
      nextIdx = items.length - 1;
    } else {
      return;
    }

    e.preventDefault();
    e.stopPropagation();
    const nextItem = items[nextIdx];
    syncRovingTabIndex(menuEl, nextItem);
    nextItem.focus();
  };

  const handleMenuFocus = (e: React.FocusEvent<HTMLDivElement>) => {
    const menuEl = ref.current;
    const target = e.target;
    if (
      menuEl &&
      target instanceof HTMLElement &&
      target.getAttribute("role") === "menuitem"
    ) {
      syncRovingTabIndex(menuEl, target);
    }
  };

  return (
    <div
      className="ctx-mask"
      onClick={props.onClose}
      onContextMenu={(e) => e.preventDefault()}
    >
      <div
        className="ctx-menu"
        ref={ref}
        role="menu"
        aria-label={props.label}
        tabIndex={-1}
        style={{ left: pos.x, top: pos.y }}
        onClick={(e) => e.stopPropagation()}
        onKeyDown={handleMenuKeyDown}
        onFocus={handleMenuFocus}
        onBlur={(e) => {
          if (restoringFocusRef.current) return;
          const next = e.relatedTarget;
          if (next instanceof Node && !ref.current?.contains(next)) {
            props.onClose();
          }
        }}
      >
        {props.children}
      </div>
    </div>
  );
}
