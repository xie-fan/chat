package runner

import (
	"cmp"
	"context"
	"fmt"
	"strings"
	"unicode/utf8"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/media"
	chattools "github.com/xie-fan/chat/agentd/internal/tools"
)

const (
	maxReplyRunes           = 4000
	maxErrorMessageRunes    = 1000
	maxErrorCodeRunes       = 64
	maxReferencedHydrations = 10

	replyTruncatedSuffix = "\n\n...(回复过长已截断，可让我分段继续输出)"
	standaloneContextAck = "已记录你发送的附件材料作为上下文，等待你的进一步指示。"
)

func buildSystemPrompt(agentInfo chatapi.ClaimAgentView, primary chatapi.ResolvedModelConfig) string {
	name := cmp.Or(strings.TrimSpace(agentInfo.DisplayName), "个人 Agent")
	var b strings.Builder
	fmt.Fprintf(&b, "你是主人的 Chat 个人 Agent（当前名称：%s），正在与主人的私聊主会话中对话。\n", name)
	b.WriteString("行为约束：\n")
	b.WriteString("1. 用清晰、简洁的纯文字（可使用基础 Markdown）直接答复主人；单条消息上限 4000 字符，内容较长时先给结论并保持精炼。\n")
	b.WriteString("2. 历史消息中仅保留文件/图片的文本说明与 attachment_id 引用，不会持久化原始图片像素。当主人提及此前发送的图片、文件、转发记录或引用消息时，请按需调用 read_attachment、get_message、search_messages 或 search_history 核实，不要凭空猜测。\n")
	b.WriteString("3. 禁止宣称访问了任意外部 URL 或本机文件系统；仅可依赖主人在本会话提供的信息与已授权 Chat 工具返回的结果。\n")
	b.WriteString("4. 当附件格式不支持直接提取或当前模型不支持图片识别时，如实说明限制，不要编造内容。")
	if !primary.Capabilities.Vision {
		b.WriteString("\n5. 当前主模型不支持图片视觉识别（vision=false），如主人需要看图请明确说明并建议切换支持视觉的模型。")
	}
	if persona := strings.TrimSpace(agentInfo.Persona); persona != "" {
		b.WriteString("\n\n## 主人设定的性格与风格偏好\n")
		b.WriteString(persona)
	}
	return b.String()
}

func isDefaultAttachmentPlaceholder(msg chatapi.InternalMessageView) bool {
	trimmed := strings.TrimSpace(msg.Content)
	if trimmed == "" {
		return true
	}
	if msg.Attachment == nil {
		return false
	}
	switch msg.Kind {
	case "image":
		return trimmed == "[图片]"
	case "audio":
		return trimmed == "[语音]"
	case "file":
		return trimmed == "[文件] "+msg.Attachment.FileName
	default:
		return false
	}
}

func hasNonBatchAIContext(aiCtx *chatapi.AiContext) bool {
	if aiCtx == nil {
		return false
	}
	return aiCtx.ProjectID != "" ||
		aiCtx.ProjectName != "" ||
		aiCtx.IdentityID != "" ||
		aiCtx.IdentityName != "" ||
		aiCtx.ModelOverride != "" ||
		aiCtx.ThinkingLevel != "" ||
		aiCtx.PermissionPolicy != "" ||
		len(aiCtx.ReferencedMessageIDs) > 0
}

// isStandaloneMaterialOnly reports whether every active message is a bare image/file
// attachment without user text, voice, reply target, or instruction context.
func isStandaloneMaterialOnly(activeMsgs []chatapi.InternalMessageView) bool {
	if len(activeMsgs) == 0 {
		return false
	}
	for _, msg := range activeMsgs {
		if msg.Attachment == nil || msg.Attachment.IsVoice() {
			return false
		}
		if msg.Kind != "image" && msg.Kind != "file" {
			return false
		}
		if !isDefaultAttachmentPlaceholder(msg) {
			return false
		}
		if msg.ReplyToID != nil && strings.TrimSpace(*msg.ReplyToID) != "" {
			return false
		}
		if hasNonBatchAIContext(msg.AIContext) {
			return false
		}
	}
	return true
}

