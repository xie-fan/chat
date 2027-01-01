package runner

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/xie-fan/agent/ai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/config"
	"github.com/xie-fan/chat/agentd/internal/models"
)

const (
	testSvcToken = "test-service-token-at-least-32-characters-long"
	testOwnerA   = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
	testOwnerB   = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"
	testAgentA   = "11111111-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
	testAgentB   = "11111111-bbbb-bbbb-bbbb-bbbbbbbbbbbb"
	testDMA      = "22222222-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
	testDMB      = "22222222-bbbb-bbbb-bbbb-bbbbbbbbbbbb"
)

type mockOwnerState struct {
	ownerID             string
	agentUserID         string
	dmID                string
	displayName         string
	persona             string
	historyVersion      int64
	lastHistorySeq      int64
	compactedThroughSeq int64
	checkpoint          *chatapi.CheckpointPayload
	history             []chatapi.HistoryRecordView
	models              chatapi.ClaimModelsView
	activeInputID       string
}

type mockInputItem struct {
	id                string
	ownerID           string
	seq               int64
	sourceKind        string
	messageID         *string
	messages          []chatapi.InternalMessageView
	deviceEvent       *chatapi.ClaimDeviceEventView
	referencedTasks   []chatapi.MessageTaskLinkView
	status            string // pending | claimed | done | failed
	leaseToken        string
	finishedToken     string
	attempt           int32
	claimedAt         time.Time
	expiresAt         time.Time
	finishResp        *chatapi.FinishResp
	failResp          *chatapi.FailResp
	finishFailOnCalls int // commit then return 503 for first N finish calls
	finishCalls       int
}

type mockAttachment struct {
	ownerID  string
	fileName string
	mime     string
	data     []byte
}

type mockChatServer struct {
	mu          sync.Mutex
	handler     http.Handler
	server      *httptest.Server
	instanceID  string
	epoch       int64
	leaseTTL    time.Duration
	owners      map[string]*mockOwnerState
	inputs      []*mockInputItem
	inputsByID  map[string]*mockInputItem
	messages    map[string]chatapi.InternalMessageView
	msgOwners   map[string]string
	attachments map[string]mockAttachment
	transcripts map[string]chatapi.SaveTranscriptReq
	replies     map[string][]string
	usage       []chatapi.UsageRecordIn

	hostsByOwner   map[string][]chatapi.PersonalAgentHostView
	tasksByID      map[string]chatapi.TaskView
	opsByID        map[string]chatapi.OperateTaskReq
	opsByInput     map[string][]chatapi.TaskOperationView
	operateCalls   atomic.Int64
	reconcileCalls atomic.Int64
	lastReconcile  chatapi.ReconcileOperationReq

	renewCount       atomic.Int64
	revokeOnRenewAt  int64
	renewHang        bool
	renewExpiredResp bool
}

func newMockChatServer(t *testing.T, leaseTTL time.Duration) *mockChatServer {
	t.Helper()
	if leaseTTL <= 0 {
		leaseTTL = 30 * time.Second
	}
	m := &mockChatServer{
		instanceID:   "99999999-9999-9999-9999-999999999999",
		epoch:        1,
		leaseTTL:     leaseTTL,
		owners:       make(map[string]*mockOwnerState),
		inputsByID:   make(map[string]*mockInputItem),
		messages:     make(map[string]chatapi.InternalMessageView),
		msgOwners:    make(map[string]string),
		attachments:  make(map[string]mockAttachment),
		transcripts:  make(map[string]chatapi.SaveTranscriptReq),
		replies:      make(map[string][]string),
		hostsByOwner: make(map[string][]chatapi.PersonalAgentHostView),
		tasksByID:    make(map[string]chatapi.TaskView),
		opsByID:      make(map[string]chatapi.OperateTaskReq),
		opsByInput:   make(map[string][]chatapi.TaskOperationView),
	}

	mux := http.NewServeMux()
	mux.HandleFunc("POST /internal/agent/claim", m.handleClaim)
	mux.HandleFunc("GET /internal/agent/inputs/{id}", m.handleGetInput)
	mux.HandleFunc("POST /internal/agent/inputs/{id}/renew", m.handleRenew)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/context", m.handleContext)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/hosts", m.handleHosts)
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/operate", m.handleOperateTask)
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/reconcile", m.handleReconcileTask)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks", m.handleListTasks)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks/{tid}", m.handleGetTask)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/messages/search", m.handleSearch)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/messages/{mid}", m.handleGetMessage)
	mux.HandleFunc("PUT /internal/agent/inputs/{id}/messages/{mid}/transcript", m.handleSaveTranscript)
	mux.HandleFunc("GET /internal/agent/inputs/{id}/attachments/{att}", m.handleAttachment)
	mux.HandleFunc("POST /internal/agent/inputs/{id}/finish", m.handleFinish)
	mux.HandleFunc("POST /internal/agent/inputs/{id}/fail", m.handleFail)

	m.handler = mux
	m.server = httptest.NewServer(mux)
	t.Cleanup(func() {
		m.mu.Lock()
		srv := m.server
		m.server = nil
		m.mu.Unlock()
		if srv != nil {
			srv.Close()
		}
	})
	return m
}

// restartServer closes the active httptest.Server (draining any stale in-flight requests from
// a stopped runner) and rebinds a fresh listener reusing the exact same handler and persisted state.
func (m *mockChatServer) restartServer(t *testing.T) {
	t.Helper()
	m.mu.Lock()
	old := m.server
	m.mu.Unlock()
	if old != nil {
		old.Close()
	}
	next := httptest.NewServer(m.handler)
	m.mu.Lock()
	m.server = next
	m.mu.Unlock()
}

func (m *mockChatServer) url() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.server.URL
}

func (m *mockChatServer) addOwner(ownerID, agentID, dmID, persona string, models chatapi.ClaimModelsView) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.owners[ownerID] = &mockOwnerState{
		ownerID:     ownerID,
		agentUserID: agentID,
		dmID:        dmID,
		displayName: "小助",
		persona:     persona,
		models:      models,
	}
}

func (m *mockChatServer) setOwnerModels(ownerID string, models chatapi.ClaimModelsView) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.owners[ownerID].models = models
}

func (m *mockChatServer) putAttachment(ownerID, attID, fileName, mime string, data []byte) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.attachments[attID] = mockAttachment{ownerID: ownerID, fileName: fileName, mime: mime, data: slices.Clone(data)}
}

func (m *mockChatServer) enqueueInput(ownerID, inputID, sourceKind string, msgs []chatapi.InternalMessageView, finishFailCalls int) {
	m.mu.Lock()
	defer m.mu.Unlock()
	var msgID *string
	for _, msg := range msgs {
		m.messages[msg.ID] = msg
		m.msgOwners[msg.ID] = ownerID
	}
	if len(msgs) > 0 {
		id := msgs[len(msgs)-1].ID
		msgID = &id
	}
	item := &mockInputItem{
		id:                inputID,
		ownerID:           ownerID,
		seq:               int64(len(m.inputs) + 1),
		sourceKind:        sourceKind,
		messageID:         msgID,
		messages:          slices.Clone(msgs),
		status:            "pending",
		finishFailOnCalls: finishFailCalls,
	}
	m.inputs = append(m.inputs, item)
	m.inputsByID[inputID] = item
}

