package runner

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/task"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/config"
	"github.com/xie-fan/chat/agentd/internal/history"
	"github.com/xie-fan/chat/agentd/internal/models"
	"github.com/xie-fan/chat/agentd/internal/tasks"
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
	var leaseMatches *bool
	if tok := strings.TrimSpace(r.Header.Get(chatapi.LeaseTokenHeader)); tok != "" {
		var matched bool
		if item.status == "done" || item.status == "failed" {
			matched = item.finishedToken != "" && item.finishedToken == tok
		} else {
			matched = item.leaseToken != "" && item.leaseToken == tok
		}
		leaseMatches = new(matched)
	}
	writeJSON(w, http.StatusOK, chatapi.InputStatusResp{
		InputID: item.id, OwnerID: item.ownerID, Seq: item.seq, SourceKind: item.sourceKind,
		Status: item.status, Attempt: item.attempt, HistoryVersion: owner.historyVersion,
		LastHistorySeq: owner.lastHistorySeq, CompactedThroughSeq: owner.compactedThroughSeq,
		ReplyMessageID: replyID, LeaseMatches: leaseMatches, Result: result, UpdatedAt: time.Now().UTC(),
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

	t.Run("takeover_get_recovery_lease_superseded", func(t *testing.T) {
		aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			writeChatStop(w, "gpt-4o", "worker1 reply", 10, 5)
		}))
		defer aiSrv.Close()

		mock := newMockChatServer(t, 15*time.Second)
		cfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: cfg})

		// Turn 0 populates the owner's cached session so we can assert H-10 evicts it on takeover.
		mock.enqueueInput(testOwnerA, "in-takeover-0", "message", []chatapi.InternalMessageView{
			mkMsg("30000000-0000-0000-0000-000000000010", testDMA, testOwnerA, 1, "text", "seed session", nil),
		}, 0)

		var takeoverOnce sync.Once
		finishProxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.Method == http.MethodPost && r.URL.Path == "/internal/agent/inputs/in-takeover-1/finish" {
				takeoverOnce.Do(func() {
					mock.mu.Lock()
					defer mock.mu.Unlock()
					item := mock.inputsByID["in-takeover-1"]
					owner := mock.owners[testOwnerA]
					owner.historyVersion++
					owner.lastHistorySeq += 2
					owner.history = append(owner.history,
						chatapi.HistoryRecordView{Seq: owner.lastHistorySeq - 1, Timestamp: time.Now().UTC(), Message: json.RawMessage(`{"role":"user","content":[{"type":"text","text":"takeover"}]}`)},
						chatapi.HistoryRecordView{Seq: owner.lastHistorySeq, Timestamp: time.Now().UTC(), Message: json.RawMessage(`{"role":"assistant","content":[{"type":"text","text":"worker2 reply"}]}`)},
					)
					mock.replies[testOwnerA] = append(mock.replies[testOwnerA], "worker2 reply")
					replyID := "reply-worker2"
					item.status = "done"
					item.finishedToken = "pat_worker2_took_over"
					item.leaseToken = ""
					item.finishResp = &chatapi.FinishResp{
						InputID:        "in-takeover-1",
						OwnerID:        testOwnerA,
						Status:         "done",
						HistoryVersion: owner.historyVersion,
						LastHistorySeq: owner.lastHistorySeq,
						ReplyMessageID: &replyID,
					}
					if owner.activeInputID == item.id {
						owner.activeInputID = ""
					}
				})
				writeJSON(w, http.StatusBadGateway, map[string]string{"error": "bad gateway"})
				return
			}
			mock.handler.ServeHTTP(w, r)
		}))
		defer finishProxy.Close()

		runnerCfg := config.Config{
			InternalURL:        finishProxy.URL,
			ServiceToken:       testSvcToken,
			WorkerID:           "worker-1",
			LeaseTTL:           15 * time.Second,
			MaxConcurrency:     2,
			PollMin:            15 * time.Millisecond,
			PollMax:            60 * time.Millisecond,
			HTTPTimeout:        5 * time.Second,
			ModelTimeout:       10 * time.Second,
			ShutdownTimeout:    2 * time.Second,
			MaxSteps:           8,
			ModelRetryAttempts: 1,
			InternalRetryDelay: 10 * time.Millisecond,
		}
		client := chatapi.NewClient(runnerCfg.InternalURL, runnerCfg.ServiceToken, runnerCfg.HTTPTimeout, nil)
		factory := models.NewFactory(models.FactoryOptions{Timeout: runnerCfg.ModelTimeout, Retry: ai.RetryConfig{MaxAttempts: 1}})
		r := New(runnerCfg, client, factory, Options{Logger: slog.New(slog.NewTextHandler(io.Discard, nil))})

		runBriefly(t, r)
		mock.waitStatus(t, "in-takeover-0", "done", 5*time.Second)

		mock.enqueueInput(testOwnerA, "in-takeover-1", "message", []chatapi.InternalMessageView{
			mkMsg("30000000-0000-0000-0000-000000000011", testDMA, testOwnerA, 2, "text", "takeover", nil),
		}, 0)

		deadline := time.Now().Add(5 * time.Second)
		for time.Now().Before(deadline) {
			r.sessions.mu.Lock()
			_, cached := r.sessions.sessions[testOwnerA]
			r.sessions.mu.Unlock()
			mock.mu.Lock()
			item := mock.inputsByID["in-takeover-1"]
			doneStatus := item != nil && item.status == "done"
			mock.mu.Unlock()
			if doneStatus && !cached {
				break
			}
			time.Sleep(15 * time.Millisecond)
		}

		r.sessions.mu.Lock()
		_, stillCached := r.sessions.sessions[testOwnerA]
		r.sessions.mu.Unlock()
		if stillCached {
			t.Fatal("expected Worker 1 to evict cached session when GetInputStatus reported lease_matches=false")
		}

		mock.mu.Lock()
		replies := slices.Clone(mock.replies[testOwnerA])
		mock.mu.Unlock()
		if !slices.Contains(replies, "worker2 reply") {
			t.Fatalf("expected worker2 reply to be preserved, got %v", replies)
		}

		// Also verify commitFinishWithRecovery directly returns 409 lease_superseded.
		_, err := r.commitFinishWithRecovery(t.Context(), "in-takeover-1", "pat_worker1_stale", chatapi.FinishReq{
			BaseHistoryVersion: 1,
			HistoryAppend:      []chatapi.HistoryRecordIn{},
		})
		apiErr, ok := errors.AsType[*chatapi.APIError](err)
		if !ok || apiErr.StatusCode != http.StatusConflict || apiErr.Code != "lease_superseded" {
			t.Fatalf("expected 409 lease_superseded from commitFinishWithRecovery, got %v", err)
		}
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

