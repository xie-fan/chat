package chattools

import (
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"unicode/utf8"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/tools"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/media"
)

const (
	ToolSearchMessages = "search_messages"
	ToolGetMessage     = "get_message"
	ToolReadAttachment = "read_attachment"

	defaultSearchLimit      = 20
	maxSearchLimit          = 50
	maxToolOutputBytes      = 16 * 1024
	maxSnippetRunes         = 400
	maxRecordItemsShown     = 40
	defaultMaxImageSize     = 10 << 20
	defaultMaxFileSize      = 4 << 20
	loadedImageResultPrefix = "已按本轮授权加载图片附件："
)

type turnScopeCtxKey struct{}

// TurnScope provides per-turn authorized lease context to allowlisted Chat and task tools.
type TurnScope struct {
	InputID              string
	LeaseToken           string
	DMID                 string
	SourceKind           string
	GlobalDefaultHarness string
	HistoryVersion       int64
	MaxImageBytes        int64
	MaxTextFileBytes     int64
	RegisteredOperations []chatapi.TaskOperationView
	Reconcile            *chatapi.ClaimReconcileView
	ReconcileUsed        *atomic.Bool
	OnLeaseLost          func(err error)
}

// WithTurnScope binds a TurnScope to ctx for the active turn.
func WithTurnScope(ctx context.Context, scope *TurnScope) context.Context {
	if scope == nil {
		return ctx
	}
	return context.WithValue(ctx, turnScopeCtxKey{}, scope)
}

// ScopeFromContext extracts the active TurnScope from ctx.
func ScopeFromContext(ctx context.Context) *TurnScope {
	if ctx == nil {
		return nil
	}
	s, _ := ctx.Value(turnScopeCtxKey{}).(*TurnScope)
	return s
}

// NewChatPlugin creates the allowlisted Chat tools plugin (search_messages, get_message,
// read_attachment) plus the AfterTool hook that binds tool-fetched images to their tool_call_id.
// No local filesystem or command execution tools are mounted.
func NewChatPlugin(client *chatapi.Client) agent.Plugin {
	return agent.Plugin{
		Name: "chat",
		Tools: []tools.Tool{
			newSearchMessagesTool(client),
			newGetMessageTool(client),
			newReadAttachmentTool(client),
		},
		Hooks: agent.Hooks{
			Name:      "chat_media_bind",
			AfterTool: bindToolImageAfterTool,
		},
		Prompt: "仅可使用已授权的 Chat 工具（search_history、search_messages、get_message、read_attachment）检索主人可见的聊天记录与附件；禁止编造或尝试读取任意外部 URL 或本机路径。",
	}
}

type searchMessagesArgs struct {
	Query          string `json:"query"`
	ConversationID string `json:"conversation_id"`
	SenderID       string `json:"sender_id"`
	Kind           string `json:"kind"`
	From           string `json:"from"`
	To             string `json:"to"`
	Before         string `json:"before"`
	BeforeID       string `json:"before_id"`
	Limit          int    `json:"limit"`
}