func buildTurnInput(
	ctx context.Context,
	client *chatapi.Client,
	job chatapi.ClaimJob,
	activeMsgs []chatapi.InternalMessageView,
	visionEnabled bool,
	onLeaseLost func(error),
) (string, []media.ImageRef, error) {
	if len(activeMsgs) == 0 {
		// Non-message event inputs (reserved for future event sources).
		var b strings.Builder
		fmt.Fprintf(&b, "[系统事件输入 source_kind=%s source_key=%s input_id=%s]",
			job.Input.SourceKind, job.Input.SourceKey, job.Input.ID)
		return b.String(), nil, nil
	}

	// Hydrate replied messages, chat_record bodies, and ai_context referenced messages on demand.
	hydrated := make(map[string]chatapi.InternalMessageView)
	hydrate := func(msgID string, includeRecord bool) error {
		msgID = strings.TrimSpace(msgID)
		if !chattools.IsValidUUID(msgID) {
			return nil
		}
		if _, ok := hydrated[msgID]; ok {
			return nil
		}
		msg, err := client.GetMessage(ctx, job.Lease.InputID, job.Lease.Token, msgID, includeRecord)
		if err != nil {
			if chatapi.IsLeaseLostError(err) {
				if onLeaseLost != nil {
					onLeaseLost(err)
				}
				return err
			}
			// 404 (not member / recalled) is intentionally skipped without leaking existence.
			return nil
		}
		hydrated[msgID] = msg
		return nil
	}

	refCount := 0
	for i := range activeMsgs {
		m := &activeMsgs[i]
		if m.Kind == "chat_record" && (len(m.Record) == 0 || string(m.Record) == "null") {
			if err := hydrate(m.ID, true); err != nil {
				return "", nil, err
			}
			if full, ok := hydrated[m.ID]; ok && len(full.Record) > 0 {
				m.Record = full.Record
			}
		}
		if m.ReplyToID != nil && *m.ReplyToID != "" && (m.ReplyToPreview == nil || !m.ReplyToPreview.Deleted) {
			if err := hydrate(*m.ReplyToID, true); err != nil {
				return "", nil, err
			}
		}
		if m.AIContext != nil {
			for _, refID := range m.AIContext.ReferencedMessageIDs {
				if refCount >= maxReferencedHydrations {
					break
				}
				if !chattools.IsValidUUID(refID) {
					continue
				}
				if err := hydrate(refID, true); err != nil {
					return "", nil, err
				}
				refCount++
			}
		}
	}

	var (
		b         strings.Builder
		imageRefs []media.ImageRef
	)
	isBatch := job.Input.SourceKind == "batch" || len(activeMsgs) > 1
	if isBatch {
		fmt.Fprintf(&b, "[组合发送：共 %d 条有效消息]\n", len(activeMsgs))
	} else if job.Input.SourceKind != "" && job.Input.SourceKind != "message" {
		fmt.Fprintf(&b, "[输入来源：%s (%s)]\n", job.Input.SourceKind, job.Input.SourceKey)
	}

	for idx, m := range activeMsgs {
		if idx > 0 {
			b.WriteString("\n---\n")
		}
		if isBatch {
			fmt.Fprintf(&b, "消息 %d/%d (message_id=%s, seq=%d, time=%s)\n",
				idx+1, len(activeMsgs), m.ID, m.Seq, m.CreatedAt.UTC().Format("2006-01-02T15:04:05Z"))
		} else {
			fmt.Fprintf(&b, "[消息元数据 message_id=%s seq=%d time=%s]\n",
				m.ID, m.Seq, m.CreatedAt.UTC().Format("2006-01-02T15:04:05Z"))
		}

		if m.ForwardedFrom != nil && strings.TrimSpace(*m.ForwardedFrom) != "" {
			fmt.Fprintf(&b, "[转发自：%s]\n", strings.TrimSpace(*m.ForwardedFrom))
		}

		writeReplySnapshot(&b, m, hydrated)
		writeAIContextSnapshot(&b, m.AIContext, hydrated)

		if m.Attachment != nil {
			att := m.Attachment
			switch {
			case att.IsVoice():
				fmt.Fprintf(&b, "[语音附件 attachment_id=%s file_name=%q mime=%s duration_ms=%d]\n",
					att.ID, att.FileName, att.MIME, *att.DurationMs)
				if m.Transcript != nil && strings.TrimSpace(*m.Transcript) != "" {
					fmt.Fprintf(&b, "语音转写内容：%s\n", strings.TrimSpace(*m.Transcript))
				}
				if !isDefaultAttachmentPlaceholder(m) {
					fmt.Fprintf(&b, "附言：%s\n", strings.TrimSpace(m.Content))
				}
			case m.Kind == "image" || media.IsRasterImageMIME(att.MIME):
				fmt.Fprintf(&b, "[图片附件 attachment_id=%s file_name=%q mime=%s size=%d",
					att.ID, att.FileName, att.MIME, att.Size)
				if att.Width != nil && att.Height != nil {
					fmt.Fprintf(&b, " dims=%dx%d", *att.Width, *att.Height)
				}
				if visionEnabled && media.IsRasterImageMIME(att.MIME) {
					b.WriteString("（本轮请求已附带该图片供查看，历史仅保留此引用）]\n")
					imageRefs = append(imageRefs, media.ImageRef{
						AttachmentID: att.ID,
						MessageID:    m.ID,
						FileName:     att.FileName,
						MIMEType:     media.NormalizeMIME(att.MIME),
					})
				} else if !visionEnabled {
					b.WriteString("（当前主模型不支持图片识别）]\n")
				} else {
					b.WriteString("（非栅格图片，可调用 read_attachment 检查）]\n")
				}
				if !isDefaultAttachmentPlaceholder(m) {
					fmt.Fprintf(&b, "%s\n", strings.TrimSpace(m.Content))
				}
			default:
				fmt.Fprintf(&b, "[文件附件 attachment_id=%s file_name=%q mime=%s size=%d（如需查看内容可调用 read_attachment）]\n",
					att.ID, att.FileName, att.MIME, att.Size)
				if !isDefaultAttachmentPlaceholder(m) {
					fmt.Fprintf(&b, "%s\n", strings.TrimSpace(m.Content))
				}
			}
		} else if m.Kind == "chat_record" {
			if len(m.Record) > 0 && string(m.Record) != "null" {
				fmt.Fprintf(&b, "[转发的聊天记录快照]\n%s\n", chattools.FormatChatRecordJSON(m.Record))
			} else if m.RecordPreview != nil {
				fmt.Fprintf(&b, "[聊天记录摘要：%s（共 %d 条）]\n", m.RecordPreview.Title, m.RecordPreview.Count)
				for _, it := range m.RecordPreview.Items {
					fmt.Fprintf(&b, "- %s (%s): %s\n", it.SenderName, it.Kind, it.Text)
				}
			} else if strings.TrimSpace(m.Content) != "" {
				fmt.Fprintf(&b, "%s\n", strings.TrimSpace(m.Content))
			}
		} else if text := strings.TrimSpace(m.Content); text != "" {
			b.WriteString(text)
			b.WriteByte('\n')
		}
	}

	return strings.TrimSpace(b.String()), imageRefs, nil
}