func TestM17_LeaseRenewerUsesClaimTimestampAcrossOwnerQueueDelay(t *testing.T) {
	t.Run("queue_delay_shortens_first_renew", func(t *testing.T) {
		mock := newMockChatServer(t, 300*time.Millisecond)
		r := newTestRunner(mock, 300*time.Millisecond, 5*time.Second)

		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{})
		mock.enqueueInput(testOwnerA, "in-m17-1", "message", nil, 0)
		// Claim directly so we can simulate ownerGate wait after claim.
		resp, err := r.client.Claim(t.Context(), chatapi.ClaimReq{WorkerID: "w1", LeaseTTLSecs: 1})
		if err != nil || !resp.Claimed || resp.Job == nil {
			t.Fatalf("claim failed: resp=%+v err=%v", resp, err)
		}
		claimedAtLocal := time.Now()
		// Simulate 120ms waiting behind ownerGate (exceeding interval = 300ms/3 = 100ms).
		time.Sleep(120 * time.Millisecond)

		renewSeen := make(chan time.Duration, 1)
		origHandler := mock.handler
		renewCalledAt := atomic.Bool{}
		proxy := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
			if strings.HasSuffix(req.URL.Path, "/renew") && renewCalledAt.CompareAndSwap(false, true) {
				renewSeen <- time.Since(claimedAtLocal)
			}
			origHandler.ServeHTTP(w, req)
		}))
		defer proxy.Close()
		r.client = chatapi.NewClient(proxy.URL, testSvcToken, 5*time.Second, nil)

		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		startRenewer := time.Now()
		var wg sync.WaitGroup
		wg.Go(func() {
			r.runLeaseRenewer(ctx, resp.Job.Lease, claimedAtLocal, func(error) {})
		})

		select {
		case <-renewSeen:
			waitAfterEnter := time.Since(startRenewer)
			// Without M-17, renewer would wait >= 50ms/100ms after entry; with M-17 initialDelay is 0.
			if waitAfterEnter > 45*time.Millisecond {
				t.Fatalf("first renew delayed by %v after renewer entry despite queue delay", waitAfterEnter)
			}
		case <-time.After(500 * time.Millisecond):
			t.Fatal("timed out waiting for immediate renew after queue delay")
		}
		cancel()
		wg.Wait()
	})

	t.Run("already_expired_on_entry_cancels_immediately", func(t *testing.T) {
		mock := newMockChatServer(t, 200*time.Millisecond)
		r := newTestRunner(mock, 200*time.Millisecond, 5*time.Second)

		now := time.Now().UTC()
		lost := make(chan error, 1)
		lease := chatapi.LeaseView{
			Token:     "pat_expired",
			InputID:   "in-expired",
			OwnerID:   testOwnerA,
			ClaimedAt: now,
			ExpiresAt: now.Add(200 * time.Millisecond),
		}
		claimedAtLocal := time.Now().Add(-300 * time.Millisecond)

		r.runLeaseRenewer(t.Context(), lease, claimedAtLocal, func(err error) {
			lost <- err
		})

		select {
		case err := <-lost:
			if !errors.Is(err, errLeaseLost) {
				t.Fatalf("expected errLeaseLost, got %v", err)
			}
		default:
			t.Fatal("expected immediate lease loss when localDeadline already elapsed")
		}
		if mock.renewCount.Load() != 0 {
			t.Fatalf("expected 0 renew calls when already expired, got %d", mock.renewCount.Load())
		}
	})
}