func newSearchMessagesTool(client *chatapi.Client) tools.Tool {
	schema := &ai.Schema{
		Type: ai.TypeObject,
		Properties: map[string]ai.Schema{
			"query":           {Type: ai.TypeString, Description: "Keyword to search in visible messages (1-100 chars)."},
			"conversation_id": {Type: ai.TypeString, Description: "Optional conversation UUID filter."},
			"sender_id":       {Type: ai.TypeString, Description: "Optional sender UUID filter."},
			"kind": {
				Type:        ai.TypeString,
				Description: "Optional message kind filter.",
				Enum:        []any{"text", "image", "file", "audio", "chat_record"},
			},
			"from":      {Type: ai.TypeString, Description: "Optional RFC3339 lower bound timestamp."},
			"to":        {Type: ai.TypeString, Description: "Optional RFC3339 upper bound timestamp."},
			"before":    {Type: ai.TypeString, Description: "Optional RFC3339 cursor timestamp for pagination."},
			"before_id": {Type: ai.TypeString, Description: "Optional cursor message UUID for pagination."},
			"limit": {
				Type:        ai.TypeInteger,
				Description: "Maximum messages to return (default 20, max 50).",
				Minimum:     new(1.0),
				Maximum:     new(float64(maxSearchLimit)),
			},
		},
	}
	const desc = "Search chat messages the owner is currently authorized to view across their conversations. Provide query or at least one filter (conversation_id, sender_id, kind, from, to)."

	return tools.NewFuncTool(ToolSearchMessages, desc, schema.MustJSON(), func(ctx context.Context, in searchMessagesArgs) (tools.Result, error) {
		scope, err := requireScope(ctx)
		if err != nil {
			return tools.Result{}, err
		}
		if in.ConversationID != "" && !IsValidUUID(in.ConversationID) {
			return tools.Result{}, fmt.Errorf("%w: conversation_id must be a valid UUID", ai.ErrInvalidToolParams)
		}
		if in.SenderID != "" && !IsValidUUID(in.SenderID) {
			return tools.Result{}, fmt.Errorf("%w: sender_id must be a valid UUID", ai.ErrInvalidToolParams)
		}
		if in.BeforeID != "" && !IsValidUUID(in.BeforeID) {
			return tools.Result{}, fmt.Errorf("%w: before_id must be a valid UUID", ai.ErrInvalidToolParams)
		}
		query := strings.TrimSpace(in.Query)
		if query == "" && in.ConversationID == "" && in.SenderID == "" && in.Kind == "" && in.From == "" && in.To == "" {
			return tools.Result{}, fmt.Errorf("%w: provide query or at least one filter", ai.ErrInvalidToolParams)
		}
		limit := in.Limit
		if limit <= 0 {
			limit = defaultSearchLimit
		}
		limit = min(limit, maxSearchLimit)

		page, err := client.SearchMessages(ctx, scope.InputID, scope.LeaseToken, chatapi.SearchMessagesParams{
			Query:          query,
			ConversationID: strings.TrimSpace(in.ConversationID),
			SenderID:       strings.TrimSpace(in.SenderID),
			Kind:           strings.TrimSpace(in.Kind),
			From:           strings.TrimSpace(in.From),
			To:             strings.TrimSpace(in.To),
			Before:         strings.TrimSpace(in.Before),
			BeforeID:       strings.TrimSpace(in.BeforeID),
			Limit:          limit,
		})
		if err != nil {
			notifyIfLeaseLost(scope, err)
			if apiErr, ok := errors.AsType[*chatapi.APIError](err); ok && apiErr.StatusCode >= 400 && apiErr.StatusCode < 500 && !apiErr.IsLeaseLost() {
				return tools.Result{Content: fmt.Sprintf("检索消息失败（HTTP %d）：%s", apiErr.StatusCode, apiErr.Message)}, nil
			}
			return tools.Result{}, err
		}
		return tools.Result{Content: formatSearchResults(page)}, nil
	}).WithParallel(true)
}

type getMessageArgs struct {
	MessageID     string `json:"message_id"`
	IncludeRecord *bool  `json:"include_record"`
}

func newGetMessageTool(client *chatapi.Client) tools.Tool {
	schema := &ai.Schema{
		Type: ai.TypeObject,
		Properties: map[string]ai.Schema{
			"message_id":     {Type: ai.TypeString, Description: "Authorized Chat message UUID to inspect."},
			"include_record": {Type: ai.TypeBoolean, Description: "Whether to include full chat_record snapshot items (default true)."},
		},
		Required: []string{"message_id"},
	}
	const desc = "Read the full authorized metadata, text, voice transcript, reply preview, attachment references, and optional chat_record snapshot of a specific Chat message by UUID."

	return tools.NewFuncTool(ToolGetMessage, desc, schema.MustJSON(), func(ctx context.Context, in getMessageArgs) (tools.Result, error) {
		scope, err := requireScope(ctx)
		if err != nil {
			return tools.Result{}, err
		}
		msgID := strings.TrimSpace(in.MessageID)
		if !IsValidUUID(msgID) {
			return tools.Result{}, fmt.Errorf("%w: message_id must be a valid UUID", ai.ErrInvalidToolParams)
		}
		includeRecord := in.IncludeRecord == nil || *in.IncludeRecord

		msg, err := client.GetMessage(ctx, scope.InputID, scope.LeaseToken, msgID, includeRecord)
		if err != nil {
			notifyIfLeaseLost(scope, err)
			if chatapi.IsNotFoundError(err) {
				return tools.Result{Content: fmt.Sprintf("未找到消息 %s，或当前账号无权查看该消息。", msgID)}, nil
			}
			return tools.Result{}, err
		}
		return tools.Result{Content: FormatMessageDetail(msg)}, nil
	}).WithParallel(true)
}

