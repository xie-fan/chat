package media

import (
	"context"
	"fmt"
	"regexp"
	"slices"
	"strings"
	"sync"

	"github.com/xie-fan/agent/ai"
)

const (
	defaultMaxTurnImages     = 16
	defaultMaxTurnImageBytes = 32 << 20 // 32 MiB cumulative budget per turn
)

var (
	_ ai.Model          = (*injectedModel)(nil)
	_ ai.StreamingModel = (*streamingInjectedModel)(nil)

	mediaURLRegexp            = regexp.MustCompile(`[a-zA-Z][a-zA-Z0-9+.-]*://(?:\[REDACTED\]|[^\s"'\}\],\)]+)`)
	mediaUserinfoRegexp       = regexp.MustCompile(`([a-zA-Z0-9._-]+:[^\s@"'<>]+)(@)`)
	mediaSensitiveQueryRegexp = regexp.MustCompile(`(?i)([?&])(key|api_key|apikey|token|access_token|secret|auth|sig|signature|x-goog-api-key|x-api-key)=(?:\[REDACTED\]|[^\s&#"'\}\],\)]+)`)
	mediaBearerTokenRegexp    = regexp.MustCompile(`(?i)\bBearer[ \t]+(?:\[REDACTED\]|[^\s"'\}\],\)]+)`)
)

type turnMediaCtxKey struct{}

// ImageRef describes an authorized image attachment referenced by the current turn.
type ImageRef struct {
	AttachmentID string
	MessageID    string
	FileName     string
	MIMEType     string
}

// LoadedImage holds ephemeral image bytes loaded for a single turn only.
type LoadedImage struct {
	AttachmentID string
	MessageID    string
	FileName     string
	MIMEType     string
	Data         []byte
}

// ImageLoader fetches authorized image bytes on demand during model execution.
type ImageLoader func(ctx context.Context, ref ImageRef) (LoadedImage, error)

// ToolImageBinding binds a specific tool execution result in the current turn to a loaded image.
type ToolImageBinding struct {
	ToolCallID    string
	ToolName      string
	AttachmentID  string
	ResultContent string
}

// TurnMedia tracks ephemeral images for one Agent turn so they are injected only
// into request copies inside Generate/GenerateStream and never persisted to history.
type TurnMedia struct {
	visionEnabled bool
	turnUserText  string
	inputRefs     []ImageRef
	loader        ImageLoader

	mu                sync.Mutex
	maxImages         int
	maxImageBytes     int64
	inputsLoaded      bool
	loadedInputs      []LoadedImage
	inputLoadNotes    []string
	inputBudgetNotice string
	toolImages        map[string]LoadedImage
	toolBindings      []ToolImageBinding
}

// NewTurnMedia constructs per-turn ephemeral image state.
func NewTurnMedia(visionEnabled bool, turnUserText string, inputRefs []ImageRef, loader ImageLoader) *TurnMedia {
	return &TurnMedia{
		visionEnabled: visionEnabled,
		turnUserText:  turnUserText,
		inputRefs:     slices.Clone(inputRefs),
		loader:        loader,
		maxImages:     defaultMaxTurnImages,
		maxImageBytes: defaultMaxTurnImageBytes,
		toolImages:    make(map[string]LoadedImage),
	}
}

// WithBudget overrides per-turn cumulative image count and byte limits.
// Non-positive values leave the corresponding current limit unchanged.
func (tm *TurnMedia) WithBudget(maxImages int, maxBytes int64) *TurnMedia {
	if tm == nil {
		return nil
	}
	tm.mu.Lock()
	defer tm.mu.Unlock()
	if maxImages > 0 {
		tm.maxImages = maxImages
	}
	if maxBytes > 0 {
		tm.maxImageBytes = maxBytes
	}
	return tm
}

