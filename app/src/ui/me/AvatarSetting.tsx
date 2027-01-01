import { bindStyles } from "../../styles/cx";
import styles from "./MePanel.module.css";
import { useEffect, useRef, useState } from "react";
import { ApiError, auth, session } from "../../api";
import { cropAvatarFile } from "../../avatar";
import { setState, useAppStore } from "../../store";
import Avatar from "../Avatar";

const cx = bindStyles(styles);

export interface AvatarUploaderProps {
  userId?: string | null;
  name?: string | null;
  avatarVersion?: number;
  hasAvatar?: boolean;
  disabled?: boolean;
  disabledHint?: string;
  changeLabel?: string;
  onUpload: (blob: Blob) => Promise<void>;
  onRemove: () => Promise<void>;
}

/** 共用头像上传/裁剪/预览/移除控件（本人资料与个人 Agent 复用）。 */
export function AvatarUploader({
  userId,
  name,
  avatarVersion,
  hasAvatar,
  disabled = false,
  disabledHint,
  changeLabel,
  onUpload,
  onRemove,
}: AvatarUploaderProps) {
  const inputRef = useRef<HTMLInputElement>(null);
  const mountedRef = useRef(true);
  const [preview, setPreview] = useState<string | null>(null);
  const [blob, setBlob] = useState<Blob | null>(null);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState("");

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    return () => {
      if (preview) URL.revokeObjectURL(preview);
    };
  }, [preview]);

  // 切换目标账号时清掉残留预览和错误。
  useEffect(() => {
    setPreview(null);
    setBlob(null);
    setErr("");
    if (inputRef.current) inputRef.current.value = "";
  }, [userId]);

  const clearPreview = () => {
    setPreview(null);
    setBlob(null);
    if (inputRef.current) inputRef.current.value = "";
  };

  const onPick = async (file: File | undefined) => {
    if (!file || busy || disabled) return;
    const gen = session();
    setErr("");
    setBusy(true);
    try {
      const next = await cropAvatarFile(file);
      if (!mountedRef.current || gen !== session()) return;
      setBlob(next);
      setPreview(URL.createObjectURL(next));
    } catch (e) {
      if (!mountedRef.current || gen !== session()) return;
      setErr(e instanceof Error ? e.message : "无法处理这张图片");
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const useIt = async () => {
    if (!blob || busy || disabled) return;
    const gen = session();
    setBusy(true);
    setErr("");
    try {
      await onUpload(blob);
      if (!mountedRef.current || gen !== session()) return;
      clearPreview();
    } catch (e) {
      if (!mountedRef.current || gen !== session()) return;
      if (e instanceof ApiError && e.status === 409) {
        setErr("头像已在其他设备更新，请重试");
      } else {
        setErr(e instanceof Error ? e.message : "上传失败");
      }
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const remove = async () => {
    if (busy || disabled) return;
    const gen = session();
    setBusy(true);
    setErr("");
    try {
      await onRemove();
      if (!mountedRef.current || gen !== session()) return;
      clearPreview();
    } catch (e) {
      if (!mountedRef.current || gen !== session()) return;
      setErr(e instanceof Error ? e.message : "移除失败");
    } finally {
      if (mountedRef.current) setBusy(false);
    }
  };

  const controlsDisabled = busy || disabled;

  return (
    <div className={cx("avatar-setting")}>
      <button
        type="button"
        className={cx("avatar-pick")}
        title={disabledHint || "更换头像"}
        aria-label={changeLabel || "更换头像"}
        disabled={controlsDisabled}
        onClick={() => inputRef.current?.click()}
      >
        {preview ? (
          <img className={cx("avatar lg avatar-preview")} src={preview} alt="" />
        ) : (
          <Avatar
            userId={userId}
            name={name}
            avatarVersion={avatarVersion}
            hasAvatar={hasAvatar}
            size="lg"
          />
        )}
      </button>
      <input
        ref={inputRef}
        type="file"
        accept="image/png,image/jpeg,image/webp"
        hidden
        onChange={(e) => void onPick(e.target.files?.[0])}
      />
      <div className={cx("avatar-actions")}>
        {preview ? (
          <>
            <button type="button" className={cx("primary")} disabled={controlsDisabled} onClick={() => void useIt()}>
              {busy ? "上传中…" : "使用这张"}
            </button>
            <button type="button" disabled={busy} onClick={clearPreview}>
              取消
            </button>
          </>
        ) : (
          <>
            {changeLabel && (
              <button
                type="button"
                disabled={controlsDisabled}
                onClick={() => inputRef.current?.click()}
              >
                {changeLabel}
              </button>
            )}
            {hasAvatar && (
              <button
                type="button"
                className={cx("danger")}
                disabled={controlsDisabled}
                onClick={() => void remove()}
              >
                {busy ? "处理中…" : "移除头像"}
              </button>
            )}
          </>
        )}
        {disabledHint && disabled && <div className={cx("muted")}>{disabledHint}</div>}
        {err && <div className={cx("auth-err")} role="alert">{err}</div>}
      </div>
    </div>
  );
}

/** 「我」页头像：点击选图 → 预览 → 确认上传，或移除。 */
export default function AvatarSetting() {
  const me = useAppStore((s) => s.me);
  return (
    <AvatarUploader
      userId={me?.id}
      name={me?.display_name}
      avatarVersion={me?.avatar_version}
      hasAvatar={me?.has_avatar}
      onUpload={async (blob) => {
        const updated = await auth.uploadAvatar(blob);
        setState({ me: updated });
      }}
      onRemove={async () => {
        const updated = await auth.removeAvatar();
        setState({ me: updated });
      }}
    />
  );
}
