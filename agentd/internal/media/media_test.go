package media

import (
	"archive/zip"
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"github.com/xie-fan/agent/ai"
)

type spyStreamingModel struct {
	lastReq *ai.Request
}

func (s *spyStreamingModel) Generate(_ context.Context, req *ai.Request) (*ai.Response, error) {
	s.lastReq = req
	return &ai.Response{Message: ai.AssistantParts(ai.TextPart{Text: "ok"}), StopReason: ai.StopReasonStop}, nil
}

func (s *spyStreamingModel) GenerateStream(_ context.Context, req *ai.Request, _ ai.StreamHandler) (*ai.Response, error) {
	s.lastReq = req
	return &ai.Response{Message: ai.AssistantParts(ai.TextPart{Text: "ok-stream"}), StopReason: ai.StopReasonStop}, nil
}

func TestWrapModelInjectsCopyOnlyAndPreservesToolAdjacency(t *testing.T) {
	spy := &spyStreamingModel{}
	wrapped := WrapModel(spy)
	sm, ok := wrapped.(ai.StreamingModel)
	if !ok {
		t.Fatal("wrapped model must preserve ai.StreamingModel")
	}

	userText := "请看这两张图"
	tm := NewTurnMedia(true, userText, []ImageRef{{
		AttachmentID: "att-input",
		FileName:     "shot.png",
		MIMEType:     "image/png",
	}}, func(_ context.Context, ref ImageRef) (LoadedImage, error) {
		return LoadedImage{
			AttachmentID: ref.AttachmentID,
			FileName:     ref.FileName,
			MIMEType:     "image/png",
			Data:         []byte("PNGDATA1"),
		}, nil
	})
	defer tm.Close()

	tm.AddToolImage(LoadedImage{
		AttachmentID: "att-tool",
		FileName:     "fetched.jpg",
		MIMEType:     "image/jpeg",
		Data:         []byte("JPGDATA2"),
	})
	tm.BindToolCall(ToolImageBinding{
		ToolCallID:    "call_1",
		ToolName:      "read_attachment",
		AttachmentID:  "att-tool",
		ResultContent: "loaded",
	})

	origReq := &ai.Request{
		Messages: []ai.Message{
			ai.UserText(userText),
			ai.AssistantParts(ai.ToolCallPart{ID: "call_1", Name: "read_attachment", Arguments: []byte(`{"attachment_id":"att-tool"}`)}),
			ai.ToolResults(ai.ToolResultPart{ToolCallID: "call_1", Name: "read_attachment", Content: "loaded"}),
		},
	}

	ctx := WithTurnMedia(t.Context(), tm)
	for _, stream := range []bool{false, true} {
		var err error
		if stream {
			_, err = sm.GenerateStream(ctx, origReq, nil)
		} else {
			_, err = wrapped.Generate(ctx, origReq)
		}
		if err != nil {
			t.Fatalf("stream=%v err=%v", stream, err)
		}

		// Original request must never be mutated.
		if len(origReq.Messages) != 3 || len(origReq.Messages[0].Parts) != 1 {
			t.Fatalf("original request mutated: %+v", origReq.Messages)
		}

		// Copy must have: User(+Image) -> Assistant(ToolCall) -> Tool(ToolResult) -> User(ToolImage).
		got := spy.lastReq.Messages
		if len(got) != 4 {
			t.Fatalf("stream=%v expected 4 messages, got %d", stream, len(got))
		}
		if got[0].Role != ai.RoleUser || len(got[0].Parts) != 2 {
			t.Fatalf("turn user message missing injected image: %+v", got[0])
		}
		if got[1].Role != ai.RoleAssistant || got[2].Role != ai.RoleTool {
			t.Fatalf("assistant tool call and tool result must remain strictly adjacent: %v -> %v", got[1].Role, got[2].Role)
		}
		if got[3].Role != ai.RoleUser || len(got[3].Parts) != 2 {
			t.Fatalf("expected synthetic user image message immediately after tool result: %+v", got[3])
		}
		imgPart, ok := got[3].Parts[1].(ai.ImagePart)
		if !ok || string(imgPart.Data) != "JPGDATA2" || imgPart.MIMEType != "image/jpeg" {
			t.Fatalf("unexpected tool image part: %+v", got[3].Parts[1])
		}
	}
}

