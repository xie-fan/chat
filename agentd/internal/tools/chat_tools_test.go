package chattools

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/media"
)

func TestChatToolsAllowlistUUIDValidationAndIsolation(t *testing.T) {
	const (
		inputID    = "11111111-1111-1111-1111-111111111111"
		leaseToken = "pat_tool_test_token"
		svcToken   = "service-token-for-chat-tools-unit-test-123456"
		attImg     = "22222222-2222-2222-2222-222222222222"
		attTxt     = "33333333-3333-3333-3333-333333333333"
		attForeign = "44444444-4444-4444-4444-444444444444"
	)

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{in}/attachments/{att}", func(w http.ResponseWriter, r *http.Request) {
		switch r.PathValue("att") {
		case attImg:
			w.Header().Set("Content-Type", "image/png")
			w.Header().Set("Content-Disposition", "inline; filename*=UTF-8''ui.png")
			_, _ = w.Write([]byte("PNG_BYTES"))
		case attTxt:
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.Header().Set("Content-Disposition", "attachment; filename*=UTF-8''app.log")
			_, _ = w.Write([]byte("line1\nERROR: boom"))
		default:
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte(`{"error":"file not found"}`))
		}
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	plugin := NewChatPlugin(client)

	// Strictly verify allowlist: no local file or command tools.
	var names []string
	var readAttIdx int
	for i, tool := range plugin.Tools {
		name := tool.Definition().Name
		names = append(names, name)
		if name == ToolReadAttachment {
			readAttIdx = i
		}
		if name == "read_file" || name == "write_file" || name == "run_command" || name == "list_dir" {
			t.Fatalf("forbidden host tool exposed: %s", name)
		}
	}
	if len(names) != 3 {
		t.Fatalf("expected 3 allowlisted chat tools, got %v", names)
	}

	readTool := plugin.Tools[readAttIdx]
	scope := &TurnScope{InputID: inputID, LeaseToken: leaseToken}

	// Reject arbitrary URLs and filesystem paths.
	for _, bad := range []string{"https://example.com/a.png", "../../etc/passwd", `C:\Windows\win.ini`} {
		args, _ := json.Marshal(map[string]any{"attachment_id": bad})
		if _, err := readTool.Execute(WithTurnScope(t.Context(), scope), args); err == nil {
			t.Fatalf("expected error for non-UUID attachment_id %q", bad)
		}
	}

	// Unauthorized/foreign attachment returns 404 isolation notice.
	res, err := readTool.Execute(WithTurnScope(t.Context(), scope), json.RawMessage(`{"attachment_id":"`+attForeign+`"}`))
	if err != nil || !strings.Contains(res.Content, "无权访问") {
		t.Fatalf("expected unauthorized notice, got res=%+v err=%v", res, err)
	}

	// Authorized text attachment extracts UTF-8 content.
	res, err = readTool.Execute(WithTurnScope(t.Context(), scope), json.RawMessage(`{"attachment_id":"`+attTxt+`"}`))
	if err != nil || !strings.Contains(res.Content, "ERROR: boom") {
		t.Fatalf("expected text extraction, got res=%+v err=%v", res, err)
	}

	// Image attachment with vision=false reports limitation cleanly.
	ctxNoVision := media.WithTurnMedia(WithTurnScope(t.Context(), scope), media.NewTurnMedia(false, "", nil, nil))
	res, err = readTool.Execute(ctxNoVision, json.RawMessage(`{"attachment_id":"`+attImg+`"}`))
	if err != nil || !strings.Contains(res.Content, "vision=false") {
		t.Fatalf("expected vision=false limitation, got res=%+v err=%v", res, err)
	}

	// Image attachment with vision=true caches into TurnMedia.
	tm := media.NewTurnMedia(true, "", nil, nil)
	defer tm.Close()
	ctxVision := media.WithTurnMedia(WithTurnScope(t.Context(), scope), tm)
	res, err = readTool.Execute(ctxVision, json.RawMessage(`{"attachment_id":"`+attImg+`"}`))
	if err != nil || !strings.Contains(res.Content, attImg) {
		t.Fatalf("expected loaded image notice, got res=%+v err=%v", res, err)
	}
}

func TestReadAttachmentM14UTF8BoundarySplit(t *testing.T) {
	const (
		inputID    = "11111111-1111-1111-1111-111111111111"
		leaseToken = "pat_tool_test_token"
		svcToken   = "service-token-for-chat-tools-unit-test-123456"
		attCJK     = "55555555-5555-5555-5555-555555555555"
	)

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{in}/attachments/{att}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.Header().Set("Content-Disposition", "attachment; filename*=UTF-8''cjk.txt")
		_, _ = w.Write([]byte("你好世界"))
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	readTool := NewChatPlugin(client).Tools[2]
	// 7 bytes slices 1 byte into the 3rd 3-byte rune '世'.
	scope := &TurnScope{InputID: inputID, LeaseToken: leaseToken, MaxTextFileBytes: 7, MaxImageBytes: 100}
	res, err := readTool.Execute(WithTurnScope(t.Context(), scope), json.RawMessage(`{"attachment_id":"`+attCJK+`"}`))
	if err != nil {
		t.Fatalf("unexpected err: %v", err)
	}
	if !strings.Contains(res.Content, "你好") || !strings.Contains(res.Content, "truncated=true") {
		t.Fatalf("expected valid truncated CJK text, got: %s", res.Content)
	}
	if strings.Contains(res.Content, "非 UTF-8") {
		t.Fatalf("must not reject UTF-8 boundary split as binary: %s", res.Content)
	}
}

