import type { ReactNode } from "react";
import { bindStyles } from "../../styles/cx";
import styles from "./MePanel.module.css";

const cx = bindStyles(styles);

/** 「我」页分组卡片：里面是一条条 SetRow / .set-block */
export function SetGroup({ children }: { children: ReactNode }) {
  return <section className={cx("card set-group")}>{children}</section>;
}

type Toggle = {
  checked: boolean;
  disabled?: boolean;
  onChange: (v: boolean) => void;
};

/** 设置行：左边标题 + 说明，右边开关（toggle）或任意控件（children）。带开关时整行可点。 */
export default function SetRow(props: {
  label: ReactNode;
  desc?: ReactNode;
  toggle?: Toggle;
  stack?: boolean;
  children?: ReactNode;
}) {
  const { toggle, stack } = props;
  const body = (
    <>
      <div className={cx("set-main")}>
        <div>{props.label}</div>
        {props.desc && <div className={cx("muted")}>{props.desc}</div>}
      </div>
      {toggle && (
        <input
          type="checkbox"
          role="switch"
          className={cx("switch")}
          checked={toggle.checked}
          disabled={toggle.disabled}
          onChange={(e) => toggle.onChange(e.target.checked)}
        />
      )}
      {props.children}
    </>
  );
  return toggle ? (
    <label className={cx("set-row pick")}>{body}</label>
  ) : (
    <div className={cx(`set-row${stack ? " set-row-stack" : ""}`)}>{body}</div>
  );
}
