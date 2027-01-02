import { useEffect, useRef, useState } from "react";
import { files, session } from "../../api";
import type { SentAiReplyRef } from "../../drafts";
import { holdWebview } from "../../nativeCore";
import type { AttachmentView, MessageView } from "../../types";
import { sendChat } from "../../ws";
import { MicIcon } from "../icons";
import {
  MIC_DENIED,
  MIC_UNAVAILABLE,
  VOICE_MAX_MS,
  VOICE_TOO_SHORT,
  canRecord,
  formatVoiceDuration,
  pickRecorderMime,
  voiceTooShort,
} from "./voice";
import { bindStyles } from "../../styles/cx";
import styles from "./ChatView.module.css";

const cx = bindStyles(styles);

interface Props {
  convId: string;
  disabled?: boolean;
  replyTo?: MessageView | null;
  captureReplyRef?: (convId: string, replyMsg: MessageView) => SentAiReplyRef | undefined;
  onSent?: (sentConvId: string, sentReply?: MessageView, sentReplyRef?: SentAiReplyRef) => void;
  onError: (msg: string) => void;
}

/**
 * 输入框麦克风：点一下开始，录音条里取消或发送。
 * 时长用计时，不从文件读（Chrome 的 webm 没有时长元数据）。
 * 结束 / 取消 / 切会话 / 卸载都释放麦克风；发送时按当前回复目标携带 reply_to_id。
 */