// WithTurnMedia attaches TurnMedia to ctx for the active turn.
func WithTurnMedia(ctx context.Context, tm *TurnMedia) context.Context {
	if tm == nil {
		return ctx
	}
	return context.WithValue(ctx, turnMediaCtxKey{}, tm)
}

// FromContext extracts TurnMedia from ctx, or returns nil if none is bound.
func FromContext(ctx context.Context) *TurnMedia {
	if ctx == nil {
		return nil
	}
	tm, _ := ctx.Value(turnMediaCtxKey{}).(*TurnMedia)
	return tm
}

// VisionEnabled reports whether the active primary model accepts image parts.
func (tm *TurnMedia) VisionEnabled() bool {
	return tm != nil && tm.visionEnabled
}

// AddToolImage caches an image fetched by a Chat tool during the current turn.
// Returns false if the turn's cumulative image count or byte budget would be exceeded.
func (tm *TurnMedia) AddToolImage(img LoadedImage) bool {
	if tm == nil || !tm.visionEnabled || img.AttachmentID == "" || len(img.Data) == 0 {
		return false
	}
	tm.mu.Lock()
	defer tm.mu.Unlock()

	totalCount := len(tm.loadedInputs) + len(tm.toolImages)
	var totalBytes int64
	for _, in := range tm.loadedInputs {
		totalBytes += int64(len(in.Data))
	}
	for _, existing := range tm.toolImages {
		totalBytes += int64(len(existing.Data))
	}

	if old, exists := tm.toolImages[img.AttachmentID]; exists {
		newBytes := totalBytes - int64(len(old.Data)) + int64(len(img.Data))
		if totalCount > tm.maxImages || newBytes > tm.maxImageBytes {
			return false
		}
	} else {
		newCount := totalCount + 1
		newBytes := totalBytes + int64(len(img.Data))
		if newCount > tm.maxImages || newBytes > tm.maxImageBytes {
			return false
		}
	}

	copied := img
	copied.Data = slices.Clone(img.Data)
	tm.toolImages[img.AttachmentID] = copied
	return true
}

// BindToolCall links a completed tool execution in the current turn to an image loaded in this turn.
func (tm *TurnMedia) BindToolCall(binding ToolImageBinding) {
	if tm == nil || binding.ToolCallID == "" || binding.AttachmentID == "" {
		return
	}
	tm.mu.Lock()
	defer tm.mu.Unlock()
	if _, ok := tm.toolImages[binding.AttachmentID]; !ok {
		return
	}
	if !slices.Contains(tm.toolBindings, binding) {
		tm.toolBindings = append(tm.toolBindings, binding)
	}
}

// Close releases all ephemeral image byte slices at the end of a turn.
func (tm *TurnMedia) Close() {
	if tm == nil {
		return
	}
	tm.mu.Lock()
	defer tm.mu.Unlock()
	for i := range tm.loadedInputs {
		clear(tm.loadedInputs[i].Data)
		tm.loadedInputs[i].Data = nil
	}
	tm.loadedInputs = nil
	tm.inputLoadNotes = nil
	tm.inputBudgetNotice = ""
	for k, img := range tm.toolImages {
		clear(img.Data)
		delete(tm.toolImages, k)
	}
	tm.toolBindings = nil
}

func budgetLimitNotice(maxImages int, maxBytes int64) string {
	if maxBytes >= 1<<20 && maxBytes%(1<<20) == 0 {
		return fmt.Sprintf("[本轮图片数量或累计体积已达上限（最多 %d 张 / %d MiB），超出部分未附带]", maxImages, maxBytes/(1<<20))
	}
	return fmt.Sprintf("[本轮图片数量或累计体积已达上限（最多 %d 张 / %d bytes），超出部分未附带]", maxImages, maxBytes)
}