type readAttachmentArgs struct {
	AttachmentID string `json:"attachment_id"`
	FileName     string `json:"file_name"`
	OffsetChars  int    `json:"offset_chars"`
	MaxChars     int    `json:"max_chars"`
}

func newReadAttachmentTool(client *chatapi.Client) tools.Tool {
	schema := &ai.Schema{
		Type: ai.TypeObject,
		Properties: map[string]ai.Schema{
			"attachment_id": {Type: ai.TypeString, Description: "Authorized Chat attachment UUID (UUID only; URLs and filesystem paths are forbidden)."},
			"file_name":     {Type: ai.TypeString, Description: "Optional known filename to aid format detection."},
			"offset_chars":  {Type: ai.TypeInteger, Description: "Optional 0-based character offset for reading long text files.", Minimum: new(0.0)},
			"max_chars":     {Type: ai.TypeInteger, Description: "Maximum characters to return for text attachments (default 8000, max 24000).", Minimum: new(1.0), Maximum: new(24000.0)},
		},
		Required: []string{"attachment_id"},
	}
	const desc = "Read an authorized Chat attachment by attachment_id UUID. Loads raster images (PNG/JPEG/WebP/GIF) into the next model step when vision is supported, or extracts UTF-8 text/code/DOCX content within a bounded window. Never accepts URLs or local filesystem paths."

	return tools.NewFuncTool(ToolReadAttachment, desc, schema.MustJSON(), func(ctx context.Context, in readAttachmentArgs) (tools.Result, error) {
		scope, err := requireScope(ctx)
		if err != nil {
			return tools.Result{}, err
		}
		attID := strings.TrimSpace(in.AttachmentID)
		if !IsValidUUID(attID) {
			return tools.Result{}, fmt.Errorf("%w: attachment_id must be a valid Chat attachment UUID (URLs and file paths are not allowed)", ai.ErrInvalidToolParams)
		}

		maxBytes := max(scope.MaxImageBytes, scope.MaxTextFileBytes)
		if maxBytes <= 0 {
			maxBytes = defaultMaxImageSize
		}
		dl, err := client.DownloadAttachment(ctx, scope.InputID, scope.LeaseToken, attID, maxBytes, false)
		if err != nil {
			notifyIfLeaseLost(scope, err)
			if chatapi.IsNotFoundError(err) {
				return tools.Result{Content: fmt.Sprintf("附件 %s 不存在、已撤回或当前账号无权访问。", attID)}, nil
			}
			return tools.Result{}, err
		}

		fileName := cmp.Or(dl.FileName, strings.TrimSpace(in.FileName), attID)
		mimeType := media.ResolveAttachmentMIME(dl.ContentType, dl.Data)

		// For raster images, enforce image cap and load into ephemeral per-turn media injector.
		if media.IsRasterImageMIME(mimeType) {
			imageLimit := scope.MaxImageBytes
			if imageLimit <= 0 {
				imageLimit = defaultMaxImageSize
			}
			if dl.Truncated || int64(len(dl.Data)) > imageLimit {
				return tools.Result{
					Content: fmt.Sprintf("图片附件过大（attachment_id=%s, file_name=%s, mime=%s），超过单张 %d MB 限制，无法加载查看。",
						attID, fileName, mimeType, imageLimit/(1<<20)),
				}, nil
			}
			tm := media.FromContext(ctx)
			if tm == nil || !tm.VisionEnabled() {
				return tools.Result{
					Content: fmt.Sprintf("附件为图片（attachment_id=%s, file_name=%s, mime=%s, size=%d bytes），但当前主模型不支持图片识别（vision=false），无法直接查看图像内容。请向主人说明需要切换支持视觉的模型。",
						attID, fileName, mimeType, len(dl.Data)),
				}, nil
			}
			if !tm.AddToolImage(media.LoadedImage{
				AttachmentID: attID,
				FileName:     fileName,
				MIMEType:     mimeType,
				Data:         dl.Data,
			}) {
				return tools.Result{
					Content: fmt.Sprintf("本轮图片累计数量或总大小已达上限（attachment_id=%s, file_name=%s, mime=%s, size=%d bytes），为控制单轮上下文资源占用，本次未再加载该图片。请基于已加载的图片或文字信息作答，或拆分为新一轮提问。",
						attID, fileName, mimeType, len(dl.Data)),
				}, nil
			}
			return tools.Result{
				Content: fmt.Sprintf("%sattachment_id=%s, file_name=%s, mime=%s, size=%d bytes。图片内容已附加到下一步请求副本中供查看（不会写入历史记录）。",
					loadedImageResultPrefix, attID, fileName, mimeType, len(dl.Data)),
			}, nil
		}

		// For non-image files, enforce text file download cap before extracting.
		textLimit := scope.MaxTextFileBytes
		if textLimit <= 0 {
			textLimit = defaultMaxFileSize
		}
		data := dl.Data
		dlTruncated := dl.Truncated
		if int64(len(data)) > textLimit {
			data = media.TrimTrailingIncompleteUTF8(data[:textLimit])
			dlTruncated = true
		} else if dlTruncated {
			data = media.TrimTrailingIncompleteUTF8(data)
		}

		displayFileName := truncateUTF8Bytes(fileName, 256)
		displayMIME := truncateUTF8Bytes(mimeType, 128)
		totalCharsBound := max(len(data), 4<<20)
		offsetBound := max(in.OffsetChars, 0) + totalCharsBound
		worstHeader := fmt.Sprintf("附件文本（attachment_id=%s, file_name=%s, mime=%s, total_chars=%d, offset=%d, returned=%d, truncated=true）：\n",
			attID, displayFileName, displayMIME, totalCharsBound, offsetBound, totalCharsBound)
		worstFooter := fmt.Sprintf("\n[内容未完，可传入 offset_chars=%d 继续读取]", offsetBound)
		textBudget := maxToolOutputBytes - len(worstHeader) - len(worstFooter)
		if textBudget < utf8.UTFMax {
			return tools.Result{
				Content: fmt.Sprintf("附件元数据过长，超出单次读取输出上限（attachment_id=%s）。", attID),
			}, nil
		}

		extracted := media.ExtractAttachmentWithinBytes(fileName, mimeType, data, dlTruncated, in.OffsetChars, in.MaxChars, textBudget)
		switch extracted.Kind {
		case media.KindText:
			outFileName := truncateUTF8Bytes(extracted.FileName, 256)
			outMIME := truncateUTF8Bytes(extracted.MIMEType, 128)
			var b strings.Builder
			fmt.Fprintf(&b, "附件文本（attachment_id=%s, file_name=%s, mime=%s, total_chars=%d, offset=%d, returned=%d",
				attID, outFileName, outMIME, extracted.TotalRunes, extracted.OffsetRunes, extracted.Returned)
			if extracted.Truncated {
				b.WriteString(", truncated=true")
			}
			b.WriteString("）：\n")
			b.WriteString(extracted.Text)
			if extracted.OffsetRunes+extracted.Returned < extracted.TotalRunes {
				fmt.Fprintf(&b, "\n[内容未完，可传入 offset_chars=%d 继续读取]", extracted.OffsetRunes+extracted.Returned)
			}
			return tools.Result{Content: truncateUTF8Bytes(b.String(), maxToolOutputBytes)}, nil
		default:
			return tools.Result{
				Content: fmt.Sprintf("附件元数据：attachment_id=%s, file_name=%s, mime=%s, size=%d bytes。\n%s",
					attID, extracted.FileName, extracted.MIMEType, len(dl.Data), extracted.Notice),
			}, nil
		}
	}).WithParallel(true)
}