func TestH08_ShutdownTimeoutBoundsBlockingSessionClose(t *testing.T) {
	t.Run("runner_shutdown_bounded_when_session_close_blocks", func(t *testing.T) {
		started := make(chan struct{})
		releaseAI := make(chan struct{})
		var startOnce sync.Once
		aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_, _ = io.Copy(io.Discard, r.Body)
			startOnce.Do(func() { close(started) })
			<-releaseAI
			writeChatStop(w, "gpt-4o", "late", 10, 5)
		}))
		defer aiSrv.Close()
		defer close(releaseAI)

		mock := newMockChatServer(t, 15*time.Second)
		cfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: cfg})
		mock.enqueueInput(testOwnerA, "in-h08", "message", []chatapi.InternalMessageView{
			mkMsg("50000000-0000-0000-0000-000000000001", testDMA, testOwnerA, 1, "text", "hang", nil),
		}, 0)

		runnerCfg := config.Config{
			InternalURL:        mock.url(),
			ServiceToken:       testSvcToken,
			WorkerID:           "w-h08",
			LeaseTTL:           15 * time.Second,
			MaxConcurrency:     2,
			PollMin:            10 * time.Millisecond,
			PollMax:            30 * time.Millisecond,
			HTTPTimeout:        5 * time.Second,
			ModelTimeout:       10 * time.Second,
			ShutdownTimeout:    120 * time.Millisecond,
			MaxSteps:           4,
			ModelRetryAttempts: 1,
			InternalRetryDelay: 10 * time.Millisecond,
		}
		client := chatapi.NewClient(runnerCfg.InternalURL, runnerCfg.ServiceToken, runnerCfg.HTTPTimeout, nil)
		factory := models.NewFactory(models.FactoryOptions{Timeout: runnerCfg.ModelTimeout, Retry: ai.RetryConfig{MaxAttempts: 1}})
		r := New(runnerCfg, client, factory, Options{Logger: slog.New(slog.NewTextHandler(io.Discard, nil))})

		ctx, cancel := context.WithCancel(t.Context())
		done := make(chan struct{})
		go func() {
			defer close(done)
			_ = r.Run(ctx)
		}()

		select {
		case <-started:
		case <-time.After(3 * time.Second):
			t.Fatal("LLM request did not start")
		}
		// Give SendMessage a brief moment to acquire session runMu and enter HTTP wait.
		time.Sleep(30 * time.Millisecond)

		cancelAt := time.Now()
		cancel()
		select {
		case <-done:
			elapsed := time.Since(cancelAt)
			if elapsed > 450*time.Millisecond {
				t.Fatalf("Runner.Run took %v to shut down, exceeding ShutdownTimeout=%v", elapsed, runnerCfg.ShutdownTimeout)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("Runner.Run hung past ShutdownTimeout when session.Close blocked")
		}
	})

	t.Run("close_all_with_timeout_behavior", func(t *testing.T) {
		cache := newSessionCache()
		if !cache.CloseAllWithTimeout(0) {
			t.Fatal("empty sessionCache CloseAllWithTimeout(0) should return true")
		}

		block := make(chan struct{})
		inCall := make(chan struct{})
		var inCallOnce sync.Once
		ag, err := agent.New(agent.Config{
			Model: stubBlockingModel{onCall: func() {
				inCallOnce.Do(func() { close(inCall) })
				<-block
			}},
		})
		if err != nil {
			t.Fatalf("agent.New: %v", err)
		}
		store, err := history.NewFromContext(chatapi.ContextResp{})
		if err != nil {
			t.Fatalf("NewFromContext: %v", err)
		}
		sess, err := ag.OpenSession(t.Context(), store)
		if err != nil {
			t.Fatalf("OpenSession: %v", err)
		}
		var sendWG sync.WaitGroup
		defer func() {
			close(block)
			sendWG.Wait()
			_ = ag.Close()
		}()
		sendWG.Go(func() {
			_, _ = sess.SendMessage(t.Context(), ai.UserText("hold runMu"))
		})
		<-inCall
		time.Sleep(20 * time.Millisecond)

		cache.mu.Lock()
		cache.sessions[testOwnerA] = &ownerSession{agent: ag, session: sess}
		cache.mu.Unlock()

		start := time.Now()
		if cache.CloseAllWithTimeout(80 * time.Millisecond) {
			t.Fatal("expected CloseAllWithTimeout to return false when session.Close is blocked")
		}
		if elapsed := time.Since(start); elapsed < 60*time.Millisecond || elapsed > 300*time.Millisecond {
			t.Fatalf("expected CloseAllWithTimeout(80ms) to wait ~80ms, got %v", elapsed)
		}
	})
}

type stubBlockingModel struct {
	onCall func()
}

func (m stubBlockingModel) Generate(_ context.Context, _ *ai.Request) (*ai.Response, error) {
	if m.onCall != nil {
		m.onCall()
	}
	return &ai.Response{Message: ai.AssistantParts(ai.TextPart{Text: "ok"})}, nil
}