func TestReadAttachmentM15MultiPageCJKAndLongFilename(t *testing.T) {
	const (
		inputID    = "11111111-1111-1111-1111-111111111111"
		leaseToken = "pat_tool_test_token"
		svcToken   = "service-token-for-chat-tools-unit-test-123456"
		attLong    = "66666666-6666-6666-6666-666666666666"
		attLongFN  = "77777777-7777-7777-7777-777777777777"
	)

	// 7000 CJK chars = 21,000 bytes > 16 KiB maxToolOutputBytes, while < 8000 defaultExtractMaxChars.
	var sb strings.Builder
	for i := range 7000 {
		sb.WriteRune(rune('一' + (i % 64)))
	}
	fullText := sb.String()
	longFileName := strings.Repeat("超长文件名", 4000) + ".txt" // ~60 KB filename

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{in}/attachments/{att}", func(w http.ResponseWriter, r *http.Request) {
		switch r.PathValue("att") {
		case attLong:
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			w.Header().Set("Content-Disposition", "attachment; filename=cjk-long.txt")
			_, _ = w.Write([]byte(fullText))
		case attLongFN:
			w.Header().Set("Content-Type", "text/plain; charset=utf-8")
			_, _ = w.Write([]byte(fullText))
		}
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	readTool := NewChatPlugin(client).Tools[2]
	scope := &TurnScope{InputID: inputID, LeaseToken: leaseToken}

	for _, tc := range []struct {
		name  string
		attID string
		fn    string
	}{
		{name: "normal_filename", attID: attLong, fn: ""},
		{name: "huge_utf8_filename", attID: attLongFN, fn: longFileName},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var reassembled strings.Builder
			offset := 0
			pages := 0
			for {
				pages++
				if pages > 10 {
					t.Fatalf("too many pagination steps")
				}
				args, _ := json.Marshal(map[string]any{
					"attachment_id": tc.attID,
					"file_name":     tc.fn,
					"offset_chars":  offset,
					"max_chars":     8000,
				})
				res, err := readTool.Execute(WithTurnScope(t.Context(), scope), args)
				if err != nil {
					t.Fatalf("page %d err=%v", pages, err)
				}
				if len(res.Content) > maxToolOutputBytes {
					t.Fatalf("page %d exceeded maxToolOutputBytes: %d", pages, len(res.Content))
				}
				if !utf8.ValidString(res.Content) {
					t.Fatalf("page %d invalid UTF-8", pages)
				}
				_, body, ok := strings.Cut(res.Content, "）：\n")
				if !ok {
					t.Fatalf("page %d missing header delimiter: %s", pages, res.Content)
				}
				if idx := strings.Index(body, "\n[内容未完，可传入 offset_chars="); idx >= 0 {
					textPart := body[:idx]
					footer := body[idx:]
					reassembled.WriteString(textPart)
					after, found := strings.CutPrefix(footer, "\n[内容未完，可传入 offset_chars=")
					if !found {
						t.Fatalf("unexpected footer: %q", footer)
					}
					numStr, ok := strings.CutSuffix(after, " 继续读取]")
					if !ok {
						t.Fatalf("clipped pagination footer: %q", footer)
					}
					nextOffset, err := strconv.Atoi(numStr)
					if err != nil || nextOffset <= offset {
						t.Fatalf("invalid nextOffset=%q err=%v", numStr, err)
					}
					offset = nextOffset
				} else {
					reassembled.WriteString(body)
					break
				}
			}
			if reassembled.String() != fullText {
				t.Fatalf("concatenated text mismatch: got runes=%d want runes=%d",
					utf8.RuneCountInString(reassembled.String()), utf8.RuneCountInString(fullText))
			}
		})
	}
}

func TestReadAttachmentM19TurnImageBudget(t *testing.T) {
	const (
		inputID    = "11111111-1111-1111-1111-111111111111"
		leaseToken = "pat_tool_test_token"
		svcToken   = "service-token-for-chat-tools-unit-test-123456"
		attImg1    = "88888888-8888-8888-8888-888888888888"
		attImg2    = "99999999-9999-9999-9999-999999999999"
	)

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{in}/attachments/{att}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "image/png")
		_, _ = w.Write([]byte("PNGDATA12345")) // 12 bytes
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	plugin := NewChatPlugin(client)
	readTool := plugin.Tools[2]
	scope := &TurnScope{InputID: inputID, LeaseToken: leaseToken}

	tm := media.NewTurnMedia(true, "", nil, nil).WithBudget(2, 16)
	defer tm.Close()
	ctx := media.WithTurnMedia(WithTurnScope(t.Context(), scope), tm)

	// First 12-byte image fits within 16-byte turn budget.
	res1, err := readTool.Execute(ctx, json.RawMessage(fmt.Sprintf(`{"attachment_id":%q}`, attImg1)))
	if err != nil || !strings.HasPrefix(res1.Content, loadedImageResultPrefix) {
		t.Fatalf("expected first image to load, got res=%+v err=%v", res1, err)
	}
	// Second 12-byte image brings total to 24 > 16 bytes -> rejected cleanly with Chinese budget notice.
	res2, err := readTool.Execute(ctx, json.RawMessage(fmt.Sprintf(`{"attachment_id":%q}`, attImg2)))
	if err != nil {
		t.Fatalf("unexpected err: %v", err)
	}
	if strings.HasPrefix(res2.Content, loadedImageResultPrefix) || !strings.Contains(res2.Content, "已达上限") {
		t.Fatalf("expected Chinese turn budget limit explanation, got: %s", res2.Content)
	}

	// Ensure AfterTool hook does not bind an uncached/over-budget result.
	if err := plugin.Hooks.AfterTool(ctx, &agent.AfterToolEvent{}); err != nil {
		t.Fatalf("AfterTool unexpected err: %v", err)
	}
}