func TestExtractAttachmentScopeAndPagination(t *testing.T) {
	// Raster image.
	img := ExtractAttachment("a.png", "image/png", []byte("\x89PNG\r\n\x1a\n"), false, 0, 100)
	if img.Kind != KindImage || img.MIMEType != "image/png" {
		t.Fatalf("expected KindImage, got %+v", img)
	}

	// Plain UTF-8 text with pagination.
	txt := ExtractAttachment("notes.md", "text/markdown", []byte("你好世界ABCDEF"), false, 2, 4)
	if txt.Kind != KindText || txt.Text != "世界AB" || txt.TotalRunes != 10 || !txt.Truncated {
		t.Fatalf("unexpected text slice: %+v", txt)
	}

	// Binary NUL bytes disguised as .txt must be rejected.
	bin := ExtractAttachment("fake.txt", "text/plain", []byte("abc\x00def"), false, 0, 100)
	if bin.Kind != KindUnsupported {
		t.Fatalf("expected KindUnsupported for NUL binary, got %+v", bin)
	}

	// PDF must return explicit limitation notice.
	pdf := ExtractAttachment("spec.pdf", "application/pdf", []byte("%PDF-1.7"), false, 0, 100)
	if pdf.Kind != KindUnsupported || pdf.Notice == "" {
		t.Fatalf("expected explicit unsupported notice for PDF, got %+v", pdf)
	}

	// Minimal valid DOCX container.
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	w, err := zw.Create("word/document.xml")
	if err != nil {
		t.Fatal(err)
	}
	_, _ = w.Write([]byte(`<w:document><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p><w:p><w:r><w:t>世界</w:t></w:r></w:p></w:body></w:document>`))
	_ = zw.Close()

	docx := ExtractAttachment("report.docx", docxMIMEType, buf.Bytes(), false, 0, 100)
	if docx.Kind != KindText || docx.Text != "Hello\n世界" {
		t.Fatalf("unexpected docx extraction: %+v", docx)
	}
}

func TestPrepareRequestRepeatedToolCallIDsAcrossTurnsAndSteps(t *testing.T) {
	const (
		turn2User = "[消息元数据 message_id=t2] 对比两张图"
		resA      = "已按本轮授权加载图片附件：attachment_id=att-a"
		resB      = "已按本轮授权加载图片附件：attachment_id=att-b"
	)

	// Current turn has NO input images — only tool-loaded images.
	tm := NewTurnMedia(true, turn2User, nil, nil)
	defer tm.Close()
	tm.AddToolImage(LoadedImage{AttachmentID: "att-a", FileName: "a.png", MIMEType: "image/png", Data: []byte("IMGA")})
	tm.AddToolImage(LoadedImage{AttachmentID: "att-b", FileName: "b.png", MIMEType: "image/png", Data: []byte("IMGB")})
	tm.BindToolCall(ToolImageBinding{ToolCallID: "call_0", ToolName: "read_attachment", AttachmentID: "att-a", ResultContent: resA})
	tm.BindToolCall(ToolImageBinding{ToolCallID: "call_0", ToolName: "read_attachment", AttachmentID: "att-b", ResultContent: resB})

	req := &ai.Request{
		Messages: []ai.Message{
			// Previous turn in history reusing the exact same call_0/call_1 IDs (and even same result text).
			ai.UserText("[消息元数据 message_id=t1] 上一轮"),
			ai.AssistantParts(
				ai.ToolCallPart{ID: "call_0", Name: "read_attachment", Arguments: []byte(`{"attachment_id":"att-a"}`)},
				ai.ToolCallPart{ID: "call_1", Name: "search_messages", Arguments: []byte(`{"query":"q"}`)},
			),
			ai.ToolResults(
				ai.ToolResultPart{ToolCallID: "call_0", Name: "read_attachment", Content: resA},
				ai.ToolResultPart{ToolCallID: "call_1", Name: "search_messages", Content: "old search"},
			),
			ai.AssistantParts(ai.TextPart{Text: "上一轮回复"}),

			// Current turn: 3 steps reusing call_0 across steps (att-a, att-b, then non-image search).
			ai.UserText(turn2User),
			ai.AssistantParts(
				ai.ToolCallPart{ID: "call_0", Name: "read_attachment", Arguments: []byte(`{"attachment_id":"att-a"}`)},
				ai.ToolCallPart{ID: "call_1", Name: "search_messages", Arguments: []byte(`{"query":"s1"}`)},
			),
			ai.ToolResults(
				ai.ToolResultPart{ToolCallID: "call_0", Name: "read_attachment", Content: resA},
				ai.ToolResultPart{ToolCallID: "call_1", Name: "search_messages", Content: "s1 ok"},
			),
			ai.AssistantParts(
				ai.ToolCallPart{ID: "call_0", Name: "read_attachment", Arguments: []byte(`{"attachment_id":"att-b"}`)},
				ai.ToolCallPart{ID: "call_1", Name: "search_messages", Arguments: []byte(`{"query":"s2"}`)},
			),
			ai.ToolResults(
				ai.ToolResultPart{ToolCallID: "call_0", Name: "read_attachment", Content: resB},
				ai.ToolResultPart{ToolCallID: "call_1", Name: "search_messages", Content: "s2 ok"},
			),
			ai.AssistantParts(
				ai.ToolCallPart{ID: "call_0", Name: "search_messages", Arguments: []byte(`{"query":"s3"}`)},
			),
			ai.ToolResults(
				ai.ToolResultPart{ToolCallID: "call_0", Name: "search_messages", Content: "s3 ok"},
			),
		},
	}

	got, err := tm.PrepareRequest(t.Context(), req)
	if err != nil {
		t.Fatal(err)
	}
	if len(req.Messages) != 11 {
		t.Fatalf("original request mutated: len=%d", len(req.Messages))
	}

	// Collect indices and payloads of all injected image messages.
	var imgIndices []int
	var imgPayloads []string
	for i, msg := range got.Messages {
		for _, p := range msg.Parts {
			if ip, ok := ai.DerefPart(p).(ai.ImagePart); ok {
				imgIndices = append(imgIndices, i)
				imgPayloads = append(imgPayloads, string(ip.Data))
			}
		}
	}
	// Expected: ONLY after Turn 2 Step 1 RoleTool (index 7) and Turn 2 Step 2 RoleTool (index 10).
	// Turn 1 RoleTool (index 2) and Turn 2 Step 3 search_messages(call_0) must NOT receive images.
	if len(imgIndices) != 2 || imgIndices[0] != 7 || imgIndices[1] != 10 {
		t.Fatalf("unexpected injected image indices: got %v (payloads=%v)", imgIndices, imgPayloads)
	}
	if imgPayloads[0] != "IMGA" || imgPayloads[1] != "IMGB" {
		t.Fatalf("tool images cross-contaminated across steps: %v", imgPayloads)
	}
	// Verify tool call/result adjacency right before each injected image message.
	for _, idx := range imgIndices {
		if got.Messages[idx-2].Role != ai.RoleAssistant || got.Messages[idx-1].Role != ai.RoleTool {
			t.Fatalf("broken tool adjacency before index %d: %v -> %v", idx, got.Messages[idx-2].Role, got.Messages[idx-1].Role)
		}
	}

	// When the current turn's user message is missing (e.g. compacted away), inject nothing.
	compactedReq := &ai.Request{Messages: req.Messages[:4]}
	gotCompacted, err := tm.PrepareRequest(t.Context(), compactedReq)
	if err != nil {
		t.Fatal(err)
	}
	if gotCompacted != compactedReq || len(gotCompacted.Messages) != 4 {
		t.Fatalf("missing current turn must not inject images onto earlier turns: len=%d", len(gotCompacted.Messages))
	}
}