func (m *mockChatServer) checkServiceAuth(w http.ResponseWriter, r *http.Request) bool {
	if r.Header.Get("Authorization") != "Bearer "+testSvcToken {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "unauthorized"})
		return false
	}
	return true
}

func (m *mockChatServer) checkLeaseLocked(inputID, token string) (*mockInputItem, *mockOwnerState, int, string) {
	item := m.inputsByID[inputID]
	if item == nil {
		return nil, nil, http.StatusNotFound, "not_found"
	}
	if item.status != "claimed" || item.leaseToken == "" {
		return item, m.owners[item.ownerID], http.StatusConflict, "lease_not_active"
	}
	if item.leaseToken != token {
		return item, m.owners[item.ownerID], http.StatusConflict, "lease_superseded"
	}
	return item, m.owners[item.ownerID], 0, ""
}

// withLease validates service auth and active lease under m.mu before running fn.
func (m *mockChatServer) withLease(w http.ResponseWriter, r *http.Request, fn func(item *mockInputItem, owner *mockOwnerState)) {
	if !m.checkServiceAuth(w, r) {
		return
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	item, owner, status, code := m.checkLeaseLocked(r.PathValue("id"), r.Header.Get(chatapi.LeaseTokenHeader))
	if status != 0 {
		writeJSON(w, status, map[string]string{"error": code, "code": code})
		return
	}
	fn(item, owner)
}

func (m *mockChatServer) handleClaim(w http.ResponseWriter, r *http.Request) {
	if !m.checkServiceAuth(w, r) {
		return
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if r.Context().Err() != nil {
		return
	}

	now := time.Now().UTC()
	for _, item := range m.inputs {
		owner := m.owners[item.ownerID]
		if owner == nil {
			continue
		}
		// Match Rust lease semantics: allow reclaiming an expired claimed lease.
		if owner.activeInputID != "" {
			active := m.inputsByID[owner.activeInputID]
			if active != nil && active.status == "claimed" && now.Before(active.expiresAt) {
				continue
			}
			owner.activeInputID = ""
		}
		claimable := item.status == "pending" || (item.status == "claimed" && !now.Before(item.expiresAt))
		if !claimable {
			continue
		}
		item.status = "claimed"
		item.attempt++
		item.leaseToken = fmt.Sprintf("pat_%s_%d", item.id, item.attempt)
		item.claimedAt = now
		item.expiresAt = now.Add(m.leaseTTL)
		owner.activeInputID = item.id

		msgs := slices.Clone(item.messages)
		for i := range msgs {
			if tr, ok := m.transcripts[msgs[i].ID]; ok {
				txt := tr.Transcript
				msgs[i].Transcript = &txt
			}
		}
		writeJSON(w, http.StatusOK, chatapi.ClaimResp{
			Claimed: true,
			Job: &chatapi.ClaimJob{
				Lease: chatapi.LeaseView{
					Token: item.leaseToken, InputID: item.id, OwnerID: owner.ownerID,
					ServerInstanceID: m.instanceID, RestoreEpoch: m.epoch, HistoryVersion: owner.historyVersion,
					Attempt: item.attempt, ClaimedAt: item.claimedAt, ExpiresAt: item.expiresAt,
				},
				Agent: chatapi.ClaimAgentView{
					OwnerID: owner.ownerID, AgentUserID: owner.agentUserID, DMID: owner.dmID,
					DisplayName: owner.displayName, Persona: owner.persona,
					HistoryVersion: owner.historyVersion, LastHistorySeq: owner.lastHistorySeq,
					CompactedThroughSeq: owner.compactedThroughSeq,
				},
				Input: chatapi.ClaimInputView{
					ID: item.id, Seq: item.seq, SourceKind: item.sourceKind, SourceKey: item.id,
					MessageID: item.messageID, CreatedAt: now, Messages: msgs,
					DeviceEvent:          item.deviceEvent,
					RegisteredOperations: slices.Clone(m.opsByInput[item.id]),
					ReferencedTasks:      slices.Clone(item.referencedTasks),
				},
				Models: owner.models,
			},
		})
		return
	}
	writeJSON(w, http.StatusOK, chatapi.ClaimResp{Claimed: false})
}

func (m *mockChatServer) handleGetInput(w http.ResponseWriter, r *http.Request) {
	if !m.checkServiceAuth(w, r) {
		return
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	item := m.inputsByID[r.PathValue("id")]
	if item == nil {
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "input not found"})
		return
	}
	owner := m.owners[item.ownerID]
	var result json.RawMessage
	var replyID *string
	if item.finishResp != nil {
		result, _ = json.Marshal(item.finishResp)
		replyID = item.finishResp.ReplyMessageID
	} else if item.failResp != nil {
		result, _ = json.Marshal(item.failResp)
	}
	writeJSON(w, http.StatusOK, chatapi.InputStatusResp{
		InputID: item.id, OwnerID: item.ownerID, Seq: item.seq, SourceKind: item.sourceKind,
		Status: item.status, Attempt: item.attempt, HistoryVersion: owner.historyVersion,
		LastHistorySeq: owner.lastHistorySeq, CompactedThroughSeq: owner.compactedThroughSeq,
		ReplyMessageID: replyID, Result: result, UpdatedAt: time.Now().UTC(),
	})
}

func (m *mockChatServer) handleRenew(w http.ResponseWriter, r *http.Request) {
	if !m.checkServiceAuth(w, r) {
		return
	}
	count := m.renewCount.Add(1)
	m.mu.Lock()
	hang := m.renewHang
	expiredResp := m.renewExpiredResp
	if m.revokeOnRenewAt > 0 && count >= m.revokeOnRenewAt {
		if item := m.inputsByID[r.PathValue("id")]; item != nil {
			item.leaseToken = "pat_superseded_by_another"
		}
	}
	m.mu.Unlock()

	if hang {
		_, _ = io.Copy(io.Discard, r.Body)
		<-r.Context().Done()
		return
	}

	m.withLease(w, r, func(item *mockInputItem, owner *mockOwnerState) {
		if expiredResp {
			item.expiresAt = time.Now().UTC().Add(-time.Second)
		} else {
			item.expiresAt = time.Now().UTC().Add(m.leaseTTL)
		}
		writeJSON(w, http.StatusOK, chatapi.RenewResp{
			InputID: item.id, OwnerID: owner.ownerID, ServerInstanceID: m.instanceID,
			RestoreEpoch: m.epoch, HistoryVersion: owner.historyVersion,
			Attempt: item.attempt, ExpiresAt: item.expiresAt,
		})
	})
}

func (m *mockChatServer) handleContext(w http.ResponseWriter, r *http.Request) {
	m.withLease(w, r, func(_ *mockInputItem, owner *mockOwnerState) {
		writeJSON(w, http.StatusOK, chatapi.ContextResp{
			OwnerID: owner.ownerID, AgentUserID: owner.agentUserID, DMID: owner.dmID,
			DisplayName: owner.displayName, Persona: owner.persona,
			HistoryVersion: owner.historyVersion, LastHistorySeq: owner.lastHistorySeq,
			CompactedThroughSeq: owner.compactedThroughSeq, Checkpoint: owner.checkpoint,
			Records: slices.Clone(owner.history),
		})
	})
}

func (m *mockChatServer) handleSearch(w http.ResponseWriter, r *http.Request) {
	m.withLease(w, r, func(_ *mockInputItem, owner *mockOwnerState) {
		needle := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("q")))
		var out []chatapi.InternalMessageView
		for id, msg := range m.messages {
			if m.msgOwners[id] != owner.ownerID || msg.IsRecalled() {
				continue
			}
			if needle == "" || strings.Contains(strings.ToLower(msg.Content), needle) {
				out = append(out, msg)
			}
		}
		writeJSON(w, http.StatusOK, chatapi.InternalMessagesPage{Messages: out})
	})
}