func TestL06_STTTruncationAndCombinedUsageCap(t *testing.T) {
	t.Run("stt_truncates_transcript_and_language", func(t *testing.T) {
		longText := strings.Repeat("语", 32500)
		longLang := strings.Repeat("z", 50)

		aiMux := http.NewServeMux()
		aiMux.HandleFunc("POST /v1/audio/transcriptions", func(w http.ResponseWriter, r *http.Request) {
			writeJSON(w, http.StatusOK, map[string]any{
				"text":     longText,
				"language": longLang,
				"usage":    map[string]any{"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
			})
		})
		aiMux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
			writeChatStop(w, "gpt-4o", "已收到长语音", 20, 10)
		})
		aiSrv := httptest.NewServer(aiMux)
		defer aiSrv.Close()

		mock := newMockChatServer(t, 15*time.Second)
		primaryCfg := mkModel("llm", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 64_000)
		sttCfg := mkModel("stt", chatapi.ProtocolOpenAISTT, "whisper-1", aiSrv.URL+"/v1", chatapi.ModelCapabilities{AudioInput: true}, 0)
		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: primaryCfg, STT: &sttCfg})

		const (
			voiceMsgID = "60000000-0000-0000-0000-000000000001"
			voiceAttID = "60000000-0000-0000-0000-000000000002"
		)
		mock.putAttachment(testOwnerA, voiceAttID, "long.ogg", "audio/ogg", []byte("OggS-long"))
		mock.enqueueInput(testOwnerA, "in-l06-stt", "message", []chatapi.InternalMessageView{
			mkMsg(voiceMsgID, testDMA, testOwnerA, 1, "audio", "[语音]", &chatapi.AttachmentView{
				ID: voiceAttID, FileName: "long.ogg", MIME: "audio/ogg", Size: 9, DurationMs: new(int32(5000)),
			}),
		}, 0)

		r := newTestRunner(mock, 15*time.Second, 5*time.Second)
		runBriefly(t, r)
		mock.waitStatus(t, "in-l06-stt", "done", 5*time.Second)

		mock.mu.Lock()
		tr := mock.transcripts[voiceMsgID]
		mock.mu.Unlock()
		if got := utf8.RuneCountInString(tr.Transcript); got != 32000 {
			t.Fatalf("expected transcript truncated to 32000 runes, got %d", got)
		}
		if got := utf8.RuneCountInString(tr.Language); got != 32 {
			t.Fatalf("expected language truncated to 32 runes, got %d", got)
		}
	})

	t.Run("combined_usage_capped_at_200_on_finish_and_fail", func(t *testing.T) {
		runCase := func(t *testing.T, failReminder bool) int {
			t.Helper()
			const (
				hostID = "77777777-7777-7777-7777-777777777777"
				taskID = "61000000-0000-0000-0000-000000000001"
				opID   = "62000000-0000-0000-0000-000000000001"
				evID   = "63000000-0000-0000-0000-000000000001"
				inID   = "64000000-0000-0000-0000-000000000001"
			)

			var turnStep atomic.Int32
			var inReminder atomic.Bool
			aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var req struct {
					Messages []struct {
						Role    string          `json:"role"`
						Content json.RawMessage `json:"content"`
					} `json:"messages"`
				}
				_ = json.NewDecoder(r.Body).Decode(&req)
				if len(req.Messages) > 0 && strings.Contains(string(req.Messages[len(req.Messages)-1].Content), "[系统提醒：尚未调用 resolve_recovery_operation]") {
					inReminder.Store(true)
					turnStep.Store(0)
				}
				step := turnStep.Add(1)
				if !inReminder.Load() {
					if step <= 110 {
						writeJSON(w, http.StatusOK, map[string]any{
							"id": "c-tool", "model": "gpt-4o",
							"choices": []map[string]any{{
								"finish_reason": "tool_calls",
								"message": map[string]any{
									"role": "assistant",
									"tool_calls": []map[string]any{{
										"id": fmt.Sprintf("call_p_%d", step), "type": "function",
										"function": map[string]any{"name": tasks.ToolQueryTasks, "arguments": `{}`},
									}},
								},
							}},
							"usage": map[string]any{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
						})
						return
					}
					writeChatStop(w, "gpt-4o", "核对中", 1, 1)
					return
				}

				if step <= 105 {
					writeJSON(w, http.StatusOK, map[string]any{
						"id": "c-rem-tool", "model": "gpt-4o",
						"choices": []map[string]any{{
							"finish_reason": "tool_calls",
							"message": map[string]any{
								"role": "assistant",
								"tool_calls": []map[string]any{{
									"id": fmt.Sprintf("call_r_%d", step), "type": "function",
									"function": map[string]any{"name": tasks.ToolQueryTasks, "arguments": `{}`},
								}},
							},
						}},
						"usage": map[string]any{"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
					})
					return
				}
				if failReminder {
					writeJSON(w, http.StatusBadRequest, map[string]any{"error": map[string]any{"message": "bad request"}})
					return
				}
				writeChatStop(w, "gpt-4o", "仍未调用", 1, 1)
			}))
			defer aiSrv.Close()

			mock := newMockChatServer(t, 30*time.Second)
			primaryCfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 64_000)
			mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: primaryCfg})
			mock.mu.Lock()
			mock.tasksByID[taskID] = chatapi.TaskView{
				ID: taskID, OwnerID: testOwnerA, DMID: testDMA, HostID: hostID, HostName: "Office-PC",
				TaskKind: "harness", Executor: "codex", WorkDir: "/srv/app", Title: "task", Status: "waiting",
				Operations: []chatapi.TaskOperationView{{
					ID: opID, TaskID: taskID, Seq: 1, Kind: "create", ToolName: "harness_create",
					Status: "waiting", DispatchState: "awaiting_reconcile",
					ReconcileStatus: new("pending"), ReconcileReason: new("offline_reconnect"), ReconcileEventID: new(evID),
				}},
			}
			mock.mu.Unlock()
			mock.enqueueDeviceEvent(testOwnerA, inID, chatapi.ClaimDeviceEventView{
				EventID: evID, ExternalEventID: "srv:offline_reconcile:" + opID,
				TaskID: taskID, OperationID: new(opID), HostID: hostID, HostName: "Office-PC",
				TaskKind: "harness", Executor: "codex", WorkDir: "/srv/app", Title: "task",
				TaskStatus: "waiting", EventKind: "waiting", OccurredAt: time.Now().UTC(),
				Reconcile: &chatapi.ClaimReconcileView{
					TaskID: taskID, OperationID: opID, Reason: "offline_reconnect",
					Status: "pending", AllowedDecisions: []string{"continue"},
				},
			})

			runnerCfg := config.Config{
				InternalURL:        mock.url(),
				ServiceToken:       testSvcToken,
				WorkerID:           "w-l06",
				LeaseTTL:           30 * time.Second,
				MaxConcurrency:     2,
				PollMin:            15 * time.Millisecond,
				PollMax:            60 * time.Millisecond,
				HTTPTimeout:        5 * time.Second,
				ModelTimeout:       10 * time.Second,
				ShutdownTimeout:    2 * time.Second,
				MaxSteps:           150,
				ModelRetryAttempts: 1,
				InternalRetryDelay: 10 * time.Millisecond,
			}
			client := chatapi.NewClient(runnerCfg.InternalURL, runnerCfg.ServiceToken, runnerCfg.HTTPTimeout, nil)
			factory := models.NewFactory(models.FactoryOptions{Timeout: runnerCfg.ModelTimeout, Retry: ai.RetryConfig{MaxAttempts: 1}})
			r := New(runnerCfg, client, factory, Options{Logger: slog.New(slog.NewTextHandler(io.Discard, nil))})

			runBriefly(t, r)
			wantStatus := "done"
			if failReminder {
				wantStatus = "failed"
			}
			mock.waitStatus(t, inID, wantStatus, 10*time.Second)

			mock.mu.Lock()
			defer mock.mu.Unlock()
			return len(mock.usage)
		}

		if got := runCase(t, false); got != maxUsageRecordsLimit {
			t.Fatalf("expected finish usage capped to %d, got %d", maxUsageRecordsLimit, got)
		}
		if got := runCase(t, true); got != maxUsageRecordsLimit {
			t.Fatalf("expected fail usage capped to %d, got %d", maxUsageRecordsLimit, got)
		}
	})
}

