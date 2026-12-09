import { useEffect, useRef, useState } from "react";
import { files } from "../../api";
import type { AttachmentView } from "../../types";
import {
  getPendingLocalPreviewUrl,
  isLocalAttachmentId,
  loadPendingLocalBlob,
} from "../../ws";
import { useAttachmentAccess } from "./attachmentAccess";
import { audioBubbleWidth, formatVoiceDuration } from "./voice";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

/**
 * 同一时间只播放一条语音；播放器独立于虚拟列表行生命周期，
 * 同一会话内滚出视口时继续播放并保留进度，切会话或登出时停止。
 */
let activeAudio: HTMLAudioElement | null = null;
let activeId: string | null = null;
let activeOwner: object | null = null;
let activeCleanup: (() => void) | null = null;
let playSeq = 0;
const savedTime = new Map<string, number>();
const listeners = new Map<string, Set<() => void>>();

function notify(id: string | null) {
  if (!id) return;
  const set = listeners.get(id);
  if (!set) return;
  for (const fn of set) fn();
}

function subscribe(id: string, fn: () => void): () => void {
  let set = listeners.get(id);
  if (!set) {
    set = new Set();
    listeners.set(id, set);
  }
  set.add(fn);
  return () => {
    set!.delete(fn);
    if (set!.size === 0) listeners.delete(id);
  };
}

function detachActive(preserveTime: boolean) {
  const prevId = activeId;
  const prevAudio = activeAudio;
  const prevCleanup = activeCleanup;
  activeAudio = null;
  activeId = null;
  activeOwner = null;
  activeCleanup = null;
  prevCleanup?.();
  if (prevAudio) {
    if (preserveTime && prevId && prevAudio.currentTime > 0 && !prevAudio.ended) {
      savedTime.set(prevId, prevAudio.currentTime);
    }
    try {
      prevAudio.pause();
    } catch {}
  }
  notify(prevId);
}

/** 停止当前正在播放的语音并清空进度缓存（切会话 / 登出 / 切账号时调用）。 */
export function stopActiveAudio() {
  playSeq++;
  savedTime.clear();
  detachActive(false);
}

if (typeof window !== "undefined") {
  window.addEventListener("chat:logout", stopActiveAudio);
  window.addEventListener("chat:switch-account", stopActiveAudio);
}

function readPlaybackState(attId: string, durationMs: number): { playing: boolean; progress: number } {
  if (activeId === attId && activeAudio) {
    const total = durationMs > 0 ? durationMs / 1000 : activeAudio.duration;
    const progress = total > 0 && Number.isFinite(total) ? activeAudio.currentTime / total : 0;
    return { playing: !activeAudio.paused && !activeAudio.ended, progress };
  }
  const time = savedTime.get(attId) ?? 0;
  const total = durationMs > 0 ? durationMs / 1000 : 0;
  return { playing: false, progress: total > 0 ? time / total : 0 };
}

function createAudioElement(): HTMLAudioElement {
  if (typeof Audio !== "undefined") return new Audio();
  return document.createElement("audio");
}