func (m *mockChatServer) handleGetMessage(w http.ResponseWriter, r *http.Request) {
	m.withLease(w, r, func(_ *mockInputItem, owner *mockOwnerState) {
		mid := r.PathValue("mid")
		msg, ok := m.messages[mid]
		if !ok || m.msgOwners[mid] != owner.ownerID {
			writeJSON(w, http.StatusNotFound, map[string]string{"error": "message not found"})
			return
		}
		if tr, ok := m.transcripts[mid]; ok && !msg.IsRecalled() {
			txt := tr.Transcript
			msg.Transcript = &txt
		}
		writeJSON(w, http.StatusOK, msg)
	})
}

func (m *mockChatServer) handleSaveTranscript(w http.ResponseWriter, r *http.Request) {
	var req chatapi.SaveTranscriptReq
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "bad json"})
		return
	}
	m.withLease(w, r, func(_ *mockInputItem, owner *mockOwnerState) {
		mid := r.PathValue("mid")
		msg, ok := m.messages[mid]
		if !ok || m.msgOwners[mid] != owner.ownerID || msg.IsRecalled() {
			writeJSON(w, http.StatusNotFound, map[string]string{"error": "message not found"})
			return
		}
		m.transcripts[mid] = req
		writeJSON(w, http.StatusOK, chatapi.TranscriptView{
			MessageID: mid, Transcript: req.Transcript, UpdatedAt: time.Now().UTC(),
		})
	})
}

func (m *mockChatServer) handleAttachment(w http.ResponseWriter, r *http.Request) {
	m.withLease(w, r, func(_ *mockInputItem, owner *mockOwnerState) {
		att, ok := m.attachments[r.PathValue("att")]
		if !ok || att.ownerID != owner.ownerID {
			writeJSON(w, http.StatusNotFound, map[string]string{"error": "file not found"})
			return
		}
		w.Header().Set("Content-Type", att.mime)
		w.Header().Set("Content-Disposition", fmt.Sprintf("inline; filename=%q", att.fileName))
		_, _ = w.Write(att.data)
	})
}

func (m *mockChatServer) handleFinish(w http.ResponseWriter, r *http.Request) {
	if !m.checkServiceAuth(w, r) {
		return
	}
	var req chatapi.FinishReq
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "bad json"})
		return
	}
	token := r.Header.Get(chatapi.LeaseTokenHeader)
	m.mu.Lock()
	defer m.mu.Unlock()

	item := m.inputsByID[r.PathValue("id")]
	if item == nil {
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "input not found"})
		return
	}
	item.finishCalls++

	if item.status == "done" {
		if item.finishedToken == token && item.finishResp != nil {
			if item.finishCalls <= item.finishFailOnCalls {
				writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "response dropped"})
				return
			}
			writeJSON(w, http.StatusOK, item.finishResp)
			return
		}
		writeJSON(w, http.StatusConflict, map[string]string{"error": "lease_superseded", "code": "lease_superseded"})
		return
	}

	_, owner, status, code := m.checkLeaseLocked(item.id, token)
	if status != 0 {
		writeJSON(w, status, map[string]string{"error": code, "code": code})
		return
	}
	if req.BaseHistoryVersion != owner.historyVersion {
		writeJSON(w, http.StatusConflict, map[string]string{"error": "version conflict", "code": "history_version_conflict"})
		return
	}
	if req.Reply != nil && utf8.RuneCountInString(strings.TrimSpace(req.Reply.Content)) > 4000 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "reply exceeds 4000 chars"})
		return
	}

	var appendedSeqs []int64
	nextSeq := owner.lastHistorySeq
	for _, rec := range req.HistoryAppend {
		nextSeq++
		if rec.Seq != nil && *rec.Seq != nextSeq {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "non-contiguous seq", "code": "non_contiguous_history_seq"})
			return
		}
		ts := time.Now().UTC()
		if rec.Timestamp != nil {
			ts = *rec.Timestamp
		}
		owner.history = append(owner.history, chatapi.HistoryRecordView{Seq: nextSeq, Timestamp: ts, Message: rec.Message})
		appendedSeqs = append(appendedSeqs, nextSeq)
	}
	owner.lastHistorySeq = nextSeq
	if req.Checkpoint != nil {
		if req.Checkpoint.CompactedThroughSeq < owner.compactedThroughSeq || req.Checkpoint.CompactedThroughSeq > nextSeq {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid compacted_through_seq"})
			return
		}
		owner.compactedThroughSeq = req.Checkpoint.CompactedThroughSeq
		cpCopy := *req.Checkpoint
		owner.checkpoint = &cpCopy
	}
	owner.historyVersion++
	m.usage = append(m.usage, req.Usage...)

	var replyID *string
	if req.Reply != nil && strings.TrimSpace(req.Reply.Content) != "" {
		id := "reply-" + item.id
		replyID = &id
		m.replies[owner.ownerID] = append(m.replies[owner.ownerID], strings.TrimSpace(req.Reply.Content))
	}

	resp := &chatapi.FinishResp{
		InputID: item.id, OwnerID: owner.ownerID, Status: "done",
		HistoryVersion: owner.historyVersion, LastHistorySeq: owner.lastHistorySeq,
		CompactedThroughSeq: owner.compactedThroughSeq, AppendedSeqs: appendedSeqs,
		ReplyMessageID: replyID,
	}
	item.status = "done"
	item.finishedToken = token
	item.leaseToken = ""
	item.finishResp = resp
	if owner.activeInputID == item.id {
		owner.activeInputID = ""
	}
	if item.finishCalls <= item.finishFailOnCalls {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "simulated dropped response"})
		return
	}
	writeJSON(w, http.StatusOK, resp)
}