func writeReplySnapshot(b *strings.Builder, m chatapi.InternalMessageView, hydrated map[string]chatapi.InternalMessageView) {
	if m.ReplyToPreview == nil && (m.ReplyToID == nil || *m.ReplyToID == "") {
		return
	}
	if m.ReplyToPreview != nil && m.ReplyToPreview.Deleted {
		fmt.Fprintf(b, "[引用原消息 message_id=%s 已撤回]\n", m.ReplyToPreview.MessageID)
		return
	}
	if m.ReplyToID != nil {
		if full, ok := hydrated[*m.ReplyToID]; ok {
			if full.IsRecalled() {
				fmt.Fprintf(b, "[引用原消息 message_id=%s 已撤回]\n", full.ID)
				return
			}
			fmt.Fprintf(b, "[引用原消息快照 message_id=%s seq=%d sender=%s kind=%s",
				full.ID, full.Seq, cmp.Or(full.SenderName, full.SenderUsername), full.Kind)
			if full.Attachment != nil {
				fmt.Fprintf(b, " attachment_id=%s file_name=%q mime=%s",
					full.Attachment.ID, full.Attachment.FileName, full.Attachment.MIME)
			}
			b.WriteString("]\n")
			if full.Transcript != nil && strings.TrimSpace(*full.Transcript) != "" {
				fmt.Fprintf(b, "  原消息语音转写：%s\n", strings.TrimSpace(*full.Transcript))
			} else if strings.TrimSpace(full.Content) != "" {
				fmt.Fprintf(b, "  原消息内容：%s\n", strings.TrimSpace(full.Content))
			}
			return
		}
	}
	if p := m.ReplyToPreview; p != nil {
		fmt.Fprintf(b, "[引用原消息 message_id=%s seq=%d sender=%s kind=%s excerpt=%q]\n",
			p.MessageID, p.Seq, p.SenderName, p.Kind, p.Excerpt)
	}
}