func TestL07_FailRetryLoggingAndSecretScrubbing(t *testing.T) {
	const (
		svcSecret     = "svc-secret-token-value-12345"
		leaseSecret1  = "lease-secret-token-turn-1"
		leaseSecret2  = "lease-secret-token-turn-2"
		primarySecret = "sk-primary-secret-value-999"
		summarySecret = "sk-summary-secret-value-888"
		sttSecret1    = "sk-stt-secret-value-777-turn1"
		sttSecret2    = "sk-stt-secret-value-777-turn2"
	)

	t.Run("commitFailWithRetry_logs_redacted_4xx_and_exhaustion", func(t *testing.T) {
		var statusCode atomic.Int32
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			code := int(statusCode.Load())
			writeJSON(w, code, map[string]string{
				"code":  "fail_err",
				"error": fmt.Sprintf("rejected svc=%s lease=%s stt=%s", svcSecret, leaseSecret1, sttSecret1),
			})
		}))
		defer srv.Close()

		var logBuf bytes.Buffer
		logger := slog.New(slog.NewTextHandler(&logBuf, nil))
		cfg := config.Config{
			InternalURL:        srv.URL,
			ServiceToken:       svcSecret,
			HTTPTimeout:        2 * time.Second,
			InternalRetryDelay: 5 * time.Millisecond,
		}
		client := chatapi.NewClient(cfg.InternalURL, cfg.ServiceToken, cfg.HTTPTimeout, nil)
		r := New(cfg, client, models.NewFactory(models.FactoryOptions{}), Options{Logger: logger})

		secrets := []string{svcSecret, leaseSecret1, primarySecret, summarySecret, sttSecret1}

		// Permanent 4xx failure.
		statusCode.Store(http.StatusBadRequest)
		r.commitFailWithRetry(t.Context(), "in-4xx", leaseSecret1, chatapi.FailReq{
			ErrorCode:    "bad",
			ErrorMessage: fmt.Sprintf("boom primary=%s summary=%s", primarySecret, summarySecret),
		}, secrets)
		out4xx := logBuf.String()
		if !strings.Contains(out4xx, "fail commit rejected permanently") {
			t.Fatalf("expected 4xx warning log, got %s", out4xx)
		}
		for _, sec := range secrets {
			if strings.Contains(out4xx, sec) {
				t.Fatalf("4xx log leaked secret %q: %s", sec, out4xx)
			}
		}

		// Exhausted retries (503).
		logBuf.Reset()
		statusCode.Store(http.StatusServiceUnavailable)
		r.commitFailWithRetry(t.Context(), "in-503", leaseSecret1, chatapi.FailReq{
			ErrorCode:    "unavailable",
			ErrorMessage: fmt.Sprintf("err lease=%s stt=%s", leaseSecret1, sttSecret1),
		}, secrets)
		out503 := logBuf.String()
		if !strings.Contains(out503, "fail commit exhausted retries") {
			t.Fatalf("expected retry exhaustion error log, got %s", out503)
		}
		for _, sec := range secrets {
			if strings.Contains(out503, sec) {
				t.Fatalf("exhaustion log leaked secret %q: %s", sec, out503)
			}
		}
	})

	t.Run("sdkLoggerAdapter_redacts_all_secrets_and_refreshes_on_cached_reuse", func(t *testing.T) {
		mock := newMockChatServer(t, 15*time.Second)
		aiSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			writeChatStop(w, "gpt-4o", "ok", 5, 5)
		}))
		defer aiSrv.Close()

		primaryCfg := mkModel("p", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
		primaryCfg.APIKey = primarySecret
		summaryCfg := mkModel("sum", chatapi.ProtocolGemini, "gemini-2.5-flash", "http://127.0.0.1:1/bad", chatapi.ModelCapabilities{}, 32_000)
		summaryCfg.APIKey = summarySecret
		sttCfg1 := mkModel("stt", chatapi.ProtocolOpenAISTT, "whisper-1", aiSrv.URL+"/v1", chatapi.ModelCapabilities{AudioInput: true}, 0)
		sttCfg1.APIKey = sttSecret1

		mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{
			Primary: primaryCfg, Summary: &summaryCfg, STT: &sttCfg1,
		})
		mock.enqueueInput(testOwnerA, "in-l07-1", "message", nil, 0)
		claim1, err := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil).Claim(t.Context(), chatapi.ClaimReq{WorkerID: "w1", LeaseTTLSecs: 15})
		if err != nil || !claim1.Claimed || claim1.Job == nil {
			t.Fatalf("claim failed: %v", err)
		}
		job1 := *claim1.Job
		job1.Lease.Token = leaseSecret1
		// Restore mock item leaseToken so LoadFullContext accepts leaseSecret1.
		mock.mu.Lock()
		mock.inputsByID["in-l07-1"].leaseToken = leaseSecret1
		mock.mu.Unlock()

		var logBuf bytes.Buffer
		logger := slog.New(slog.NewTextHandler(&logBuf, &slog.HandlerOptions{Level: slog.LevelDebug}))
		cfg := config.Config{
			InternalURL:  mock.url(),
			ServiceToken: svcSecret,
		}
		client := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil)
		factory := models.NewFactory(models.FactoryOptions{Timeout: 5 * time.Second})
		cache := newSessionCache()
		defer cache.CloseAll()

		sess1, err := cache.GetOrOpen(t.Context(), job1, client, task.NewManager(tasks.NewHTTPStore(client)), factory, cfg, nil, logger)
		if err != nil {
			t.Fatalf("GetOrOpen turn 1: %v", err)
		}
		// Copy sdkLoggerAdapter by value (matching passing into agent.New/buildCompactor) and emit secrets.
		logAdapter := sdkLoggerAdapter{logger: logger, store: sess1.secrets}
		logAdapter.Warn("turn1 msg svc="+svcSecret+" lease="+leaseSecret1+" p="+primarySecret+" sum="+summarySecret+" stt="+sttSecret1,
			"err", errors.New("detail "+leaseSecret1+" "+sttSecret1))

		out1 := logBuf.String()
		for _, sec := range []string{svcSecret, leaseSecret1, primarySecret, summarySecret, sttSecret1} {
			if strings.Contains(out1, sec) {
				t.Fatalf("turn 1 sdkLoggerAdapter leaked %q: %s", sec, out1)
			}
		}
		cache.Release(sess1)

		// Reuse cached session on Turn 2 with new Lease.Token and STT.APIKey.
		logBuf.Reset()
		job2 := job1
		job2.Lease.Token = leaseSecret2
		sttCfg2 := sttCfg1
		sttCfg2.APIKey = sttSecret2
		job2.Models.STT = &sttCfg2

		sess2, err := cache.GetOrOpen(t.Context(), job2, client, task.NewManager(tasks.NewHTTPStore(client)), factory, cfg, nil, logger)
		if err != nil {
			t.Fatalf("GetOrOpen turn 2: %v", err)
		}
		if sess2 != sess1 {
			t.Fatal("expected cached ownerSession reuse when fingerprint matches")
		}
		cache.Release(sess2)
		logAdapter.Info("turn2 msg lease="+leaseSecret2+" stt="+sttSecret2, "detail", svcSecret+" "+primarySecret)
		out2 := logBuf.String()
		for _, sec := range []string{svcSecret, leaseSecret2, primarySecret, summarySecret, sttSecret2} {
			if strings.Contains(out2, sec) {
				t.Fatalf("turn 2 reused sdkLoggerAdapter leaked %q: %s", sec, out2)
			}
		}
	})
}