func sanitizeLoadError(err error) string {
	if err == nil {
		return ""
	}
	out := mediaURLRegexp.ReplaceAllString(err.Error(), "[REDACTED]")
	out = mediaUserinfoRegexp.ReplaceAllString(out, "[REDACTED]${2}")
	out = mediaSensitiveQueryRegexp.ReplaceAllString(out, "${1}${2}=[REDACTED]")
	out = mediaBearerTokenRegexp.ReplaceAllString(out, "Bearer [REDACTED]")
	out = strings.Join(strings.Fields(out), " ")
	return out
}

func (tm *TurnMedia) ensureInputImagesLoaded(ctx context.Context) ([]LoadedImage, []string, bool, error) {
	if !tm.visionEnabled || len(tm.inputRefs) == 0 || tm.loader == nil {
		return nil, nil, false, nil
	}
	tm.mu.Lock()
	if tm.inputsLoaded {
		imgs := slices.Clone(tm.loadedInputs)
		notes := slices.Clone(tm.inputLoadNotes)
		budgetTrunc := tm.inputBudgetNotice != ""
		tm.mu.Unlock()
		return imgs, notes, budgetTrunc, nil
	}
	refs := slices.Clone(tm.inputRefs)
	maxImages := tm.maxImages
	maxBytes := tm.maxImageBytes
	tm.mu.Unlock()

	var loaded []LoadedImage
	var notes []string
	var loadedBytes int64
	budgetTruncated := false
	for _, ref := range refs {
		if len(loaded) >= maxImages {
			budgetTruncated = true
			break
		}
		if err := ctx.Err(); err != nil {
			return nil, nil, false, err
		}
		img, err := tm.loader(ctx, ref)
		if err != nil {
			if ctx.Err() != nil {
				return nil, nil, false, ctx.Err()
			}
			notes = append(notes, fmt.Sprintf("[图片加载失败: attachment_id=%s, file_name=%s, reason=%s]",
				ref.AttachmentID, ref.FileName, sanitizeLoadError(err)))
			continue
		}
		if len(img.Data) == 0 {
			continue
		}
		if len(loaded)+1 > maxImages || loadedBytes+int64(len(img.Data)) > maxBytes {
			budgetTruncated = true
			continue
		}
		loaded = append(loaded, img)
		loadedBytes += int64(len(img.Data))
	}

	tm.mu.Lock()
	if !tm.inputsLoaded {
		toolCount := len(tm.toolImages)
		var toolBytes int64
		for _, timg := range tm.toolImages {
			toolBytes += int64(len(timg.Data))
		}
		kept := make([]LoadedImage, 0, len(loaded))
		var keptBytes int64
		for _, img := range loaded {
			if len(kept)+toolCount+1 > tm.maxImages || keptBytes+toolBytes+int64(len(img.Data)) > tm.maxImageBytes {
				budgetTruncated = true
				continue
			}
			kept = append(kept, img)
			keptBytes += int64(len(img.Data))
		}
		tm.loadedInputs = kept
		if budgetTruncated {
			notice := budgetLimitNotice(tm.maxImages, tm.maxImageBytes)
			tm.inputBudgetNotice = notice
			notes = append(notes, notice)
		}
		tm.inputLoadNotes = notes
		tm.inputsLoaded = true
	}
	imgs := slices.Clone(tm.loadedInputs)
	outNotes := slices.Clone(tm.inputLoadNotes)
	outBudgetTrunc := tm.inputBudgetNotice != ""
	tm.mu.Unlock()
	return imgs, outNotes, outBudgetTrunc, nil
}