func writeAIContextSnapshot(b *strings.Builder, aiCtx *chatapi.AiContext, hydrated map[string]chatapi.InternalMessageView) {
	if !hasNonBatchAIContext(aiCtx) {
		return
	}
	var parts []string
	if v := cmp.Or(aiCtx.ProjectName, aiCtx.ProjectID); v != "" {
		parts = append(parts, "project="+v)
	}
	if v := cmp.Or(aiCtx.IdentityName, aiCtx.IdentityID); v != "" {
		parts = append(parts, "identity="+v)
	}
	if aiCtx.PermissionPolicy != "" {
		parts = append(parts, "permission="+aiCtx.PermissionPolicy)
	}
	if len(parts) > 0 {
		fmt.Fprintf(b, "[指令上下文 %s]\n", strings.Join(parts, ", "))
	}
	for _, refID := range aiCtx.ReferencedMessageIDs {
		full, ok := hydrated[strings.TrimSpace(refID)]
		if !ok || full.IsRecalled() {
			continue
		}
		fmt.Fprintf(b, "[关联引用消息 message_id=%s sender=%s kind=%s",
			full.ID, cmp.Or(full.SenderName, full.SenderUsername), full.Kind)
		if full.Attachment != nil {
			fmt.Fprintf(b, " attachment_id=%s file_name=%q mime=%s",
				full.Attachment.ID, full.Attachment.FileName, full.Attachment.MIME)
		}
		b.WriteString("]")
		if full.Transcript != nil && strings.TrimSpace(*full.Transcript) != "" {
			fmt.Fprintf(b, " %s", strings.TrimSpace(*full.Transcript))
		} else if strings.TrimSpace(full.Content) != "" {
			fmt.Fprintf(b, " %s", strings.TrimSpace(full.Content))
		}
		b.WriteByte('\n')
	}
}

func truncateReply(text string, limit int) string {
	text = strings.TrimSpace(text)
	if limit <= 0 {
		limit = maxReplyRunes
	}
	if utf8.RuneCountInString(text) <= limit {
		return text
	}
	suffixRunes := utf8.RuneCountInString(replyTruncatedSuffix)
	keep := max(limit-suffixRunes, 0)
	runes := []rune(text)
	return strings.TrimSpace(string(runes[:keep])) + replyTruncatedSuffix
}

func truncateRunesSimple(text string, limit int) string {
	text = strings.TrimSpace(text)
	if limit <= 0 || utf8.RuneCountInString(text) <= limit {
		return text
	}
	runes := []rune(text)
	return string(runes[:limit])
}