func TestPrepareRequestSanitizesImageLoadErrorNotes(t *testing.T) {
	const userText = "看图"
	tm := NewTurnMedia(true, userText, []ImageRef{
		{AttachmentID: "att-url", FileName: "a.png", MIMEType: "image/png"},
		{AttachmentID: "att-status", FileName: "b.png", MIMEType: "image/png"},
	}, func(_ context.Context, ref ImageRef) (LoadedImage, error) {
		if ref.AttachmentID == "att-url" {
			return LoadedImage{}, errors.New(`Get "https://svc:pw@10.0.0.5:8080/internal/agent/inputs/in-1/attachments/att-url?token=secret123": HTTP 502 Bad Gateway (Authorization: Bearer tok-999)`)
		}
		return LoadedImage{}, errors.New("chatapi error (status=404, code=not_found): attachment not found")
	})
	defer tm.Close()

	req := &ai.Request{Messages: []ai.Message{ai.UserText(userText)}}
	got, err := tm.PrepareRequest(t.Context(), req)
	if err != nil {
		t.Fatal(err)
	}
	if len(got.Messages) != 1 {
		t.Fatalf("expected 1 message, got %d", len(got.Messages))
	}
	combined := got.Messages[0].Text()
	for _, forbidden := range []string{"10.0.0.5", "svc", "pw", "secret123", "tok-999", "https://"} {
		if strings.Contains(combined, forbidden) {
			t.Fatalf("prompt note leaked %q: %s", forbidden, combined)
		}
	}
	for _, keep := range []string{"attachment_id=att-url", "HTTP 502 Bad Gateway", "attachment_id=att-status", "status=404, code=not_found"} {
		if !strings.Contains(combined, keep) {
			t.Fatalf("prompt note missing safe summary %q: %s", keep, combined)
		}
	}
}