func (m *mockChatServer) handleFail(w http.ResponseWriter, r *http.Request) {
	var req chatapi.FailReq
	if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "bad json"})
		return
	}
	token := r.Header.Get(chatapi.LeaseTokenHeader)
	m.withLease(w, r, func(item *mockInputItem, owner *mockOwnerState) {
		m.usage = append(m.usage, req.Usage...)
		var noticeID *string
		if req.UserNotice != nil && strings.TrimSpace(*req.UserNotice) != "" {
			id := "notice-" + item.id
			noticeID = &id
			m.replies[owner.ownerID] = append(m.replies[owner.ownerID], strings.TrimSpace(*req.UserNotice))
		}
		resp := &chatapi.FailResp{
			InputID: item.id, OwnerID: owner.ownerID, Status: "failed",
			ErrorCode: req.ErrorCode, Retryable: req.Retryable, NoticeMessageID: noticeID,
		}
		item.status = "failed"
		item.finishedToken = token
		item.leaseToken = ""
		item.failResp = resp
		if owner.activeInputID == item.id {
			owner.activeInputID = ""
		}
		writeJSON(w, http.StatusOK, resp)
	})
}

func (m *mockChatServer) waitStatus(t *testing.T, inputID, want string, timeout time.Duration) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		m.mu.Lock()
		item := m.inputsByID[inputID]
		got := ""
		if item != nil {
			got = item.status
		}
		m.mu.Unlock()
		if got == want {
			return
		}
		time.Sleep(15 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for input %s to reach status %q", inputID, want)
}

// ---------- Compact Test Fixtures ----------

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}

func writeChatStop(w http.ResponseWriter, model, content string, inTok, outTok int) {
	writeJSON(w, http.StatusOK, map[string]any{
		"id": "c-1", "model": model,
		"choices": []map[string]any{{
			"finish_reason": "stop",
			"message":       map[string]any{"role": "assistant", "content": content},
		}},
		"usage": map[string]any{"prompt_tokens": inTok, "completion_tokens": outTok, "total_tokens": inTok + outTok},
	})
}

func mkModel(id, proto, modelID, baseURL string, caps chatapi.ModelCapabilities, ctxLimit int) chatapi.ResolvedModelConfig {
	kind := chatapi.ModelKindLLM
	if proto == chatapi.ProtocolOpenAISTT {
		kind = chatapi.ModelKindSTT
	}
	return chatapi.ResolvedModelConfig{
		ID: id, ProviderID: "p-" + id, ProviderName: "Mock-" + id,
		Protocol: proto, ModelID: modelID, ModelKind: kind,
		BaseURL: baseURL, APIKey: "sk-" + id,
		Capabilities: caps, ContextLimit: ctxLimit,
	}
}

func mkMsg(id, conv, sender string, seq int64, kind, content string, att *chatapi.AttachmentView) chatapi.InternalMessageView {
	return chatapi.InternalMessageView{
		ID: id, ConversationID: conv, Seq: seq, SenderID: sender, SenderName: "Alice",
		Kind: kind, Content: content, Attachment: att, CreatedAt: time.Now().UTC(),
	}
}

func newTestRunner(mock *mockChatServer, leaseTTL, httpTimeout time.Duration) *Runner {
	if httpTimeout <= 0 {
		httpTimeout = 5 * time.Second
	}
	cfg := config.Config{
		InternalURL:        mock.url(),
		ServiceToken:       testSvcToken,
		WorkerID:           "test-agentd",
		LeaseTTL:           leaseTTL,
		MaxConcurrency:     4,
		PollMin:            15 * time.Millisecond,
		PollMax:            60 * time.Millisecond,
		HTTPTimeout:        httpTimeout,
		ModelTimeout:       10 * time.Second,
		ShutdownTimeout:    2 * time.Second,
		MaxSteps:           8,
		ModelRetryAttempts: 1,
		InternalRetryDelay: 15 * time.Millisecond,
		MaxImageBytes:      2 << 20,
		MaxAudioBytes:      2 << 20,
		MaxTextFileBytes:   1 << 20,
	}
	client := chatapi.NewClient(cfg.InternalURL, cfg.ServiceToken, cfg.HTTPTimeout, nil)
	factory := models.NewFactory(models.FactoryOptions{
		Timeout: cfg.ModelTimeout,
		Retry:   ai.RetryConfig{MaxAttempts: 1},
	})
	return New(cfg, client, factory, Options{Logger: slog.New(slog.NewTextHandler(io.Discard, nil))})
}

func runBriefly(t *testing.T, r *Runner) (context.CancelFunc, chan struct{}) {
	t.Helper()
	ctx, cancel := context.WithCancel(t.Context())
	done := make(chan struct{})
	go func() {
		defer close(done)
		_ = r.Run(ctx)
	}()
	t.Cleanup(func() {
		cancel()
		select {
		case <-done:
		case <-time.After(3 * time.Second):
			t.Error("runner did not stop within cleanup timeout")
		}
	})
	return cancel, done
}

func writeSSEChatReply(w http.ResponseWriter, model, content string, inTok, outTok int) {
	w.Header().Set("Content-Type", "text/event-stream")
	flusher, _ := w.(http.Flusher)
	runes := []rune(content)
	mid := len(runes) / 2
	for _, part := range []string{string(runes[:mid]), string(runes[mid:])} {
		if part == "" {
			continue
		}
		chunk, _ := json.Marshal(map[string]any{
			"id": "chatcmpl-1", "model": model,
			"choices": []map[string]any{{"index": 0, "delta": map[string]any{"role": "assistant", "content": part}}},
		})
		fmt.Fprintf(w, "data: %s\n\n", chunk)
		if flusher != nil {
			flusher.Flush()
		}
	}
	final, _ := json.Marshal(map[string]any{
		"id": "chatcmpl-1", "model": model,
		"choices": []map[string]any{{"index": 0, "delta": map[string]any{}, "finish_reason": "stop"}},
		"usage":   map[string]any{"prompt_tokens": inTok, "completion_tokens": outTok, "total_tokens": inTok + outTok},
	})
	fmt.Fprintf(w, "data: %s\n\ndata: [DONE]\n\n", final)
}

// ---------- E2E Regression Tests ----------