func bindToolImageAfterTool(ctx context.Context, ev *agent.AfterToolEvent) error {
	if ev == nil || ev.Call.Name != ToolReadAttachment || ev.Result.IsError {
		return nil
	}
	if !strings.HasPrefix(ev.Result.Content, loadedImageResultPrefix) {
		return nil
	}
	tm := media.FromContext(ctx)
	if tm == nil || !tm.VisionEnabled() {
		return nil
	}
	var args readAttachmentArgs
	if err := json.Unmarshal(ev.Call.Arguments, &args); err != nil {
		return nil
	}
	if attID := strings.TrimSpace(args.AttachmentID); IsValidUUID(attID) {
		tm.BindToolCall(media.ToolImageBinding{
			ToolCallID:    cmp.Or(ev.Result.ToolCallID, ev.Call.ID),
			ToolName:      cmp.Or(ev.Result.Name, ev.Call.Name),
			AttachmentID:  attID,
			ResultContent: ev.Result.Content,
		})
	}
	return nil
}

func requireScope(ctx context.Context) (*TurnScope, error) {
	scope := ScopeFromContext(ctx)
	if scope == nil || scope.InputID == "" || scope.LeaseToken == "" {
		return nil, errors.New("chat tools: missing active turn lease scope")
	}
	return scope, nil
}

