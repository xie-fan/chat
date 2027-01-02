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

	mu             sync.Mutex
	inputsLoaded   bool
	loadedInputs   []LoadedImage
	inputLoadNotes []string
	toolImages     map[string]LoadedImage
	toolBindings   []ToolImageBinding
}

// NewTurnMedia constructs per-turn ephemeral image state.
func NewTurnMedia(visionEnabled bool, turnUserText string, inputRefs []ImageRef, loader ImageLoader) *TurnMedia {
	return &TurnMedia{
		visionEnabled: visionEnabled,
		turnUserText:  turnUserText,
		inputRefs:     slices.Clone(inputRefs),
		loader:        loader,
		toolImages:    make(map[string]LoadedImage),
	}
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
func (tm *TurnMedia) AddToolImage(img LoadedImage) {
	if tm == nil || !tm.visionEnabled || img.AttachmentID == "" || len(img.Data) == 0 {
		return
	}
	tm.mu.Lock()
	defer tm.mu.Unlock()
	copied := img
	copied.Data = slices.Clone(img.Data)
	tm.toolImages[img.AttachmentID] = copied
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
	for k, img := range tm.toolImages {
		clear(img.Data)
		delete(tm.toolImages, k)
	}
	tm.toolBindings = nil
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

func (tm *TurnMedia) ensureInputImagesLoaded(ctx context.Context) ([]LoadedImage, []string, error) {
	if !tm.visionEnabled || len(tm.inputRefs) == 0 || tm.loader == nil {
		return nil, nil, nil
	}
	tm.mu.Lock()
	if tm.inputsLoaded {
		imgs := slices.Clone(tm.loadedInputs)
		notes := slices.Clone(tm.inputLoadNotes)
		tm.mu.Unlock()
		return imgs, notes, nil
	}
	refs := slices.Clone(tm.inputRefs)
	tm.mu.Unlock()

	var loaded []LoadedImage
	var notes []string
	for _, ref := range refs {
		if err := ctx.Err(); err != nil {
			return nil, nil, err
		}
		img, err := tm.loader(ctx, ref)
		if err != nil {
			if ctx.Err() != nil {
				return nil, nil, ctx.Err()
			}
			notes = append(notes, fmt.Sprintf("[图片加载失败: attachment_id=%s, file_name=%s, reason=%s]",
				ref.AttachmentID, ref.FileName, sanitizeLoadError(err)))
			continue
		}
		if len(img.Data) == 0 {
			continue
		}
		loaded = append(loaded, img)
	}

	tm.mu.Lock()
	if !tm.inputsLoaded {
		tm.loadedInputs = loaded
		tm.inputLoadNotes = notes
		tm.inputsLoaded = true
	}
	imgs := slices.Clone(tm.loadedInputs)
	outNotes := slices.Clone(tm.inputLoadNotes)
	tm.mu.Unlock()
	return imgs, outNotes, nil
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

	inputImgs, inputNotes, err := tm.ensureInputImagesLoaded(ctx)
	if err != nil {
		return nil, err
	}
	if len(inputImgs) == 0 && len(inputNotes) == 0 && !hasToolImgs {
		return req, nil
	}

	outMsgs := make([]ai.Message, 0, len(req.Messages)+2)
	changed := false
	var pendingToolMsgs []ai.Message
	for i, msg := range req.Messages {
		if i == turnUserIdx && (len(inputImgs) > 0 || len(inputNotes) > 0) {
			parts := make([]ai.Part, 0, len(msg.Parts)+len(inputImgs)+len(inputNotes))
			parts = append(parts, msg.Parts...)
			for _, note := range inputNotes {
				parts = append(parts, ai.TextPart{Text: "\n" + note})
			}
			for _, img := range inputImgs {
				parts = append(parts, ai.ImagePart{
					Data:     img.Data,
					MIMEType: img.MIMEType,
				})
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
				if imgMsg, ok := tm.buildToolImagesMessage(pendingToolMsgs); ok {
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

func (tm *TurnMedia) buildToolImagesMessage(toolMsgs []ai.Message) (ai.Message, bool) {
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
		return ai.Message{}, false
	}

	var caption strings.Builder
	caption.WriteString("[系统按本轮授权附加的工具图片输入，仅供当前推理查看，不会写入对话历史]")
	parts := make([]ai.Part, 0, len(items)+1)
	for _, it := range items {
		fmt.Fprintf(&caption, "\n- tool_call_id=%s attachment_id=%s file_name=%s mime=%s",
			it.toolCallID, it.img.AttachmentID, it.img.FileName, it.img.MIMEType)
	}
	parts = append(parts, ai.TextPart{Text: caption.String()})
	for _, it := range items {
		parts = append(parts, ai.ImagePart{
			Data:     it.img.Data,
			MIMEType: it.img.MIMEType,
		})
	}
	return ai.Message{Role: ai.RoleUser, Parts: parts}, true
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