func TestE2ESTTVoiceAndHistoryRecoveryAcrossRestart(t *testing.T) {
	var (
		sttCalls  atomic.Int32
		llmCalls  atomic.Int32
		sttFailOn atomic.Bool
		seenTurn2 atomic.Bool
	)

	aiMux := http.NewServeMux()
	aiMux.HandleFunc("POST /v1/audio/transcriptions", func(w http.ResponseWriter, r *http.Request) {
		sttCalls.Add(1)
		if sttFailOn.Load() {
			w.WriteHeader(http.StatusInternalServerError)
			fmt.Fprint(w, `{"error":{"message":"stt boom"}}`)
			return
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"text": "请记住代号蓝鲸42", "language": "zh",
			"usage": map[string]any{"input_tokens": 12, "output_tokens": 5, "total_tokens": 17},
		})
	})
	aiMux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		call := llmCalls.Add(1)
		raw, _ := io.ReadAll(r.Body)
		bodyStr := string(raw)
		if !strings.Contains(bodyStr, "简洁直接") {
			t.Errorf("persona missing from LLM request")
		}
		if call == 1 {
			if !strings.Contains(bodyStr, "请记住代号蓝鲸42") {
				t.Errorf("voice transcript missing on turn 1")
			}
			writeSSEChatReply(w, "gpt-4o", "已记住代号蓝鲸42。", 30, 10)
			return
		}
		if strings.Contains(bodyStr, "请记住代号蓝鲸42") && strings.Contains(bodyStr, "刚才的代号是什么") {
			seenTurn2.Store(true)
		}
		writeSSEChatReply(w, "gpt-4o", "代号是蓝鲸42。", 45, 8)
	})
	aiSrv := httptest.NewServer(aiMux)
	defer aiSrv.Close()

	mock := newMockChatServer(t, 15*time.Second)
	primaryCfg := mkModel("llm", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true, Streaming: true}, 64_000)
	sttCfg := mkModel("stt", chatapi.ProtocolOpenAISTT, "whisper-1", aiSrv.URL+"/v1", chatapi.ModelCapabilities{AudioInput: true}, 0)
	mock.addOwner(testOwnerA, testAgentA, testDMA, "简洁直接", chatapi.ClaimModelsView{
		Primary: primaryCfg, Summary: &primaryCfg, SummaryFollowsPrimary: true, STT: &sttCfg,
	})

	const (
		voiceMsgID  = "10000000-0000-0000-0000-000000000001"
		voiceAttID  = "10000000-0000-0000-0000-000000000002"
		voiceFailID = "10000000-0000-0000-0000-000000000003"
		songMsgID   = "10000000-0000-0000-0000-000000000004"
		songAttID   = "10000000-0000-0000-0000-000000000005"
		textMsg2ID  = "10000000-0000-0000-0000-000000000006"
	)
	mock.putAttachment(testOwnerA, voiceAttID, "voice.ogg", "audio/ogg", []byte("OggS-voice"))
	mock.putAttachment(testOwnerA, songAttID, "bgm.mp3", "audio/mpeg", []byte("ID3-song"))

	mock.enqueueInput(testOwnerA, "in-voice-1", "message", []chatapi.InternalMessageView{
		mkMsg(voiceMsgID, testDMA, testOwnerA, 1, "audio", "[语音]", &chatapi.AttachmentView{
			ID: voiceAttID, FileName: "voice.ogg", MIME: "audio/ogg", Size: 10, DurationMs: new(int32(2400)),
		}),
	}, 0)

	r1 := newTestRunner(mock, 15*time.Second, 0)
	cancel1, done1 := runBriefly(t, r1)
	mock.waitStatus(t, "in-voice-1", "done", 5*time.Second)

	mock.mu.Lock()
	savedTr := mock.transcripts[voiceMsgID].Transcript
	replies1 := slices.Clone(mock.replies[testOwnerA])
	usageCount := len(mock.usage)
	mock.mu.Unlock()
	if savedTr != "请记住代号蓝鲸42" || len(replies1) != 1 || replies1[0] != "已记住代号蓝鲸42。" || usageCount < 2 {
		t.Fatalf("unexpected turn 1 state: tr=%q replies=%v usage=%d", savedTr, replies1, usageCount)
	}

	// Ordinary audio file without duration_ms must NOT invoke STT.
	sttBeforeSong := sttCalls.Load()
	mock.enqueueInput(testOwnerA, "in-song", "message", []chatapi.InternalMessageView{
		mkMsg(songMsgID, testDMA, testOwnerA, 2, "file", "[文件] bgm.mp3", &chatapi.AttachmentView{
			ID: songAttID, FileName: "bgm.mp3", MIME: "audio/mpeg", Size: 8,
		}),
	}, 0)
	mock.waitStatus(t, "in-song", "done", 5*time.Second)
	if sttCalls.Load() != sttBeforeSong {
		t.Fatal("ordinary audio file without duration_ms must not call STT")
	}

	// STT failure must fail input with explicit retry notice without calling primary LLM.
	sttFailOn.Store(true)
	llmBeforeFail := llmCalls.Load()
	mock.enqueueInput(testOwnerA, "in-voice-fail", "message", []chatapi.InternalMessageView{
		mkMsg(voiceFailID, testDMA, testOwnerA, 3, "audio", "[语音]", &chatapi.AttachmentView{
			ID: voiceAttID, FileName: "voice.ogg", MIME: "audio/ogg", Size: 10, DurationMs: new(int32(1800)),
		}),
	}, 0)
	mock.waitStatus(t, "in-voice-fail", "failed", 5*time.Second)
	if llmCalls.Load() != llmBeforeFail {
		t.Fatal("primary LLM must not be called when STT fails")
	}
	mock.mu.Lock()
	failResp := mock.inputsByID["in-voice-fail"].failResp
	mock.mu.Unlock()
	if failResp == nil || failResp.ErrorCode != "stt_failed" || !failResp.Retryable {
		t.Fatalf("unexpected STT fail response: %+v", failResp)
	}
	sttFailOn.Store(false)

	// Stop runner 1, close & rebind httptest.Server to isolate stale in-flight requests from r1,
	// then enqueue Turn 2 and verify fresh runner 2 restores history.
	cancel1()
	<-done1
	mock.restartServer(t)

	mock.enqueueInput(testOwnerA, "in-text-2", "message", []chatapi.InternalMessageView{
		mkMsg(textMsg2ID, testDMA, testOwnerA, 4, "text", "刚才的代号是什么？", nil),
	}, 0)

	r2 := newTestRunner(mock, 15*time.Second, 0)
	runBriefly(t, r2)
	mock.waitStatus(t, "in-text-2", "done", 5*time.Second)

	if !seenTurn2.Load() {
		t.Fatal("restarted runner did not restore Turn 1 voice transcript history for Turn 2")
	}
}