// PrepareRequest builds a request copy with ephemeral ImageParts injected for this call only.
// Original req and req.Messages are never mutated, images are scoped strictly to the current
// user turn, and assistant tool calls remain strictly adjacent to their tool result messages.
func (tm *TurnMedia) PrepareRequest(ctx context.Context, req *ai.Request) (*ai.Request, error) {
	if tm == nil || req == nil || !tm.visionEnabled {
		return req, nil
	}

	tm.mu.Lock()
	hasToolImgs := len(tm.toolBindings) > 0 && len(tm.toolImages) > 0
	hasInputRefs := len(tm.inputRefs) > 0
	maxImages := tm.maxImages
	maxBytes := tm.maxImageBytes
	tm.mu.Unlock()

	if !hasInputRefs && !hasToolImgs {
		return req, nil
	}

	// Always anchor injection to the current turn's RoleUser message. If it is absent
	// (e.g. compacted away), refuse to attach anything rather than misplacing onto history.
	turnUserIdx := -1
	if tm.turnUserText != "" {
		for i := len(req.Messages) - 1; i >= 0; i-- {
			if req.Messages[i].Role == ai.RoleUser && req.Messages[i].Text() == tm.turnUserText {
				turnUserIdx = i
				break
			}
		}
	}
	if turnUserIdx < 0 {
		return req, nil
	}

	inputImgs, inputNotes, budgetNoted, err := tm.ensureInputImagesLoaded(ctx)
	if err != nil {
		return nil, err
	}
	if len(inputImgs) == 0 && len(inputNotes) == 0 && !hasToolImgs {
		return req, nil
	}

	remainingImages := maxImages
	remainingBytes := maxBytes
	outMsgs := make([]ai.Message, 0, len(req.Messages)+2)
	changed := false
	var pendingToolMsgs []ai.Message
	for i, msg := range req.Messages {
		if i == turnUserIdx && (len(inputImgs) > 0 || len(inputNotes) > 0) {
			parts := make([]ai.Part, 0, len(msg.Parts)+len(inputImgs)+len(inputNotes)+1)
			parts = append(parts, msg.Parts...)
			for _, note := range inputNotes {
				parts = append(parts, ai.TextPart{Text: "\n" + note})
			}
			reqTruncated := false
			for _, img := range inputImgs {
				imgSize := int64(len(img.Data))
				if remainingImages < 1 || imgSize > remainingBytes {
					reqTruncated = true
					continue
				}
				parts = append(parts, ai.ImagePart{
					Data:     img.Data,
					MIMEType: img.MIMEType,
				})
				remainingImages--
				remainingBytes -= imgSize
			}
			if reqTruncated && !budgetNoted {
				parts = append(parts, ai.TextPart{Text: "\n" + budgetLimitNotice(maxImages, maxBytes)})
				budgetNoted = true
			}
			outMsgs = append(outMsgs, ai.Message{Role: msg.Role, Parts: parts})
			changed = true
			continue
		}

		outMsgs = append(outMsgs, msg)

		// Only inspect tool results belonging to the current user turn (i > turnUserIdx).
		// Defer injection until the end of any contiguous RoleTool run so all parallel
		// tool results remain strictly adjacent to their assistant tool_calls message.
		if i > turnUserIdx && msg.Role == ai.RoleTool && hasToolImgs {
			pendingToolMsgs = append(pendingToolMsgs, msg)
			if i+1 == len(req.Messages) || req.Messages[i+1].Role != ai.RoleTool {
				imgMsg, ok, truncated := tm.buildToolImagesMessage(pendingToolMsgs, &remainingImages, &remainingBytes, !budgetNoted, maxImages, maxBytes)
				if truncated {
					budgetNoted = true
				}
				if ok {
					outMsgs = append(outMsgs, imgMsg)
					changed = true
				}
				pendingToolMsgs = nil
			}
		}
	}
	if !changed {
		return req, nil
	}

	reqCopy := *req
	reqCopy.Messages = outMsgs
	return &reqCopy, nil
}

