import { useEffect, useState } from "react";
import { files, session, type AttachmentAccess } from "../../api";
import { useAppSelector } from "../../store";
import {
  getPendingLocalPreviewUrl,
  isLocalAttachmentId,
  loadPendingLocalBlob,
} from "../../ws";

export function useAttachmentAccess(id: string | undefined, thumb = false): AttachmentAccess | undefined {
  const generation = session();
  const wsReady = useAppSelector((s) => s.wsReady);
  const isLocal = isLocalAttachmentId(id);
  const syncLocalUrl = isLocal ? getPendingLocalPreviewUrl(id) : undefined;
  const key = id ? `${generation}:${id}:${thumb}` : undefined;
  const [ready, setReady] = useState<{ key: string; access: AttachmentAccess }>();
  const hasReady = ready?.key === key;

  useEffect(() => {
    if (!id || !key || hasReady) return;
    if (isLocal) {
      if (syncLocalUrl) return;
      let current = true;
      void loadPendingLocalBlob(id).then((blob) => {
        if (!current || !blob) return;
        const url = getPendingLocalPreviewUrl(id);
        if (url) {
          setReady({ key, access: { url, expiresAt: Number.MAX_SAFE_INTEGER } });
        }
      });
      return () => { current = false; };
    }
    let current = true;
    void files.access(id, { thumb }).then((access) => {
      if (current) setReady({ key, access });
    }).catch(() => {});
    return () => { current = false; };
  }, [hasReady, id, isLocal, key, syncLocalUrl, thumb, wsReady]);

  if (isLocal && syncLocalUrl) {
    return { url: syncLocalUrl, expiresAt: Number.MAX_SAFE_INTEGER };
  }
  return hasReady ? ready?.access : undefined;
}