func TestM18_SessionCacheLRUAndIdleTTL(t *testing.T) {
	openOwner := func(
		t *testing.T,
		cache *sessionCache,
		mock *mockChatServer,
		client *chatapi.Client,
		taskMgr *task.Manager,
		factory *models.Factory,
		ownerID, agentID, dmID, modelID string,
		closedCount *atomic.Int32,
	) *ownerSession {
		t.Helper()
		primaryCfg := mkModel("m-"+ownerID+"-"+modelID, chatapi.ProtocolOpenAIChat, modelID, "http://127.0.0.1:1/v1", chatapi.ModelCapabilities{}, 32_000)
		mock.mu.Lock()
		if _, ok := mock.owners[ownerID]; !ok {
			mock.owners[ownerID] = &mockOwnerState{
				ownerID:     ownerID,
				agentUserID: agentID,
				dmID:        dmID,
				displayName: "小助",
				models:      chatapi.ClaimModelsView{Primary: primaryCfg},
			}
		} else {
			mock.owners[ownerID].models.Primary = primaryCfg
		}
		mock.mu.Unlock()

		inputID := fmt.Sprintf("in-%s-%s-%d", ownerID, modelID, time.Now().UnixNano())
		mock.enqueueInput(ownerID, inputID, "message", nil, 0)
		claimResp, err := client.Claim(t.Context(), chatapi.ClaimReq{WorkerID: "w-cache", LeaseTTLSecs: 30})
		if err != nil || !claimResp.Claimed || claimResp.Job == nil {
			t.Fatalf("Claim(%s): err=%v claimed=%v", ownerID, err, claimResp.Claimed)
		}
		job := *claimResp.Job
		if job.Lease.OwnerID != ownerID {
			t.Fatalf("claimed unexpected owner %s, want %s", job.Lease.OwnerID, ownerID)
		}
		closePlugin := agent.HooksPlugin("track-close", agent.Hooks{
			SessionChange: func(_ context.Context, ev agent.SessionChangeEvent) {
				if ev.Kind == agent.SessionChangeClosed {
					closedCount.Add(1)
				}
			},
		})
		sess, err := cache.GetOrOpen(t.Context(), job, client, taskMgr, factory, config.Config{}, []agent.Plugin{closePlugin}, slog.New(slog.NewTextHandler(io.Discard, nil)))
		if err != nil {
			t.Fatalf("GetOrOpen(%s): %v", ownerID, err)
		}
		// Mark mock item done so subsequent claims target the next enqueued owner.
		mock.mu.Lock()
		mock.inputsByID[inputID].status = "done"
		mock.owners[ownerID].activeInputID = ""
		mock.mu.Unlock()
		return sess
	}

	t.Run("lru_evicts_least_recently_used_idle_session", func(t *testing.T) {
		mock := newMockChatServer(t, 30*time.Second)
		client := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil)
		taskMgr := task.NewManager(tasks.NewHTTPStore(client))
		factory := models.NewFactory(models.FactoryOptions{Timeout: 5 * time.Second})
		defer factory.Close()

		var nowMu sync.Mutex
		fakeNow := time.Date(2027, 1, 2, 10, 0, 0, 0, time.UTC)
		cache := newSessionCacheWithOptions(2, 30*time.Minute)
		cache.now = func() time.Time {
			nowMu.Lock()
			defer nowMu.Unlock()
			return fakeNow
		}
		defer cache.CloseAll()

		var closedA, closedB, closedC atomic.Int32
		sA := openOwner(t, cache, mock, client, taskMgr, factory, "owner-a", "ag-a", "dm-a", "gpt-4o", &closedA)
		cache.Release(sA)

		nowMu.Lock()
		fakeNow = fakeNow.Add(time.Second)
		nowMu.Unlock()

		sB := openOwner(t, cache, mock, client, taskMgr, factory, "owner-b", "ag-b", "dm-b", "gpt-4o", &closedB)
		cache.Release(sB)

		// Touch owner-a so owner-b becomes the LRU idle session.
		nowMu.Lock()
		fakeNow = fakeNow.Add(time.Second)
		nowMu.Unlock()
		sA2 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-a", "ag-a", "dm-a", "gpt-4o", &closedA)
		if sA2 != sA {
			t.Fatal("expected owner-a cache hit")
		}
		cache.Release(sA2)

		// Opening owner-c exceeds maxSessions=2 and must evict owner-b (LRU), keeping owner-a.
		nowMu.Lock()
		fakeNow = fakeNow.Add(time.Second)
		nowMu.Unlock()
		sC := openOwner(t, cache, mock, client, taskMgr, factory, "owner-c", "ag-c", "dm-c", "gpt-4o", &closedC)
		cache.Release(sC)

		cache.mu.Lock()
		_, hasA := cache.sessions["owner-a"]
		_, hasB := cache.sessions["owner-b"]
		_, hasC := cache.sessions["owner-c"]
		cacheLen := len(cache.sessions)
		cache.mu.Unlock()

		if cacheLen != 2 || !hasA || hasB || !hasC {
			t.Fatalf("unexpected cache state after LRU eviction: len=%d hasA=%v hasB=%v hasC=%v", cacheLen, hasA, hasB, hasC)
		}
		if closedB.Load() != 1 || closedA.Load() != 0 || closedC.Load() != 0 {
			t.Fatalf("unexpected close counts: A=%d B=%d C=%d", closedA.Load(), closedB.Load(), closedC.Load())
		}
	})

	t.Run("in_use_overshoot_protected_and_trimmed_on_release", func(t *testing.T) {
		mock := newMockChatServer(t, 30*time.Second)
		client := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil)
		taskMgr := task.NewManager(tasks.NewHTTPStore(client))
		factory := models.NewFactory(models.FactoryOptions{Timeout: 5 * time.Second})
		defer factory.Close()

		cache := newSessionCacheWithOptions(2, 30*time.Minute)
		defer cache.CloseAll()

		var closedA, closedB, closedC atomic.Int32
		// Hold all 3 sessions concurrently (inUse == 1).
		sA := openOwner(t, cache, mock, client, taskMgr, factory, "owner-a", "ag-a", "dm-a", "gpt-4o", &closedA)
		sB := openOwner(t, cache, mock, client, taskMgr, factory, "owner-b", "ag-b", "dm-b", "gpt-4o", &closedB)
		sC := openOwner(t, cache, mock, client, taskMgr, factory, "owner-c", "ag-c", "dm-c", "gpt-4o", &closedC)

		cache.mu.Lock()
		overshootLen := len(cache.sessions)
		cache.mu.Unlock()
		if overshootLen != 3 {
			t.Fatalf("expected temporary overshoot len=3 while all 3 sessions inUse, got %d", overshootLen)
		}
		if closedA.Load()+closedB.Load()+closedC.Load() != 0 {
			t.Fatal("in-use sessions must not be closed during temporary overshoot")
		}

		// Releasing sA makes it idle while len==3 > 2, so sA is evicted immediately back down to cap=2.
		cache.Release(sA)
		cache.mu.Lock()
		afterReleaseALen := len(cache.sessions)
		_, hasA := cache.sessions["owner-a"]
		cache.mu.Unlock()
		if afterReleaseALen != 2 || hasA || closedA.Load() != 1 {
			t.Fatalf("expected sA trimmed on Release: len=%d hasA=%v closedA=%d", afterReleaseALen, hasA, closedA.Load())
		}

		cache.Release(sB)
		cache.Release(sC)
		cache.mu.Lock()
		finalLen := len(cache.sessions)
		cache.mu.Unlock()
		if finalLen != 2 || closedB.Load() != 0 || closedC.Load() != 0 {
			t.Fatalf("expected remaining 2 sessions retained after Release: len=%d closedB=%d closedC=%d", finalLen, closedB.Load(), closedC.Load())
		}
	})

	t.Run("evict_and_supersede_defer_close_until_final_release", func(t *testing.T) {
		mock := newMockChatServer(t, 30*time.Second)
		client := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil)
		taskMgr := task.NewManager(tasks.NewHTTPStore(client))
		factory := models.NewFactory(models.FactoryOptions{Timeout: 5 * time.Second})
		defer factory.Close()

		cache := newSessionCacheWithOptions(4, 30*time.Minute)
		defer cache.CloseAll()

		var closedA, closedB1, closedB2 atomic.Int32
		sA := openOwner(t, cache, mock, client, taskMgr, factory, "owner-a", "ag-a", "dm-a", "gpt-4o", &closedA)
		cache.Evict("owner-a")

		cache.mu.Lock()
		_, hasA := cache.sessions["owner-a"]
		cache.mu.Unlock()
		if hasA {
			t.Fatal("expected Evict to remove owner-a from cache immediately")
		}
		if closedA.Load() != 0 {
			t.Fatal("expected Evict to defer Close while inUse > 0")
		}
		cache.Release(sA)
		if closedA.Load() != 1 {
			t.Fatalf("expected final Release to close deferred session, got closedA=%d", closedA.Load())
		}

		// Fingerprint supersession while sB1 is still inUse.
		sB1 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-b", "ag-b", "dm-b", "gpt-4o", &closedB1)
		sB2 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-b", "ag-b", "dm-b", "gpt-4.1", &closedB2)
		if sB2 == sB1 {
			t.Fatal("expected new session when model ID changed")
		}
		if closedB1.Load() != 0 {
			t.Fatal("expected superseded in-use session to stay open until Release")
		}
		cache.Release(sB1)
		if closedB1.Load() != 1 || closedB2.Load() != 0 {
			t.Fatalf("expected sB1 closed on final Release and sB2 intact: B1=%d B2=%d", closedB1.Load(), closedB2.Load())
		}
		cache.Release(sB2)
	})

	t.Run("idle_ttl_sweep_and_getoropen_expiration", func(t *testing.T) {
		mock := newMockChatServer(t, 30*time.Second)
		client := chatapi.NewClient(mock.url(), testSvcToken, 5*time.Second, nil)
		taskMgr := task.NewManager(tasks.NewHTTPStore(client))
		factory := models.NewFactory(models.FactoryOptions{Timeout: 5 * time.Second})
		defer factory.Close()

		var nowMu sync.Mutex
		fakeNow := time.Date(2027, 1, 2, 12, 0, 0, 0, time.UTC)
		cache := newSessionCacheWithOptions(4, 10*time.Minute)
		cache.now = func() time.Time {
			nowMu.Lock()
			defer nowMu.Unlock()
			return fakeNow
		}
		defer cache.CloseAll()

		var closedA, closedB, closedC atomic.Int32
		sA := openOwner(t, cache, mock, client, taskMgr, factory, "owner-a", "ag-a", "dm-a", "gpt-4o", &closedA)
		cache.Release(sA) // idle
		sB := openOwner(t, cache, mock, client, taskMgr, factory, "owner-b", "ag-b", "dm-b", "gpt-4o", &closedB)
		// sB remains inUse == 1
		sC1 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-c", "ag-c", "dm-c", "gpt-4o", &closedC)
		cache.Release(sC1) // idle

		// Advance clock past idleTTL (10m).
		nowMu.Lock()
		fakeNow = fakeNow.Add(11 * time.Minute)
		nowMu.Unlock()

		// SweepExpired should close idle owner-a and owner-c, but spare in-use owner-b.
		if swept := cache.SweepExpired(); swept != 2 {
			t.Fatalf("expected SweepExpired to evict 2 idle sessions, got %d", swept)
		}
		if closedA.Load() != 1 || closedC.Load() != 1 || closedB.Load() != 0 {
			t.Fatalf("unexpected close counts after SweepExpired: A=%d B=%d C=%d", closedA.Load(), closedB.Load(), closedC.Load())
		}

		// Also verify GetOrOpen expires an idle entry before reusing when clock advances without prior SweepExpired.
		sC2 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-c", "ag-c", "dm-c", "gpt-4o", &closedC)
		cache.Release(sC2)
		nowMu.Lock()
		fakeNow = fakeNow.Add(11 * time.Minute)
		nowMu.Unlock()
		sC3 := openOwner(t, cache, mock, client, taskMgr, factory, "owner-c", "ag-c", "dm-c", "gpt-4o", &closedC)
		if sC3 == sC2 {
			t.Fatal("expected GetOrOpen to expire idle session past TTL instead of reusing it")
		}
		if closedC.Load() != 2 {
			t.Fatalf("expected expired sC2 to be closed on GetOrOpen, got closedC=%d", closedC.Load())
		}
		cache.Release(sC3)
		cache.Release(sB)
	})
}