func TestE2EImagesToolResultAdjacencyAndStandaloneContext(t *testing.T) {
	const (
		img1MsgID = "20000000-0000-0000-0000-000000000001"
		img1AttID = "20000000-0000-0000-0000-000000000002"
		logAttID  = "20000000-0000-0000-0000-000000000003"
		ask1MsgID = "20000000-0000-0000-0000-000000000004"
		ask2MsgID = "20000000-0000-0000-0000-000000000009"
		b0MsgID   = "20000000-0000-0000-0000-000000000005"
		b0AttID   = "20000000-0000-0000-0000-000000000006"
		b1MsgID   = "20000000-0000-0000-0000-000000000007"
		b1AttID   = "20000000-0000-0000-0000-000000000008"
	)

	var (
		llmStep                  atomic.Int32
		verifiedToolAdjacency    atomic.Bool
		verifiedRepeatCallIDOnly atomic.Bool
		verifiedBatchImages      atomic.Bool
	)

	type openAIReqMsg struct {
		Role       string `json:"role"`
		Content    any    `json:"content"`
		ToolCallID string `json:"tool_call_id"`
		ToolCalls  []any  `json:"tool_calls"`
	}
	type openAIReq struct {
		Messages []openAIReqMsg `json:"messages"`
	}

	imageMsgIndices := func(msgs []openAIReqMsg) []int {
		var idxs []int
		for i, m := range msgs {
			raw, _ := json.Marshal(m.Content)
			if strings.Contains(string(raw), "data:image/png;base64,") {
				idxs = append(idxs, i)
			}
		}
		return idxs
	}

	aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req openAIReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Errorf("decode llm req: %v", err)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		switch llmStep.Add(1) {
		case 1:
			// Turn 2 Step 1: parallel read_attachment(call_0) + read_attachment(call_1).
			writeJSON(w, http.StatusOK, map[string]any{
				"id": "c-1", "model": "gpt-4o",
				"choices": []map[string]any{{
					"finish_reason": "tool_calls",
					"message": map[string]any{
						"role": "assistant",
						"tool_calls": []map[string]any{
							{"id": "call_0", "type": "function", "function": map[string]any{"name": "read_attachment", "arguments": fmt.Sprintf(`{"attachment_id":%q}`, img1AttID)}},
							{"id": "call_1", "type": "function", "function": map[string]any{"name": "read_attachment", "arguments": fmt.Sprintf(`{"attachment_id":%q}`, logAttID)}},
						},
					},
				}},
				"usage": map[string]any{"prompt_tokens": 50, "completion_tokens": 20, "total_tokens": 70},
			})
		case 2:
			n := len(req.Messages)
			idxs := imageMsgIndices(req.Messages)
			if n >= 4 && len(idxs) == 1 && idxs[0] == n-1 &&
				req.Messages[n-4].Role == "assistant" && len(req.Messages[n-4].ToolCalls) == 2 &&
				req.Messages[n-3].Role == "tool" && req.Messages[n-2].Role == "tool" &&
				req.Messages[n-1].Role == "user" {
				rawTools, _ := json.Marshal(req.Messages[n-3 : n-1])
				if strings.Contains(string(rawTools), "ERR_LOGIN_500") {
					verifiedToolAdjacency.Store(true)
				}
			}
			writeChatStop(w, "gpt-4o", "已查看图片并定位日志中的 ERR_LOGIN_500。", 80, 15)
		case 3:
			// Turn 3 Step 1: model reuses the exact same parallel IDs call_0 + call_1 on a text-only turn!
			writeJSON(w, http.StatusOK, map[string]any{
				"id": "c-3", "model": "gpt-4o",
				"choices": []map[string]any{{
					"finish_reason": "tool_calls",
					"message": map[string]any{
						"role": "assistant",
						"tool_calls": []map[string]any{
							{"id": "call_0", "type": "function", "function": map[string]any{"name": "read_attachment", "arguments": fmt.Sprintf(`{"attachment_id":%q}`, b0AttID)}},
							{"id": "call_1", "type": "function", "function": map[string]any{"name": "search_messages", "arguments": `{"query":"日志"}`}},
						},
					},
				}},
				"usage": map[string]any{"prompt_tokens": 60, "completion_tokens": 20, "total_tokens": 80},
			})
		case 4:
			// Regression check: image MUST appear ONLY after Turn 3's RoleTool (last message),
			// NEVER duplicated after Turn 2's historical RoleTool(call_0)!
			n := len(req.Messages)
			idxs := imageMsgIndices(req.Messages)
			if len(idxs) == 1 && idxs[0] == n-1 &&
				req.Messages[n-4].Role == "assistant" && len(req.Messages[n-4].ToolCalls) == 2 &&
				req.Messages[n-3].Role == "tool" && req.Messages[n-2].Role == "tool" {
				verifiedRepeatCallIDOnly.Store(true)
			}
			writeChatStop(w, "gpt-4o", "再次确认新图完成。", 85, 10)
		default:
			// Turn 4 batch input with 2 images + reply snapshot.
			last := req.Messages[len(req.Messages)-1]
			rawLast, _ := json.Marshal(last.Content)
			if last.Role == "user" && strings.Count(string(rawLast), "data:image/png;base64,") == 2 && strings.Contains(string(rawLast), img1MsgID) {
				verifiedBatchImages.Store(true)
			}
			writeChatStop(w, "gpt-4o", "两张对比图已看完。", 90, 10)
		}
	}))
	defer aiSrv.Close()

	mock := newMockChatServer(t, 15*time.Second)
	primaryCfg := mkModel("vision", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Vision: true, Tools: true}, 128_000)
	mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{
		Primary: primaryCfg, Summary: &primaryCfg, SummaryFollowsPrimary: true,
	})
	mock.putAttachment(testOwnerA, img1AttID, "login.png", "image/png", []byte("\x89PNG\r\n\x1a\nSHOT1"))
	mock.putAttachment(testOwnerA, logAttID, "server.log", "text/plain", []byte("2026-12-30 ERR_LOGIN_500 timeout"))
	mock.putAttachment(testOwnerA, b0AttID, "a.png", "image/png", []byte("\x89PNG\r\n\x1a\nBATCH0"))
	mock.putAttachment(testOwnerA, b1AttID, "b.png", "image/png", []byte("\x89PNG\r\n\x1a\nBATCH1"))

	// Turn 1: Standalone image -> context only (reply: null, 0 LLM calls).
	mock.enqueueInput(testOwnerA, "in-img-only", "message", []chatapi.InternalMessageView{
		mkMsg(img1MsgID, testDMA, testOwnerA, 1, "image", "[图片]", &chatapi.AttachmentView{ID: img1AttID, FileName: "login.png", MIME: "image/png", Size: 16}),
	}, 0)

	r := newTestRunner(mock, 15*time.Second, 0)
	runBriefly(t, r)
	mock.waitStatus(t, "in-img-only", "done", 5*time.Second)
	if llmStep.Load() != 0 {
		t.Fatalf("standalone image should not call LLM, got %d calls", llmStep.Load())
	}

	// Turn 2: Text-only input calls parallel read_attachment(call_0, call_1).
	mock.enqueueInput(testOwnerA, "in-ask-1", "message", []chatapi.InternalMessageView{
		mkMsg(ask1MsgID, testDMA, testOwnerA, 2, "text", fmt.Sprintf("识别刚才发的图片，并读取日志附件 %s", logAttID), nil),
	}, 0)
	mock.waitStatus(t, "in-ask-1", "done", 5*time.Second)
	if !verifiedToolAdjacency.Load() {
		t.Fatal("tool image injection did not preserve tool call/result adjacency or payloads")
	}

	// Turn 3: Consecutive text-only turn reuses parallel call_0 + call_1; must not re-inject after Turn 2's RoleTool.
	mock.enqueueInput(testOwnerA, "in-ask-2", "message", []chatapi.InternalMessageView{
		mkMsg(ask2MsgID, testDMA, testOwnerA, 3, "text", "再查一次并读取新图", nil),
	}, 0)
	mock.waitStatus(t, "in-ask-2", "done", 5*time.Second)
	if !verifiedRepeatCallIDOnly.Load() {
		t.Fatal("repeated tool call_0 across turns injected image into an earlier turn's tool result")
	}

	// Turn 4: Multi-image batch with caption and reply snapshot.
	replyTo := img1MsgID
	m1 := mkMsg(b1MsgID, testDMA, testOwnerA, 5, "image", "对比这两张新截图", &chatapi.AttachmentView{ID: b1AttID, FileName: "b.png", MIME: "image/png", Size: 16})
	m1.ReplyToID = &replyTo
	m1.ReplyToPreview = &chatapi.ReplyPreview{MessageID: img1MsgID, Seq: 1, SenderName: "Alice", Kind: "image", Excerpt: "[图片]"}
	mock.enqueueInput(testOwnerA, "in-batch-2img", "batch", []chatapi.InternalMessageView{
		mkMsg(b0MsgID, testDMA, testOwnerA, 4, "image", "[图片]", &chatapi.AttachmentView{ID: b0AttID, FileName: "a.png", MIME: "image/png", Size: 16}),
		m1,
	}, 0)
	mock.waitStatus(t, "in-batch-2img", "done", 5*time.Second)
	if !verifiedBatchImages.Load() {
		t.Fatal("batch turn did not inject both images and reply snapshot into request copy")
	}

	mock.mu.Lock()
	for _, rec := range mock.owners[testOwnerA].history {
		if strings.Contains(string(rec.Message), `"type":"image"`) {
			t.Fatalf("persisted history must never store image parts: seq=%d", rec.Seq)
		}
	}
	mock.mu.Unlock()
}