export default function VoiceRecorder({
  convId,
  disabled,
  replyTo,
  captureReplyRef,
  onSent,
  onError,
}: Props) {
  const supported = canRecord();
  const [starting, setStarting] = useState(false);
  const [recording, setRecording] = useState(false);
  const [uploading, setUploading] = useState(false);
  useEffect(() => { if (recording || uploading) return holdWebview(); }, [recording, uploading]);
  const [elapsed, setElapsed] = useState(0);
  const startingRef = useRef(false);
  const startEpochRef = useRef(0);
  const recRef = useRef<MediaRecorder | null>(null);
  const streamRef = useRef<MediaStream | null>(null);
  const chunks = useRef<Blob[]>([]);
  const startedAt = useRef(0);
  const timer = useRef<ReturnType<typeof setInterval> | null>(null);
  const convAtStart = useRef(convId);
  const convNow = useRef(convId);
  const prevConvEffectRef = useRef(convId);
  const replyToRef = useRef<MessageView | null | undefined>(replyTo);
  const pendingReplyRef = useRef<MessageView | undefined>(undefined);
  const captureReplyRefRef = useRef(captureReplyRef);
  const pendingReplySelectionRef = useRef<SentAiReplyRef | undefined>(undefined);
  const onSentRef = useRef(onSent);
  const alive = useRef(true);
  const stopReason = useRef<"send" | "cancel" | "drop">("drop");
  const stopHandled = useRef(false);
  convNow.current = convId;
  replyToRef.current = replyTo;
  captureReplyRefRef.current = captureReplyRef;
  onSentRef.current = onSent;

  const releaseTracks = () => {
    streamRef.current?.getTracks().forEach((t) => t.stop());
    streamRef.current = null;
  };

  const clearTimer = () => {
    if (timer.current) {
      clearInterval(timer.current);
      timer.current = null;
    }
  };

  const stop = (reason: "send" | "cancel" | "drop") => {
    ++startEpochRef.current;
    if (startingRef.current) {
      startingRef.current = false;
      if (alive.current) setStarting(false);
    }
    if (stopHandled.current && !recRef.current) {
      pendingReplyRef.current = undefined;
      pendingReplySelectionRef.current = undefined;
      return;
    }
    stopReason.current = reason;
    if (reason === "send") {
      const target = convAtStart.current;
      const curReply = replyToRef.current;
      const capturedReply =
        curReply && curReply.conversation_id === target ? curReply : undefined;
      pendingReplyRef.current = capturedReply;
      pendingReplySelectionRef.current = capturedReply
        ? captureReplyRefRef.current?.(target, capturedReply)
        : undefined;
    } else {
      pendingReplyRef.current = undefined;
      pendingReplySelectionRef.current = undefined;
    }
    clearTimer();
    const rec = recRef.current;
    if (rec && rec.state === "recording") {
      stopHandled.current = true;
      try {
        rec.requestData();
      } catch {
        /* 部分实现在 stop 前不允许再 requestData */
      }
      rec.stop();
    } else if (rec && rec.state !== "inactive") {
      stopHandled.current = true;
      rec.stop();
    } else {
      pendingReplyRef.current = undefined;
      pendingReplySelectionRef.current = undefined;
      releaseTracks();
    }
    if (alive.current) {
      setRecording(false);
      setElapsed(0);
    }
  };

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      ++startEpochRef.current;
      stop("drop");
    };
    // 只在卸载时释放。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (prevConvEffectRef.current !== convId) {
      prevConvEffectRef.current = convId;
      ++startEpochRef.current;
      if (alive.current && startingRef.current) {
        startingRef.current = false;
        setStarting(false);
      }
      if (recRef.current && convId !== convAtStart.current) stop("drop");
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [convId]);

  const start = async () => {
    if (
      !supported ||
      disabled ||
      startingRef.current ||
      recording ||
      uploading ||
      recRef.current
    ) {
      return;
    }
    const picked = pickRecorderMime((t) =>
      typeof MediaRecorder !== "undefined" && MediaRecorder.isTypeSupported(t),
    );
    if (!picked) {
      onError(MIC_UNAVAILABLE);
      return;
    }
    startingRef.current = true;
    setStarting(true);
    const myEpoch = ++startEpochRef.current;
    const conv = convId;
    const startGen = session();
    let stream: MediaStream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    } catch {
      if (alive.current && startEpochRef.current === myEpoch) {
        startingRef.current = false;
        setStarting(false);
        if (conv === convNow.current && startGen === session()) {
          onError(MIC_DENIED);
        }
      }
      return;
    }
    // 等待授权期间切走会话、换号、停止或卸载：立刻释放，不再进入录音条。
    if (
      !alive.current ||
      conv !== convNow.current ||
      startGen !== session() ||
      startEpochRef.current !== myEpoch
    ) {
      stream.getTracks().forEach((t) => t.stop());
      if (alive.current && startEpochRef.current === myEpoch) {
        startingRef.current = false;
        setStarting(false);
      }
      return;
    }
    startingRef.current = false;
    setStarting(false);
    convAtStart.current = conv;
    streamRef.current = stream;
    chunks.current = [];
    stopHandled.current = false;
    pendingReplyRef.current = undefined;
    pendingReplySelectionRef.current = undefined;
    const rec = new MediaRecorder(stream, { mimeType: picked.mime });
    recRef.current = rec;
    rec.ondataavailable = (e) => {
      if (recRef.current === rec && e.data.size > 0) chunks.current.push(e.data);
    };
    rec.onstop = () => {
      const reason = stopReason.current;
      const ms = Date.now() - startedAt.current;
      const capturedChunks = chunks.current;
      chunks.current = [];
      const target = convAtStart.current;
      const replyAtSend = pendingReplyRef.current;
      const sentReplyRefAtSend = pendingReplySelectionRef.current;
      pendingReplyRef.current = undefined;
      pendingReplySelectionRef.current = undefined;
      if (recRef.current === rec) recRef.current = null;
      releaseTracks();
      if (!alive.current || reason !== "send" || startGen !== session()) return;
      if (voiceTooShort(ms)) {
        onError(VOICE_TOO_SHORT);
        return;
      }
      const blob = new Blob(capturedChunks, { type: picked.mime });
      const file = new File([blob], `voice-${Date.now()}.${picked.ext}`, { type: picked.mime });
      setUploading(true);
      void files
        .upload(target, file, { durationMs: ms })
        .then((att: AttachmentView) => {
          if (!alive.current || startGen !== session()) return;
          sendChat(target, "", att, replyAtSend);
          if (sentReplyRefAtSend !== undefined) {
            onSentRef.current?.(target, replyAtSend, sentReplyRefAtSend);
          } else {
            onSentRef.current?.(target, replyAtSend);
          }
        })
        .catch((e: unknown) => {
          if (alive.current && startGen === session()) {
            onError(e instanceof Error ? e.message : "语音发送失败");
          }
        })
        .finally(() => {
          if (alive.current) setUploading(false);
        });
    };
    stopReason.current = "drop";
    startedAt.current = Date.now();
    rec.start(200);
    setElapsed(0);
    setRecording(true);
    timer.current = setInterval(() => {
      const ms = Date.now() - startedAt.current;
      setElapsed(ms);
      if (ms >= VOICE_MAX_MS) stop("send");
    }, 200);
  };

  if (recording) {
    return (
      <div className={cx("voice-bar")} role="status" aria-label="正在录音" data-no-swipe-back="">
        <span className={cx("voice-dot")} aria-hidden />
        <span className={cx("voice-timer")}>{formatVoiceDuration(elapsed, "timer")}</span>
        <button type="button" className={cx("voice-cancel")} onClick={() => stop("cancel")}>
          取消
        </button>
        <button type="button" className={cx("voice-send")} aria-label="发送语音消息" onClick={() => stop("send")}>
          发送
        </button>
      </div>
    );
  }

  return (
    <button
      type="button"
      className={cx("icon-btn voice-btn")}
      title={supported ? "发送语音" : MIC_UNAVAILABLE}
      aria-label="发送语音"
      disabled={!supported || disabled || starting || uploading}
      onClick={() => void start()}
    >
      <MicIcon />
    </button>
  );
}
