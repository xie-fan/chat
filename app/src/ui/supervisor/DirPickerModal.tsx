import { bindStyles } from "../../styles/cx";
import styles from "./supervisor.module.css";
import { useCallback, useEffect, useId, useMemo, useState } from "react";
import { createHostControl } from "../../hostBridge";
import type { AcpDirListing, LocalProject } from "../../types";
import { ChevronLeftIcon, FolderIcon, RefreshIcon, XIcon } from "../icons";
import { LIGHT_DISMISS_PROPS, useLightDismissDialog } from "../useLightDismissDialog";

const cx = bindStyles(styles);

export interface DirPickerModalProps {
  title?: string;
  initialPath?: string;
  hostId?: string;
  isLocal?: boolean;
  favorites?: LocalProject[];
  onSelect: (path: string) => void;
  onClose: () => void;
}

/** 目录选择器（本机走 Tauri IPC，远端在线宿主走 Live RPC） */
export default function DirPickerModal({
  title = "选择目录",
  initialPath = "",
  hostId = "",
  isLocal = true,
  favorites = [],
  onSelect,
  onClose,
}: DirPickerModalProps) {
  const titleId = useId();
  const dialogRef = useLightDismissDialog(onClose);
  const hostControl = useMemo(
    () => createHostControl({ hostId, isLocal }),
    [hostId, isLocal],
  );
  const [listing, setListing] = useState<AcpDirListing | null>(null);
  const [pathInput, setPathInput] = useState(initialPath);
  const [loading, setLoading] = useState(true);
  const [err, setErr] = useState("");

  const load = useCallback(async (target: string) => {
    setLoading(true);
    setErr("");
    try {
      const res = await hostControl.listDir(target);
      setListing(res);
      setPathInput(res.path || target);
    } catch (e) {
      // 初始路径不存在时自动回退到根目录
      if (target) {
        try {
          const root = await hostControl.listDir("");
          setListing(root);
          setPathInput(root.path || "");
          setErr(`无法打开「${target}」，已回退到根目录`);
          return;
        } catch {}
      }
      setErr(e instanceof Error ? e.message : "读取宿主目录失败");
    } finally {
      setLoading(false);
    }
  }, [hostControl]);

  useEffect(() => {
    void load(initialPath.trim());
  }, [initialPath, load]);

  const closeDialog = () => {
    const el = dialogRef.current;
    if (el && typeof el.close === "function" && el.open) el.close();
    else onClose();
  };

  const confirmPath = (chosen: string) => {
    const p = chosen.trim();
    if (!p) return;
    onSelect(p);
    closeDialog();
  };

  const currentPath = (listing?.path || pathInput || "").trim();

  return (
    <dialog
      ref={dialogRef}
      {...LIGHT_DISMISS_PROPS}
      className={cx("sup-modal-dialog sup-dir-dialog")}
      aria-labelledby={titleId}
      data-testid="dir-picker-modal"
    >
      <div className={cx("sup-modal-panel")}>
        <header className={cx("sup-drawer-head")}>
          <div className={cx("row")} style={{ gap: 8, minWidth: 0 }}>
            <FolderIcon size={16} />
            <h2 id={titleId} className={cx("sup-drawer-title")}>
              {title}
            </h2>
          </div>
          <div className={cx("row")} style={{ gap: 4 }}>
            <button
              type="button"
              className={cx("icon-btn")}
              title="刷新目录"
              aria-label="刷新目录"
              disabled={loading}
              onClick={() => void load(currentPath)}
            >
              <RefreshIcon size={14} />
            </button>
            <button
              type="button"
              className={cx("icon-btn")}
              title="关闭"
              aria-label="关闭"
              onClick={closeDialog}
            >
              <XIcon size={16} />
            </button>
          </div>
        </header>

        <div className={cx("sup-dir-toolbar")}>
          <button
            type="button"
            className={cx("btn-ghost sup-mini-btn")}
            disabled={loading || listing?.parent == null}
            title="返回上级目录"
            onClick={() => listing?.parent != null && void load(listing.parent)}
          >
            <ChevronLeftIcon size={13} /> 上级
          </button>
          <form
            className={cx("row grow")}
            style={{ gap: 6, minWidth: 0 }}
            onSubmit={(e) => {
              e.preventDefault();
              void load(pathInput.trim());
            }}
          >
            <input
              aria-label="当前目录路径"
              className={cx("sup-mono")}
              style={{ flex: 1, minWidth: 0 }}
              value={pathInput}
              onChange={(e) => setPathInput(e.target.value)}
              placeholder="输入绝对路径回车跳转…"
            />
            <button type="submit" className={cx("btn-ghost sup-mini-btn")} disabled={loading}>
              跳转
            </button>
          </form>
        </div>

        {((listing?.roots?.length ?? 0) > 0 || favorites.length > 0) && (
          <div className={cx("sup-dir-chips")}>
            {listing?.roots?.map((r) => (
              <button
                key={`root-${r}`}
                type="button"
                className={cx(`sup-pill-filter${currentPath === r ? " on" : ""}`)}
                onClick={() => void load(r)}
              >
                {r}
              </button>
            ))}
            {favorites.map((p) => (
              <button
                key={`fav-${p.id}`}
                type="button"
                className={cx(`sup-pill-filter${currentPath === p.path ? " on" : ""}`)}
                title={p.path}
                onClick={() => void load(p.path)}
              >
                ★ {p.name}
              </button>
            ))}
          </div>
        )}

        {err && (
          <div style={{ padding: "8px 16px 0" }}>
            <div className={cx("sup-notice-err row between")} role="alert" style={{ gap: 8 }}>
              <span>{err}</span>
              <button
                type="button"
                className={cx("btn-ghost sup-mini-btn")}
                onClick={() => void load(currentPath)}
              >
                重试
              </button>
            </div>
          </div>
        )}

        <div className={cx("sup-modal-body sup-dir-body")}>
          {loading && !listing ? (
            <div className={cx("muted sup-empty-pad")}>正在读取本机目录…</div>
          ) : !listing || listing.entries.length === 0 ? (
            <div className={cx("muted sup-empty-pad")}>此目录下没有子文件夹</div>
          ) : (
            <ul className={cx("sup-dir-list")} role="list">
              {listing.entries.map((entry) => (
                <li key={entry.path} className={cx("sup-dir-row")}>
                  <button
                    type="button"
                    className={cx("sup-dir-item")}
                    onClick={() => void load(entry.path)}
                    onDoubleClick={() => confirmPath(entry.path)}
                    title={entry.path}
                  >
                    <FolderIcon size={14} />
                    <span className={cx("sup-dir-name")}>{entry.name}</span>
                  </button>
                  <button
                    type="button"
                    className={cx("btn-ghost sup-mini-btn")}
                    onClick={() => confirmPath(entry.path)}
                  >
                    选择
                  </button>
                </li>
              ))}
            </ul>
          )}
        </div>

        <footer className={cx("sup-modal-footer")}>
          <span className={cx("muted sup-mono sup-cwd-text")} title={currentPath || "未选择"}>
            {currentPath || "请选择目录"}
          </span>
          <div className={cx("row")} style={{ gap: 8, flexShrink: 0 }}>
            <button type="button" className={cx("btn-ghost")} onClick={closeDialog}>
              取消
            </button>
            <button
              type="button"
              className={cx("btn-primary")}
              disabled={!currentPath}
              data-testid="dir-picker-confirm"
              onClick={() => confirmPath(currentPath)}
            >
              选择此目录
            </button>
          </div>
        </footer>
      </div>
    </dialog>
  );
}