func TestE2EFinishIdempotencyGetRecoveryAndLeaseLoss(t *testing.T) {
	t.Run("idempotent_retry_and_get_fallback", func(t *testing.T) {
		aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			writeChatStop(w, "gpt-4o", "幂等回复", 10, 5)
		}))
		defer aiSrv.Close()

		mock := newMockChatServer(t, 15*time.Second)
		cfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: cfg})

		mock.enqueueInput(testOwnerA, "in-idem-1", "message", []chatapi.InternalMessageView{
			mkMsg("30000000-0000-0000-0000-000000000001", testDMA, testOwnerA, 1, "text", "ping1", nil),
		}, 1)
		mock.enqueueInput(testOwnerA, "in-idem-2", "message", []chatapi.InternalMessageView{
			mkMsg("30000000-0000-0000-0000-000000000002", testDMA, testOwnerA, 2, "text", "ping2", nil),
		}, 10)

		r := newTestRunner(mock, 15*time.Second, 0)
		runBriefly(t, r)
		mock.waitStatus(t, "in-idem-1", "done", 5*time.Second)
		mock.waitStatus(t, "in-idem-2", "done", 5*time.Second)

		mock.mu.Lock()
		defer mock.mu.Unlock()
		if len(mock.replies[testOwnerA]) != 2 || mock.owners[testOwnerA].historyVersion != 2 {
			t.Fatalf("unexpected idempotent commit state: replies=%v version=%d", mock.replies[testOwnerA], mock.owners[testOwnerA].historyVersion)
		}
	})

	runLeaseCancelCase := func(t *testing.T, leaseTTL, httpTimeout time.Duration, configure func(*mockChatServer)) {
		t.Helper()
		modelStarted := make(chan struct{})
		modelCanceled := make(chan struct{})
		var startOnce, cancelOnce sync.Once
		aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = io.Copy(io.Discard, r.Body)
			startOnce.Do(func() { close(modelStarted) })
			select {
			case <-r.Context().Done():
				cancelOnce.Do(func() { close(modelCanceled) })
			case <-t.Context().Done():
			}
		}))
		defer aiSrv.Close()

		mock := newMockChatServer(t, leaseTTL)
		configure(mock)
		cfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: cfg})
		mock.enqueueInput(testOwnerA, "in-lease-loss", "message", []chatapi.InternalMessageView{
			mkMsg("30000000-0000-0000-0000-000000000009", testDMA, testOwnerA, 1, "text", "slow task", nil),
		}, 0)

		r := newTestRunner(mock, leaseTTL, httpTimeout)
		cancel, done := runBriefly(t, r)

		select {
		case <-modelStarted:
		case <-time.After(2 * time.Second):
			t.Fatal("model call did not start")
		}
		select {
		case <-modelCanceled:
		case <-time.After(2 * time.Second):
			t.Fatal("in-flight model call was not canceled when lease became invalid/expired")
		}
		cancel()
		<-done

		if mock.renewCount.Load() < 1 {
			t.Fatal("expected at least one /renew call before lease cancellation")
		}
		mock.mu.Lock()
		defer mock.mu.Unlock()
		item := mock.inputsByID["in-lease-loss"]
		if item.finishResp != nil || item.failResp != nil || len(mock.replies[testOwnerA]) != 0 {
			t.Fatalf("lease-lost turn must not finish, fail, or reply: fin=%+v fail=%+v replies=%v",
				item.finishResp, item.failResp, mock.replies[testOwnerA])
		}
	}

	t.Run("lease_revoked_on_renew", func(t *testing.T) {
		runLeaseCancelCase(t, 240*time.Millisecond, 5*time.Second, func(m *mockChatServer) {
			m.revokeOnRenewAt = 2
		})
	})

	t.Run("hung_renew_bounded_by_short_lease_deadline", func(t *testing.T) {
		// HTTPTimeout (30s) vastly exceeds leaseTTL (220ms); hung /renew must cancel at ~220ms.
		runLeaseCancelCase(t, 220*time.Millisecond, 30*time.Second, func(m *mockChatServer) {
			m.renewHang = true
		})
	})

	t.Run("expired_renew_response_cancels_turn", func(t *testing.T) {
		runLeaseCancelCase(t, 240*time.Millisecond, 5*time.Second, func(m *mockChatServer) {
			m.renewExpiredResp = true
		})
	})
}