func notifyIfLeaseLost(scope *TurnScope, err error) {
	if scope != nil && scope.OnLeaseLost != nil && chatapi.IsLeaseLostError(err) {
		scope.OnLeaseLost(err)
	}
}

// IsValidUUID checks canonical hyphenated UUID (8-4-4-4-12 hex) to prevent URL or path injection.
func IsValidUUID(raw string) bool {
	s := strings.TrimSpace(raw)
	if len(s) != 36 {
		return false
	}
	for i := range 36 {
		c := s[i]
		if i == 8 || i == 13 || i == 18 || i == 23 {
			if c != '-' {
				return false
			}
			continue
		}
		isHex := (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')
		if !isHex {
			return false
		}
	}
	return true
}

func formatSearchResults(page chatapi.InternalMessagesPage) string {
	if len(page.Messages) == 0 {
		return "未检索到匹配的可见消息。"
	}
	var b strings.Builder
	fmt.Fprintf(&b, "检索到 %d 条可见消息（has_more=%t）：\n", len(page.Messages), page.HasMore)
	for _, m := range page.Messages {
		fmt.Fprintf(&b, "- message_id=%s conv=%s seq=%d time=%s sender=%s kind=%s",
			m.ID, m.ConversationID, m.Seq, m.CreatedAt.UTC().Format("2006-01-02T15:04:05Z"),
			cmp.Or(m.SenderName, m.SenderUsername), m.Kind)
		if m.IsRecalled() {
			b.WriteString(" [已撤回]\n")
			continue
		}
		if m.ForwardedFrom != nil && *m.ForwardedFrom != "" {
			fmt.Fprintf(&b, " forwarded_from=%q", *m.ForwardedFrom)
		}
		if m.Attachment != nil {
			fmt.Fprintf(&b, " attachment=(id=%s, name=%q, mime=%s, size=%d",
				m.Attachment.ID, m.Attachment.FileName, m.Attachment.MIME, m.Attachment.Size)
			if m.Attachment.DurationMs != nil {
				fmt.Fprintf(&b, ", duration_ms=%d", *m.Attachment.DurationMs)
			}
			b.WriteByte(')')
		}
		b.WriteByte('\n')
		if text := strings.TrimSpace(m.Content); text != "" {
			fmt.Fprintf(&b, "  正文：%s\n", truncateRunes(text, maxSnippetRunes))
		}
		if m.Transcript != nil && strings.TrimSpace(*m.Transcript) != "" {
			fmt.Fprintf(&b, "  语音转写：%s\n", truncateRunes(strings.TrimSpace(*m.Transcript), maxSnippetRunes))
		}
	}
	return truncateUTF8Bytes(strings.TrimSpace(b.String()), maxToolOutputBytes)
}

// FormatMessageDetail formats a single InternalMessageView cleanly for tools or prompt snapshots.
func FormatMessageDetail(m chatapi.InternalMessageView) string {
	var b strings.Builder
	fmt.Fprintf(&b, "message_id=%s\nconversation_id=%s\nseq=%d\nsender=%s\ntime=%s\nkind=%s\n",
		m.ID, m.ConversationID, m.Seq, cmp.Or(m.SenderName, m.SenderUsername),
		m.CreatedAt.UTC().Format("2006-01-02T15:04:05Z"), m.Kind)
	if m.IsRecalled() {
		b.WriteString("status=recalled（消息已撤回，正文与附件不可见）")
		return b.String()
	}
	if m.ForwardedFrom != nil && *m.ForwardedFrom != "" {
		fmt.Fprintf(&b, "forwarded_from=%s\n", *m.ForwardedFrom)
	}
	if m.ReplyToPreview != nil {
		if m.ReplyToPreview.Deleted {
			fmt.Fprintf(&b, "reply_to=(message_id=%s, 已撤回)\n", m.ReplyToPreview.MessageID)
		} else {
			fmt.Fprintf(&b, "reply_to=(message_id=%s, sender=%s, kind=%s, excerpt=%q)\n",
				m.ReplyToPreview.MessageID, m.ReplyToPreview.SenderName, m.ReplyToPreview.Kind,
				truncateRunes(m.ReplyToPreview.Excerpt, maxSnippetRunes))
		}
	}
	if m.Attachment != nil {
		fmt.Fprintf(&b, "attachment=(attachment_id=%s, file_name=%q, mime=%s, size=%d",
			m.Attachment.ID, m.Attachment.FileName, m.Attachment.MIME, m.Attachment.Size)
		if m.Attachment.Width != nil && m.Attachment.Height != nil {
			fmt.Fprintf(&b, ", dims=%dx%d", *m.Attachment.Width, *m.Attachment.Height)
		}
		if m.Attachment.DurationMs != nil {
			fmt.Fprintf(&b, ", duration_ms=%d", *m.Attachment.DurationMs)
		}
		b.WriteString(")\n")
	}
	if text := strings.TrimSpace(m.Content); text != "" {
		fmt.Fprintf(&b, "content:\n%s\n", text)
	}
	if m.Transcript != nil && strings.TrimSpace(*m.Transcript) != "" {
		fmt.Fprintf(&b, "transcript:\n%s\n", strings.TrimSpace(*m.Transcript))
	}
	if len(m.Record) > 0 && string(m.Record) != "null" {
		if recText := FormatChatRecordJSON(m.Record); recText != "" {
			fmt.Fprintf(&b, "chat_record:\n%s\n", recText)
		}
	}
	return truncateUTF8Bytes(strings.TrimSpace(b.String()), maxToolOutputBytes)
}

type chatRecordDoc struct {
	Title string           `json:"title"`
	Count int64            `json:"count"`
	Items []chatRecordItem `json:"items"`
}

type chatRecordItem struct {
	SenderName string                  `json:"sender_name"`
	CreatedAt  string                  `json:"created_at"`
	Kind       string                  `json:"kind"`
	Content    string                  `json:"content"`
	Attachment *chatapi.AttachmentView `json:"attachment"`
	Record     json.RawMessage         `json:"record"`
}

// FormatChatRecordJSON renders a chat_record JSONB snapshot into concise, readable lines
// preserving cloned attachment IDs so the model can call read_attachment on demand.
func FormatChatRecordJSON(raw json.RawMessage) string {
	var doc chatRecordDoc
	if err := json.Unmarshal(raw, &doc); err != nil {
		return ""
	}
	var b strings.Builder
	if doc.Title != "" {
		fmt.Fprintf(&b, "标题：%s（共 %d 条）\n", doc.Title, doc.Count)
	}
	shown := 0
	var render func(items []chatRecordItem, indent string)
	render = func(items []chatRecordItem, indent string) {
		for _, it := range items {
			if shown >= maxRecordItemsShown {
				return
			}
			shown++
			fmt.Fprintf(&b, "%s- [%s | %s | %s] %s", indent, it.SenderName, it.CreatedAt, it.Kind, truncateRunes(strings.TrimSpace(it.Content), maxSnippetRunes))
			if it.Attachment != nil && it.Attachment.ID != "" {
				fmt.Fprintf(&b, " (attachment_id=%s, file_name=%q, mime=%s)", it.Attachment.ID, it.Attachment.FileName, it.Attachment.MIME)
			}
			b.WriteByte('\n')
			if len(it.Record) > 0 && string(it.Record) != "null" {
				var nested chatRecordDoc
				if json.Unmarshal(it.Record, &nested) == nil && len(nested.Items) > 0 {
					render(nested.Items, indent+"  ")
				}
			}
		}
	}
	render(doc.Items, "")
	if int64(shown) < doc.Count {
		fmt.Fprintf(&b, "...(其余 %d 条略)\n", doc.Count-int64(shown))
	}
	return strings.TrimSpace(b.String())
}

func truncateRunes(s string, maxRunes int) string {
	if utf8.RuneCountInString(s) <= maxRunes {
		return s
	}
	runes := []rune(s)
	return string(runes[:maxRunes]) + "..."
}

func truncateUTF8Bytes(s string, maxBytes int) string {
	if len(s) <= maxBytes {
		return s
	}
	if maxBytes <= 3 {
		return ""
	}
	limit := maxBytes - 3
	end := 0
	for i, r := range s {
		n := utf8.RuneLen(r)
		if i+n > limit {
			break
		}
		end = i + n
	}
	return s[:end] + "..."
}
