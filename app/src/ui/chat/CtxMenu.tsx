import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { menuPos } from "./menuPos";
import { escClose } from "./msgMenu";

const FOCUSABLE_SEL = 'button:not(:disabled), [tabindex]:not([tabindex="-1"])';

/**
 * 右键菜单容器：遮罩 + 浮层。先按点击点渲染，useLayoutEffect 里量出真实尺寸后
 * 用 menuPos 翻转/夹紧到视口内（绘制前完成，不闪）。菜单内容变化（如错误条出现）
 * 会重测量并重夹紧。菜单体拦截 click：只让遮罩响应点外关闭，
 * 否则菜单内任何点击（含禁用项/错误条）都会冒泡到遮罩把菜单关掉。
 */
export default function CtxMenu(props: {
  x: number;
  y: number;
  onClose: () => void;
  children: React.ReactNode;
}) {
  const ref = useRef<HTMLDivElement>(null);
  const restoringFocusRef = useRef(false);
  const [pos, setPos] = useState({ x: props.x, y: props.y });
  // 打开菜单时将焦点移入首个可聚焦菜单项，关闭时若焦点仍在菜单内/回落到 body 则还原
  useEffect(() => {
    const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const menu = ref.current;
    const first = menu?.querySelector<HTMLElement>(FOCUSABLE_SEL);
    first?.focus();
    return () => {
      if (
        prev &&
        prev.isConnected &&
        (document.activeElement === document.body ||
          document.activeElement === null ||
          menu?.contains(document.activeElement))
      ) {
        restoringFocusRef.current = true;
        try {
          prev.focus();
          if (document.activeElement !== prev) {
            prev
              .closest(".interactive-row")
              ?.querySelector<HTMLElement>(".interactive-row-trigger")
              ?.focus();
          }
        } finally {
          restoringFocusRef.current = false;
        }
      }
    };
  }, []);
  // Esc / Tab 越界关闭（MM2 fix3）：捕获阶段拦下 Escape——事件不再下沉到 textarea，
  // composer 的 Esc 处理（取消回复/编辑等）不会连发；Tab/Shift+Tab 离开菜单时同步收起，
  // 避免焦点落到遮罩后的控件上。菜单开着才挂。
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (escClose(e, props.onClose)) return;
      if (e.key === "Tab") {
        const menu = ref.current;
        if (!menu) return;
        const items = Array.from(menu.querySelectorAll<HTMLElement>(FOCUSABLE_SEL));
        if (items.length === 0) {
          e.preventDefault();
          props.onClose();
          return;
        }
        const first = items[0];
        const last = items[items.length - 1];
        const cur = document.activeElement;
        if (
          (e.shiftKey && (cur === first || !menu.contains(cur))) ||
          (!e.shiftKey && (cur === last || !menu.contains(cur)))
        ) {
          e.preventDefault();
          props.onClose();
        }
      }
    };
    document.addEventListener("keydown", onKey, true);
    return () => document.removeEventListener("keydown", onKey, true);
  }, [props.onClose]);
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
  return (
    <div
      className="ctx-mask"
      onClick={props.onClose}
      onContextMenu={(e) => e.preventDefault()}
    >
      <div
        className="ctx-menu"
        ref={ref}
        style={{ left: pos.x, top: pos.y }}
        onClick={(e) => e.stopPropagation()}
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