func TestE2EModelSwitchCompactionRecalledLongReplyAndConcurrency(t *testing.T) {
	ownerAEntered := make(chan struct{})
	ownerBEntered := make(chan struct{})
	releaseBoth := make(chan struct{})
	var (
		closeAOnce, closeBOnce, closeRelOnce sync.Once
		bothOverlapped                       atomic.Bool
	)

	aiMux := http.NewServeMux()
	aiMux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		raw, _ := io.ReadAll(r.Body)
		body := string(raw)
		switch {
		case strings.Contains(body, `"model":"gpt-4o-mini"`):
			writeChatStop(w, "gpt-4o-mini", "精炼摘要：已完成并发与长文本测试。", 80, 20)
		case strings.Contains(body, "CONCURRENT_A"):
			closeAOnce.Do(func() { close(ownerAEntered) })
			select {
			case <-ownerBEntered:
				bothOverlapped.Store(true)
			case <-time.After(2 * time.Second):
			}
			<-releaseBoth
			writeChatStop(w, "gpt-4o", strings.Repeat("长", 4500), 300, 400)
		case strings.Contains(body, "CONCURRENT_B"):
			closeBOnce.Do(func() { close(ownerBEntered) })
			select {
			case <-ownerAEntered:
				bothOverlapped.Store(true)
			case <-time.After(2 * time.Second):
			}
			closeRelOnce.Do(func() { close(releaseBoth) })
			writeChatStop(w, "gpt-4o", "B完成", 20, 5)
		default:
			writeChatStop(w, "gpt-4o", "ok", 20, 5)
		}
	})
	aiMux.HandleFunc("POST /v1/responses", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, map[string]any{
			"id": "resp-1", "model": "gpt-5", "status": "completed",
			"output": []map[string]any{{"type": "message", "role": "assistant", "content": []map[string]any{{"type": "output_text", "text": "Responses切换成功"}}}},
			"usage":  map[string]any{"input_tokens": 30, "output_tokens": 10, "total_tokens": 40},
		})
	})
	aiMux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && strings.Contains(r.URL.Path, "gemini-2.5-pro:generateContent") {
			writeJSON(w, http.StatusOK, map[string]any{
				"modelVersion": "gemini-2.5-pro",
				"candidates": []map[string]any{{
					"content": map[string]any{
						"role": "model",
						"parts": []map[string]any{
							{"thought": true, "text": "step", "thoughtSignature": "c2lnLWdlbWluaQ=="},
							{"text": "Gemini切换与压缩成功"},
						},
					},
					"finishReason": "STOP",
				}},
				"usageMetadata": map[string]any{"promptTokenCount": 50, "candidatesTokenCount": 15, "totalTokenCount": 65},
			})
			return
		}
		http.NotFound(w, r)
	})
	aiSrv := httptest.NewServer(aiMux)
	defer aiSrv.Close()

	mock := newMockChatServer(t, 15*time.Second)
	chatCfg := mkModel("chat", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 1200)
	summaryCfg := mkModel("sum", chatapi.ProtocolOpenAIChat, "gpt-4o-mini", aiSrv.URL+"/v1", chatapi.ModelCapabilities{}, 32_000)
	respCfg := mkModel("resp", chatapi.ProtocolOpenAIResponses, "gpt-5", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 1200)
	gemCfg := mkModel("gem", chatapi.ProtocolGemini, "gemini-2.5-pro", aiSrv.URL, chatapi.ModelCapabilities{Tools: true}, 1200)

	mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: chatCfg, Summary: &summaryCfg})
	mock.addOwner(testOwnerB, testAgentB, testDMB, "", chatapi.ClaimModelsView{Primary: chatCfg, Summary: &summaryCfg})

	recalledMsg := mkMsg("40000000-0000-0000-0000-000000000003", testDMA, testOwnerA, 2, "text", "", nil)
	recalledMsg.Recalled = true
	mock.enqueueInput(testOwnerA, "in-a-1", "message", []chatapi.InternalMessageView{
		mkMsg("40000000-0000-0000-0000-000000000001", testDMA, testOwnerA, 1, "text", "CONCURRENT_A "+strings.Repeat("甲", 800), nil),
	}, 0)
	mock.enqueueInput(testOwnerB, "in-b-1", "message", []chatapi.InternalMessageView{
		mkMsg("40000000-0000-0000-0000-000000000002", testDMB, testOwnerB, 1, "text", "CONCURRENT_B", nil),
	}, 0)
	mock.enqueueInput(testOwnerA, "in-a-recalled", "message", []chatapi.InternalMessageView{recalledMsg}, 0)

	r := newTestRunner(mock, 15*time.Second, 0)
	runBriefly(t, r)
	mock.waitStatus(t, "in-a-1", "done", 5*time.Second)
	mock.waitStatus(t, "in-b-1", "done", 5*time.Second)
	mock.waitStatus(t, "in-a-recalled", "done", 5*time.Second)

	if !bothOverlapped.Load() {
		t.Fatal("independent owners A and B did not execute concurrently")
	}
	mock.mu.Lock()
	if len(mock.replies[testOwnerA]) != 1 || utf8.RuneCountInString(mock.replies[testOwnerA][0]) > 4000 {
		t.Fatalf("unexpected A reply count/len: %d", len(mock.replies[testOwnerA]))
	}
	mock.mu.Unlock()

	mock.setOwnerModels(testOwnerA, chatapi.ClaimModelsView{Primary: respCfg, Summary: &summaryCfg})
	mock.enqueueInput(testOwnerA, "in-a-resp", "message", []chatapi.InternalMessageView{
		mkMsg("40000000-0000-0000-0000-000000000004", testDMA, testOwnerA, 3, "text", "切到Responses "+strings.Repeat("乙", 600), nil),
	}, 0)
	mock.waitStatus(t, "in-a-resp", "done", 5*time.Second)

	mock.setOwnerModels(testOwnerA, chatapi.ClaimModelsView{Primary: gemCfg, Summary: &summaryCfg})
	mock.enqueueInput(testOwnerA, "in-a-gem", "message", []chatapi.InternalMessageView{
		mkMsg("40000000-0000-0000-0000-000000000005", testDMA, testOwnerA, 4, "text", "切到Gemini继续", nil),
	}, 0)
	mock.waitStatus(t, "in-a-gem", "done", 5*time.Second)

	mock.mu.Lock()
	defer mock.mu.Unlock()
	ownerA := mock.owners[testOwnerA]
	if ownerA.checkpoint == nil || ownerA.compactedThroughSeq <= 0 {
		t.Fatalf("expected compaction checkpoint, got cp=%+v seq=%d", ownerA.checkpoint, ownerA.compactedThroughSeq)
	}
	foundSig := slices.ContainsFunc(ownerA.history, func(rec chatapi.HistoryRecordView) bool {
		return strings.Contains(string(rec.Message), "c2lnLWdlbWluaQ==")
	})
	if !foundSig {
		t.Fatal("Gemini ThoughtSignature was lost in persisted history")
	}
	if !slices.Contains(mock.replies[testOwnerA], "Responses切换成功") ||
		!slices.Contains(mock.replies[testOwnerA], "Gemini切换与压缩成功") {
		t.Fatalf("missing expected model-switch replies: %v", mock.replies[testOwnerA])
	}
}