func TestM18_RunnerPeriodicSweepAndFactoryClose(t *testing.T) {
	var newConns atomic.Int32
	aiMux := http.NewServeMux()
	aiMux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		writeChatStop(w, "gpt-4o", "ok", 5, 5)
	})
	aiSrv := httptest.NewUnstartedServer(aiMux)
	aiSrv.Config.ConnState = func(_ net.Conn, state http.ConnState) {
		if state == http.StateNew {
			newConns.Add(1)
		}
	}
	aiSrv.Start()
	defer aiSrv.Close()

	mock := newMockChatServer(t, 15*time.Second)
	primaryCfg := mkModel("m1", chatapi.ProtocolOpenAIChat, "gpt-4o", aiSrv.URL+"/v1", chatapi.ModelCapabilities{Tools: true}, 32_000)
	mock.addOwner(testOwnerA, testAgentA, testDMA, "", chatapi.ClaimModelsView{Primary: primaryCfg})
	mock.enqueueInput(testOwnerA, "in-m18-1", "message", []chatapi.InternalMessageView{
		mkMsg("70000000-0000-0000-0000-000000000001", testDMA, testOwnerA, 1, "text", "hello", nil),
	}, 0)

	cfg := config.Config{
		InternalURL:        mock.url(),
		ServiceToken:       testSvcToken,
		WorkerID:           "w-m18",
		LeaseTTL:           15 * time.Second,
		MaxConcurrency:     2,
		PollMin:            15 * time.Millisecond,
		PollMax:            40 * time.Millisecond,
		HTTPTimeout:        5 * time.Second,
		ModelTimeout:       5 * time.Second,
		ShutdownTimeout:    2 * time.Second,
		MaxSteps:           4,
		ModelRetryAttempts: 1,
		InternalRetryDelay: 10 * time.Millisecond,
	}
	client := chatapi.NewClient(cfg.InternalURL, cfg.ServiceToken, cfg.HTTPTimeout, nil)
	factory := models.NewFactory(models.FactoryOptions{Timeout: cfg.ModelTimeout, Retry: ai.RetryConfig{MaxAttempts: 1}})
	r := New(cfg, client, factory, Options{
		Logger:         slog.New(slog.NewTextHandler(io.Discard, nil)),
		MaxSessions:    4,
		SessionIdleTTL: 50 * time.Millisecond,
	})

	ctx, cancel := context.WithCancel(t.Context())
	done := make(chan error, 1)
	go func() {
		done <- r.Run(ctx)
	}()

	mock.waitStatus(t, "in-m18-1", "done", 5*time.Second)

	// Periodic TTL sweep inside Runner.Run should evict the idle session cleanly.
	deadline := time.Now().Add(2 * time.Second)
	for {
		r.sessions.mu.Lock()
		n := len(r.sessions.sessions)
		r.sessions.mu.Unlock()
		if n == 0 {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("expected Runner.Run periodic sweep to evict idle session, still had %d", n)
		}
		time.Sleep(15 * time.Millisecond)
	}

	connsBeforeExit := newConns.Load()
	if connsBeforeExit != 1 {
		t.Fatalf("expected 1 pooled model connection before Runner exit, got %d", connsBeforeExit)
	}

	cancel()
	if err := <-done; err != nil {
		t.Fatalf("Runner.Run: %v", err)
	}

	// Runner.Run exit must call r.factory.Close(), closing idle pooled model connections.
	m, _, err := factory.BuildLLM(t.Context(), primaryCfg)
	if err != nil {
		t.Fatalf("BuildLLM: %v", err)
	}
	if _, err := m.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("after close")}}); err != nil {
		t.Fatalf("Generate after Runner.Run exit: %v", err)
	}
	if got := newConns.Load(); got <= connsBeforeExit {
		t.Fatalf("expected new TCP connection after Runner.Run closed factory idle pool (before=%d after=%d)", connsBeforeExit, got)
	}
}
