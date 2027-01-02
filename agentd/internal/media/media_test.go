package media

import (
	"archive/zip"
	"bytes"
	"context"
	"errors"
	"fmt"
	"strings"
	"testing"
	"unicode/utf8"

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

func TestExtractAttachmentTruncatedUTF8Boundary(t *testing.T) {
	// 3-byte CJK runes + 4-byte emoji cut 1, 2, or 3 bytes into the final rune.
	full := []byte("中文测试😀")
	for _, cut := range []int{len("中文") + 1, len("中文") + 2, len("中文测试") + 1, len("中文测试") + 2, len("中文测试") + 3} {
		res := ExtractAttachment("note.txt", "text/plain", full[:cut], true, 0, 100)
		if res.Kind != KindText || !res.Truncated {
			t.Fatalf("cut=%d expected KindText with Truncated=true, got %+v", cut, res)
		}
		if !utf8.ValidString(res.Text) || res.Text == "" {
			t.Fatalf("cut=%d expected valid non-empty UTF-8, got %+v", cut, res)
		}
	}

	// Non-truncated input with trailing incomplete UTF-8 must still be rejected.
	nonTrunc := ExtractAttachment("note.txt", "text/plain", full[:len("中文")+1], false, 0, 100)
	if nonTrunc.Kind != KindUnsupported {
		t.Fatalf("expected KindUnsupported when downloadTruncated=false, got %+v", nonTrunc)
	}

	// Mid-stream invalid UTF-8 must NOT be masked even when downloadTruncated=true.
	for _, bad := range [][]byte{
		[]byte("中\xff文\xe4\xb8"),
		[]byte("中\xe4\x20\xe4\xb8"),
		[]byte("abc\x80\x80\x80\x80"),
	} {
		res := ExtractAttachment("bad.txt", "text/plain", bad, true, 0, 100)
		if res.Kind != KindUnsupported {
			t.Fatalf("expected KindUnsupported for mid-stream invalid UTF-8 %x, got %+v", bad, res)
		}
	}
}

func TestExtractAttachmentWithinBytesExactCJKPagination(t *testing.T) {
	const totalChars = 100
	orig := strings.Repeat("汉", totalChars)
	var reassembled strings.Builder
	offset := 0
	for {
		res := ExtractAttachmentWithinBytes("cjk.txt", "text/plain", []byte(orig), false, offset, 8000, 16)
		if res.Kind != KindText {
			t.Fatalf("unexpected kind at offset=%d: %+v", offset, res)
		}
		if len(res.Text) > 16 {
			t.Fatalf("page exceeded 16 bytes: %d", len(res.Text))
		}
		if res.Returned != utf8.RuneCountInString(res.Text) || res.Returned == 0 {
			t.Fatalf("inconsistent Returned=%d runes=%d", res.Returned, utf8.RuneCountInString(res.Text))
		}
		reassembled.WriteString(res.Text)
		offset = res.OffsetRunes + res.Returned
		if offset >= res.TotalRunes {
			if res.Truncated {
				t.Fatalf("final page must not report Truncated=true: %+v", res)
			}
			break
		}
		if !res.Truncated {
			t.Fatalf("non-final page must report Truncated=true: %+v", res)
		}
	}
	if reassembled.String() != orig {
		t.Fatalf("reassembled mismatch: got len=%d want len=%d", reassembled.Len(), len(orig))
	}
}

func TestExtractAttachmentDocxSkipsTrackedChangesAndFieldInstructions(t *testing.T) {
	var buf bytes.Buffer
	zw := zip.NewWriter(&buf)
	w, err := zw.Create("word/document.xml")
	if err != nil {
		t.Fatal(err)
	}
	docXML := `<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>` +
		`<w:p><w:r><w:t>Keep1</w:t></w:r>` +
		`<w:del><w:r><w:delText>DeletedByWrapper</w:delText><w:tab/></w:r></w:del>` +
		`<w:r><w:delText>DeletedDirect</w:delText></w:r>` +
		`<w:r><w:instrText> HYPERLINK "https://evil.invalid" </w:instrText></w:r>` +
		`<w:moveFrom><w:r><w:t>MovedOld</w:t></w:r></w:moveFrom>` +
		`<w:moveTo><w:r><w:t>MovedNew</w:t></w:r></w:moveTo>` +
		`<w:r><w:tab/><w:t>Tail</w:t></w:r></w:p>` +
		`<w:p><w:r><w:t>Line2</w:t><w:br/><w:t>Line3</w:t></w:r></w:p>` +
		`</w:body></w:document>`
	_, _ = w.Write([]byte(docXML))
	_ = zw.Close()

	res := ExtractAttachment("tracked.docx", docxMIMEType, buf.Bytes(), false, 0, 1000)
	if res.Kind != KindText {
		t.Fatalf("expected KindText, got %+v", res)
	}
	for _, forbidden := range []string{"DeletedByWrapper", "DeletedDirect", "HYPERLINK", "evil.invalid", "MovedOld"} {
		if strings.Contains(res.Text, forbidden) {
			t.Fatalf("docx leaked non-body text %q: %q", forbidden, res.Text)
		}
	}
	want := "Keep1MovedNew\tTail\nLine2\nLine3"
	if res.Text != want {
		t.Fatalf("unexpected docx text:\n got: %q\nwant: %q", res.Text, want)
	}
}

func TestTurnMediaImageBudgetEnforcement(t *testing.T) {
	// 1. Default constants check: 16 images / 32 MiB; verify input truncation + single Chinese note.
	const userText = "检查所有图片"
	var refs []ImageRef
	for i := range 20 {
		refs = append(refs, ImageRef{
			AttachmentID: fmt.Sprintf("in-%d", i),
			FileName:     fmt.Sprintf("%d.png", i),
			MIMEType:     "image/png",
		})
	}
	tm := NewTurnMedia(true, userText, refs, func(_ context.Context, ref ImageRef) (LoadedImage, error) {
		return LoadedImage{
			AttachmentID: ref.AttachmentID,
			FileName:     ref.FileName,
			MIMEType:     ref.MIMEType,
			Data:         []byte("IMG"),
		}, nil
	})
	defer tm.Close()

	req := &ai.Request{Messages: []ai.Message{ai.UserText(userText)}}
	got, err := tm.PrepareRequest(t.Context(), req)
	if err != nil {
		t.Fatal(err)
	}
	imgCount := 0
	for _, p := range got.Messages[0].Parts {
		if _, ok := ai.DerefPart(p).(ai.ImagePart); ok {
			imgCount++
		}
	}
	if imgCount != defaultMaxTurnImages {
		t.Fatalf("expected %d input images under default budget, got %d", defaultMaxTurnImages, imgCount)
	}
	if !strings.Contains(got.Messages[0].Text(), "已达上限") {
		t.Fatalf("expected Chinese truncation note, got %q", got.Messages[0].Text())
	}

	// 2. AddToolImage replaces existing AttachmentID byte delta cleanly without double-counting,
	//    and rejects additions exceeding count or byte budget.
	tm2 := NewTurnMedia(true, userText, nil, nil).WithBudget(2, 10)
	defer tm2.Close()

	if !tm2.AddToolImage(LoadedImage{AttachmentID: "a", FileName: "a.png", MIMEType: "image/png", Data: []byte("123456")}) {
		t.Fatal("first image (6/10 bytes) should succeed")
	}
	// Replace "a" with 8 bytes (total = 8 <= 10; naive double-count would compute 6+8=14 > 10).
	if !tm2.AddToolImage(LoadedImage{AttachmentID: "a", FileName: "a.png", MIMEType: "image/png", Data: []byte("12345678")}) {
		t.Fatal("replacing existing AttachmentID within 10-byte budget should succeed")
	}
	// Adding "b" with 3 bytes -> 8+3=11 > 10 must be rejected.
	if tm2.AddToolImage(LoadedImage{AttachmentID: "b", FileName: "b.png", MIMEType: "image/png", Data: []byte("123")}) {
		t.Fatal("adding image exceeding byte budget must return false")
	}
	// Adding "b" with 2 bytes -> 8+2=10 <= 10 succeeds.
	if !tm2.AddToolImage(LoadedImage{AttachmentID: "b", FileName: "b.png", MIMEType: "image/png", Data: []byte("12")}) {
		t.Fatal("adding image fitting remaining 2-byte budget should succeed")
	}
	// Adding "c" with 1 byte -> count=3 > 2 must be rejected.
	if tm2.AddToolImage(LoadedImage{AttachmentID: "c", FileName: "c.png", MIMEType: "image/png", Data: []byte("1")}) {
		t.Fatal("adding image exceeding count budget must return false")
	}

	// 3. PrepareRequest enforces per-request budget across repeated bindings in multiple steps.
	tm2.BindToolCall(ToolImageBinding{ToolCallID: "call_1", ToolName: "read_attachment", AttachmentID: "a", ResultContent: "ok-a"})
	tm2.BindToolCall(ToolImageBinding{ToolCallID: "call_2", ToolName: "read_attachment", AttachmentID: "a", ResultContent: "ok-a2"})
	reqSteps := &ai.Request{
		Messages: []ai.Message{
			ai.UserText(userText),
			ai.AssistantParts(ai.ToolCallPart{ID: "call_1", Name: "read_attachment"}),
			ai.ToolResults(ai.ToolResultPart{ToolCallID: "call_1", Name: "read_attachment", Content: "ok-a"}),
			ai.AssistantParts(ai.ToolCallPart{ID: "call_2", Name: "read_attachment"}),
			ai.ToolResults(ai.ToolResultPart{ToolCallID: "call_2", Name: "read_attachment", Content: "ok-a2"}),
		},
	}
	gotSteps, err := tm2.PrepareRequest(t.Context(), reqSteps)
	if err != nil {
		t.Fatal(err)
	}
	injectedParts := 0
	injectedBytes := 0
	truncNotes := 0
	for _, m := range gotSteps.Messages {
		if strings.Contains(m.Text(), "已达上限") {
			truncNotes++
		}
		for _, p := range m.Parts {
			if ip, ok := ai.DerefPart(p).(ai.ImagePart); ok {
				injectedParts++
				injectedBytes += len(ip.Data)
			}
		}
	}
	if injectedParts != 1 || injectedBytes != 8 {
		t.Fatalf("expected 1 injected image (8 bytes) across steps, got %d (%d bytes)", injectedParts, injectedBytes)
	}
	if truncNotes != 1 {
		t.Fatalf("expected exactly 1 Chinese truncation note in request, got %d", truncNotes)
	}
}