func (tm *TurnMedia) buildToolImagesMessage(toolMsgs []ai.Message, remainingImages *int, remainingBytes *int64, emitBudgetNote bool, maxImages int, maxBytes int64) (ai.Message, bool, bool) {
	tm.mu.Lock()
	defer tm.mu.Unlock()

	type boundItem struct {
		toolCallID string
		img        LoadedImage
	}
	seen := make(map[string]bool)
	var items []boundItem

	for _, toolMsg := range toolMsgs {
		for _, raw := range toolMsg.Parts {
			tr, ok := ai.DerefPart(raw).(ai.ToolResultPart)
			if !ok || tr.IsError || tr.ToolCallID == "" {
				continue
			}
			for _, b := range tm.toolBindings {
				if b.ToolCallID != tr.ToolCallID {
					continue
				}
				if b.ToolName != "" && tr.Name != "" && b.ToolName != tr.Name {
					continue
				}
				if b.ResultContent != tr.Content {
					continue
				}
				if seen[b.AttachmentID] {
					continue
				}
				img, exists := tm.toolImages[b.AttachmentID]
				if !exists || len(img.Data) == 0 {
					continue
				}
				seen[b.AttachmentID] = true
				items = append(items, boundItem{toolCallID: tr.ToolCallID, img: img})
			}
		}
	}
	if len(items) == 0 {
		return ai.Message{}, false, false
	}

	kept := make([]boundItem, 0, len(items))
	truncated := false
	for _, it := range items {
		imgSize := int64(len(it.img.Data))
		if *remainingImages < 1 || imgSize > *remainingBytes {
			truncated = true
			continue
		}
		kept = append(kept, it)
		*remainingImages--
		*remainingBytes -= imgSize
	}

	if len(kept) == 0 {
		if truncated && emitBudgetNote {
			return ai.Message{
				Role:  ai.RoleUser,
				Parts: []ai.Part{ai.TextPart{Text: budgetLimitNotice(maxImages, maxBytes)}},
			}, true, true
		}
		return ai.Message{}, false, truncated
	}

	var caption strings.Builder
	caption.WriteString("[系统按本轮授权附加的工具图片输入，仅供当前推理查看，不会写入对话历史]")
	parts := make([]ai.Part, 0, len(kept)+1)
	for _, it := range kept {
		fmt.Fprintf(&caption, "\n- tool_call_id=%s attachment_id=%s file_name=%s mime=%s",
			it.toolCallID, it.img.AttachmentID, it.img.FileName, it.img.MIMEType)
	}
	if truncated && emitBudgetNote {
		caption.WriteByte('\n')
		caption.WriteString(budgetLimitNotice(maxImages, maxBytes))
	}
	parts = append(parts, ai.TextPart{Text: caption.String()})
	for _, it := range kept {
		parts = append(parts, ai.ImagePart{
			Data:     it.img.Data,
			MIMEType: it.img.MIMEType,
		})
	}
	return ai.Message{Role: ai.RoleUser, Parts: parts}, true, truncated
}

type injectedModel struct {
	inner ai.Model
}

type streamingInjectedModel struct {
	*injectedModel
	stream ai.StreamingModel
}

// WrapModel wraps an ai.Model so Generate and GenerateStream share ephemeral
// request-copy image injection without modifying session history.
func WrapModel(model ai.Model) ai.Model {
	if model == nil {
		return nil
	}
	base := &injectedModel{inner: model}
	if sm, ok := model.(ai.StreamingModel); ok {
		return &streamingInjectedModel{injectedModel: base, stream: sm}
	}
	return base
}

func (m *injectedModel) Generate(ctx context.Context, req *ai.Request) (*ai.Response, error) {
	prepared, err := prepareWithContext(ctx, req)
	if err != nil {
		return nil, err
	}
	return m.inner.Generate(ctx, prepared)
}

func (m *streamingInjectedModel) GenerateStream(ctx context.Context, req *ai.Request, onEvent ai.StreamHandler) (*ai.Response, error) {
	prepared, err := prepareWithContext(ctx, req)
	if err != nil {
		return nil, err
	}
	return m.stream.GenerateStream(ctx, prepared, onEvent)
}

func prepareWithContext(ctx context.Context, req *ai.Request) (*ai.Request, error) {
	tm := FromContext(ctx)
	if tm == nil {
		return req, nil
	}
	return tm.PrepareRequest(ctx, req)
}