export default function AudioBubble({
  att,
  recalledUrl,
  persistOnUnmount = false,
  interactive = true,
}: {
  att: AttachmentView;
  recalledUrl?: string;
  persistOnUnmount?: boolean;
  interactive?: boolean;
}) {
  const acquiring = useRef(false);
  const mounted = useRef(true);
  const instanceToken = useRef({});
  const pendingSeqRef = useRef<number | null>(null);
  const access = useAttachmentAccess(att.recalled ? undefined : att.id);
  const duration = att.duration_ms ?? 0;
  const [state, setState] = useState(() => readPlaybackState(att.id, duration));
  const [error, setError] = useState(false);

  useEffect(() => {
    mounted.current = true;
    const sync = () => setState(readPlaybackState(att.id, duration));
    sync();
    const unsub = subscribe(att.id, sync);
    return () => {
      mounted.current = false;
      unsub();
      if (!persistOnUnmount) {
        if (pendingSeqRef.current !== null && pendingSeqRef.current === playSeq) {
          playSeq++;
        }
        pendingSeqRef.current = null;
        if (activeId === att.id && activeOwner === instanceToken.current) {
          detachActive(false);
        }
      }
    };
  }, [att.id, duration, persistOnUnmount]);

  const toggle = async () => {
    if (acquiring.current) return;
    if (activeId === att.id && activeAudio && !activeAudio.paused) {
      activeAudio.pause();
      return;
    }
    const seq = ++playSeq;
    pendingSeqRef.current = seq;
    const cached = access && access.expiresAt > Date.now() ? access.url : undefined;
    acquiring.current = true;
    setError(false);
    try {
      // 通常已有预取的票据，可在点击事件内直接调用 play。停留过久则临时续签。
      let url = att.recalled ? recalledUrl : cached;
      if (!att.recalled && !url) {
        if (isLocalAttachmentId(att.id)) {
          const blob = await loadPendingLocalBlob(att.id);
          url = blob ? getPendingLocalPreviewUrl(att.id) : undefined;
        } else {
          url = (await files.access(att.id)).url;
        }
      }
      if (!url || seq !== playSeq || (!persistOnUnmount && !mounted.current)) return;

      let el: HTMLAudioElement;
      if (activeId === att.id && activeAudio) {
        el = activeAudio;
        activeOwner = instanceToken.current;
        if (el.src !== url) {
          const time = el.currentTime || savedTime.get(att.id) || 0;
          el.src = url;
          if (time > 0) el.currentTime = time;
        }
      } else {
        detachActive(true);
        el = createAudioElement();
        el.preload = "none";
        el.src = url;
        const resumeTime = savedTime.get(att.id) ?? 0;
        if (resumeTime > 0) el.currentTime = resumeTime;

        const id = att.id;
        const onTime = () => {
          if (activeAudio !== el) return;
          if (el.currentTime > 0 && !el.ended) savedTime.set(id, el.currentTime);
          notify(id);
        };
        const onPlay = () => {
          if (activeAudio === el) notify(id);
        };
        const onPause = () => {
          if (activeAudio !== el) return;
          if (el.currentTime > 0 && !el.ended) savedTime.set(id, el.currentTime);
          notify(id);
        };
        const onEnd = () => {
          if (activeAudio !== el) return;
          savedTime.delete(id);
          detachActive(false);
        };
        el.addEventListener("timeupdate", onTime);
        el.addEventListener("play", onPlay);
        el.addEventListener("pause", onPause);
        el.addEventListener("ended", onEnd);
        activeAudio = el;
        activeId = id;
        activeOwner = instanceToken.current;
        activeCleanup = () => {
          el.removeEventListener("timeupdate", onTime);
          el.removeEventListener("play", onPlay);
          el.removeEventListener("pause", onPause);
          el.removeEventListener("ended", onEnd);
        };
      }

      await el.play();
      notify(att.id);
    } catch {
      if (activeId === att.id && activeAudio) {
        notify(att.id);
      }
      if (mounted.current) {
        setError(true);
      }
    } finally {
      if (pendingSeqRef.current === seq) pendingSeqRef.current = null;
      acquiring.current = false;
    }
  };

  return (
    <div className={cx("voice-bubble")} style={{ width: audioBubbleWidth(duration) }} data-voice="1">
      {interactive ? (
        <button
          type="button"
          className={cx("voice-play")}
          aria-label={state.playing ? "暂停语音" : "播放语音"}
          title={error ? "语音暂时无法播放，请重试" : undefined}
          onClick={() => void toggle()}
        >
          {state.playing ? "暂停" : "播放"}
        </button>
      ) : (
        <span className={cx("voice-play")}>语音</span>
      )}
      <span className={cx("voice-track")} aria-hidden>
        <i style={{ width: `${Math.min(100, state.progress * 100)}%` }} />
      </span>
      <span className={cx("voice-dur")}>{formatVoiceDuration(duration, "bubble")}</span>
    </div>
  );
}
