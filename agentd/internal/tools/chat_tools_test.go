package chattools

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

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
