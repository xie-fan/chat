package tasks

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/task"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	chattools "github.com/xie-fan/chat/agentd/internal/tools"
)

func TestHTTPStoreForbidsReceiptAndEventWritesFromGo(t *testing.T) {
	store := NewHTTPStore(chatapi.NewClient("http://127.0.0.1:1", "tok", time.Second, nil))
	mgr := task.NewManager(store)

	_, err := mgr.RecordReceipt(t.Context(), task.ReceiptRequest{
		TaskID:  "11111111-1111-1111-1111-111111111111",
		OpID:    "22222222-2222-2222-2222-222222222222",
		Receipt: task.Receipt{ID: "r1", Status: "accepted"},
	})
	if !errors.Is(err, ErrHostOnlyMutation) {
		t.Fatalf("RecordReceipt err = %v, want ErrHostOnlyMutation", err)
	}

	_, err = mgr.ReceiveEvent(t.Context(), task.Event{
		ID:     "ev-1",
		TaskID: "11111111-1111-1111-1111-111111111111",
		Kind:   task.EventCompleted,
	})
	if !errors.Is(err, ErrHostOnlyMutation) {
		t.Fatalf("ReceiveEvent err = %v, want ErrHostOnlyMutation", err)
	}
}

func TestDeterministicIDDerivationIsStableAcrossPathVariants(t *testing.T) {
	const (
		inputA = "aaaaaaaa-1111-1111-1111-111111111111"
		inputB = "bbbbbbbb-1111-1111-1111-111111111111"
		hostID = "cccccccc-2222-2222-2222-222222222222"
	)
	t1, op1 := DeriveCreateIDs(inputA, "local_tool", hostID, "list_dir", `C:\Repo\Chat\`)
	t2, op2 := DeriveCreateIDs(inputA, "local_tool", hostID, "list_dir", "c:/repo/chat")
	if !chattools.IsValidUUID(t1) || !chattools.IsValidUUID(op1) {
		t.Fatalf("derived IDs must be valid UUIDs: task=%q op=%q", t1, op1)
	}
	if t1 != t2 || op1 != op2 {
		t.Fatalf("path normalization drift: (%s,%s) != (%s,%s)", t1, op1, t2, op2)
	}
	if t1 == op1 {
		t.Fatalf("task_id and op_id must differ: %s", t1)
	}
	t3, op3 := DeriveCreateIDs(inputB, "local_tool", hostID, "list_dir", "c:/repo/chat")
	if t3 == t1 || op3 == op1 {
		t.Fatalf("different input_id must produce distinct IDs")
	}
	if DeriveAppendOpID(inputA, t1) == DeriveCancelOpID(inputA, t1, "") {
		t.Fatalf("append and cancel op_ids must differ")
	}

	// Unix paths are case-sensitive and must never collide across case differences,
	// while dot/trailing slash normalization still matches Rust normalize_host_path_key.
	u1, uop1 := DeriveCreateIDs(inputA, "harness", hostID, "codex", "/srv/App/")
	u2, uop2 := DeriveCreateIDs(inputA, "harness", hostID, "codex", "/srv/./App")
	u3, uop3 := DeriveCreateIDs(inputA, "harness", hostID, "codex", "/srv/app")
	if u1 != u2 || uop1 != uop2 {
		t.Fatalf("unix dot/slash normalization drift: (%s,%s) != (%s,%s)", u1, uop1, u2, uop2)
	}
	if u1 == u3 || uop1 == uop3 {
		t.Fatalf("unix case-different paths must not collide: /srv/App vs /srv/app")
	}

	// Windows \\?\ prefix and drive casing stay equivalent.
	w1, wop1 := DeriveCreateIDs(inputA, "local_tool", hostID, "list_dir", `\\?\C:\Repo\.\Chat\`)
	if w1 != t1 || wop1 != op1 {
		t.Fatalf("windows extended path should normalize identically to c:/repo/chat")
	}

	// Project IDs are case-sensitive and never treated as filesystem paths.
	p1, pop1 := DeriveCreateProjectIDs(inputA, "harness", hostID, "codex", "Proj-A")
	p2, pop2 := DeriveCreateProjectIDs(inputA, "harness", hostID, "codex", "proj-a")
	if p1 == p2 || pop1 == pop2 {
		t.Fatalf("case-different project IDs must not collide: Proj-A vs proj-a")
	}
	pPathLike1, _ := DeriveCreateProjectIDs(inputA, "harness", hostID, "codex", `C:\NativeProj`)
	pPathLike2, _ := DeriveCreateProjectIDs(inputA, "harness", hostID, "codex", `c:\nativeproj`)
	dirSame, _ := DeriveCreateIDs(inputA, "harness", hostID, "codex", `C:\NativeProj`)
	if pPathLike1 == pPathLike2 || pPathLike1 == dirSame {
		t.Fatalf("project ID must not be treated as a Windows path or collide with work_dir")
	}
}

func TestTaskPluginToolsReplayConflictAndDeviceEventIsolation(t *testing.T) {
	const (
		svcToken = "service-token-for-task-plugin-unit-test-123456"
		inputID  = "11111111-1111-1111-1111-111111111111"
		leaseTok = "pat_task_plugin_lease"
		hostID   = "22222222-2222-2222-2222-222222222222"
		attID    = "33333333-3333-3333-3333-333333333333"
		msgID    = "44444444-4444-4444-4444-444444444444"
	)

	var (
		mu       sync.Mutex
		opsByID  = map[string]chatapi.OperateTaskReq{}
		tasksMap = map[string]chatapi.TaskView{}
	)

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{id}/hosts", func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode([]chatapi.PersonalAgentHostView{{
			HostID:            hostID,
			Name:              "Office-PC",
			OS:                "Windows",
			Online:            false,
			PersonalAgentV1:   false,
			MyRole:            "owner",
			LocalToolsEnabled: true,
			ApprovalMode:      "auto_read",
			DefaultHarness:    "codex",
			AllowedRoots:      []string{`C:\work\explicit`},
			Harnesses:         []chatapi.HostHarnessView{{ID: "codex", Enabled: true}},
		}})
	})
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/operate", func(w http.ResponseWriter, r *http.Request) {
		var req chatapi.OperateTaskReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		defer mu.Unlock()
		if prev, exists := opsByID[req.OpID]; exists {
			prevJSON, _ := json.Marshal(prev)
			curJSON, _ := json.Marshal(req)
			if string(prevJSON) != string(curJSON) {
				w.WriteHeader(http.StatusConflict)
				_ = json.NewEncoder(w).Encode(map[string]string{
					"code":  "operation_conflict",
					"error": "operation_id already exists with different parameters",
				})
				return
			}
			tv := tasksMap[req.TaskID]
			var op chatapi.TaskOperationView
			for _, candidate := range tv.Operations {
				if candidate.ID == req.OpID {
					op = candidate
					break
				}
			}
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op, Replayed: true})
			return
		}

		opsByID[req.OpID] = req
		tv, ok := tasksMap[req.TaskID]
		now := time.Now().UTC()
		switch req.Kind {
		case "create":
			st := "queued"
			needApproval := false
			if req.TaskKind == "local_tool" && (req.Executor == "write_file" || req.Executor == "run_command") {
				st = "waiting"
				needApproval = true
			}
			op := chatapi.TaskOperationView{
				ID:               req.OpID,
				TaskID:           req.TaskID,
				Seq:              1,
				Kind:             "create",
				ToolName:         req.Executor,
				Status:           st,
				ApprovalRequired: needApproval,
				Instruction:      req.Instruction,
				AttachmentIDs:    req.AttachmentIDs,
				CreatedAt:        now,
				UpdatedAt:        now,
			}
			tv = chatapi.TaskView{
				ID:             req.TaskID,
				HostID:         req.HostID,
				HostName:       "Office-PC",
				HostOnline:     false,
				TaskKind:       req.TaskKind,
				Executor:       req.Executor,
				WorkDir:        req.WorkDir,
				Title:          req.Title,
				Status:         st,
				ApprovalPolicy: "owner",
				Operations:     []chatapi.TaskOperationView{op},
				CreatedAt:      now,
				UpdatedAt:      now,
			}
			tasksMap[req.TaskID] = tv
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op})
		case "append":
			if !ok {
				w.WriteHeader(http.StatusNotFound)
				return
			}
			op := chatapi.TaskOperationView{
				ID:          req.OpID,
				TaskID:      req.TaskID,
				Seq:         int64(len(tv.Operations) + 1),
				Kind:        "append",
				ToolName:    "harness_append",
				Status:      "queued",
				Instruction: req.Instruction,
				CreatedAt:   now,
				UpdatedAt:   now,
			}
			tv.Operations = append(tv.Operations, op)
			tasksMap[req.TaskID] = tv
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op})
		case "cancel":
			if !ok {
				w.WriteHeader(http.StatusNotFound)
				return
			}
			tv.Status = "canceled"
			op := chatapi.TaskOperationView{
				ID:        req.OpID,
				TaskID:    req.TaskID,
				Seq:       int64(len(tv.Operations) + 1),
				Kind:      "cancel",
				ToolName:  "cancel",
				Status:    "canceled",
				CreatedAt: now,
				UpdatedAt: now,
			}
			tv.Operations = append(tv.Operations, op)
			tasksMap[req.TaskID] = tv
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op})
		}
	})
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		var list chatapi.InternalTasksListResp
		for _, tv := range tasksMap {
			list.Tasks = append(list.Tasks, tv)
			list.CurrentInputOperations = append(list.CurrentInputOperations, tv.Operations...)
		}
		if r.URL.Query().Get("message_id") == msgID {
			for _, tv := range tasksMap {
				list.MessageMatches = append(list.MessageMatches, chatapi.MessageTaskLinkView{
					MessageID:  msgID,
					LinkSource: "operation_reply",
					TaskID:     tv.ID,
					HostID:     tv.HostID,
					HostName:   tv.HostName,
					Executor:   tv.Executor,
					Status:     tv.Status,
					Title:      tv.Title,
				})
				break
			}
		}
		_ = json.NewEncoder(w).Encode(list)
	})
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks/{tid}", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		tv, ok := tasksMap[r.PathValue("tid")]
		if !ok {
			w.WriteHeader(http.StatusNotFound)
			return
		}
		_ = json.NewEncoder(w).Encode(tv)
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	mgr := task.NewManager(NewHTTPStore(client))
	plugin := NewTaskPlugin(client, mgr)

	byName := make(map[string]int, len(plugin.Tools))
	for i, tool := range plugin.Tools {
		def := tool.Definition()
		byName[def.Name] = i
		// Ensure schemas never expose identity/role/native_session_id/approved fields.
		schemaStr := string(def.Parameters)
		for _, forbidden := range []string{`"owner_id"`, `"role"`, `"native_session_id"`, `"approved"`, `"approval_policy"`} {
			if strings.Contains(schemaStr, forbidden) {
				t.Fatalf("tool %s schema must not expose %s", def.Name, forbidden)
			}
		}
	}
	if len(byName) != 8 {
		t.Fatalf("expected 8 task tools, got %v", byName)
	}

	userCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:        inputID,
		LeaseToken:     leaseTok,
		SourceKind:     "message",
		HistoryVersion: 3,
	})

	// 1. discover_devices reveals allowed_roots even with empty projects.
	res, err := plugin.Tools[byName[ToolDiscoverDevices]].Execute(userCtx, json.RawMessage(`{}`))
	if err != nil || !strings.Contains(res.Content, `C:\work\explicit`) {
		t.Fatalf("discover_devices = (%+v, %v)", res, err)
	}

	// 2. create_device_task -> idempotent replay on identical retry, conflict summary on mutated retry.
	createArgs := json.RawMessage(`{"host_id":"` + hostID + `","harness":"codex","work_dir":"C:\\work\\explicit","instruction":"修登录页","attachment_ids":["` + attID + `"]}`)
	res1, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(userCtx, createArgs)
	if err != nil || !strings.Contains(res1.Content, "task_status=queued") || strings.Contains(res1.Content, "幂等重放") {
		t.Fatalf("first create = (%+v, %v)", res1, err)
	}
	resReplay, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(userCtx, createArgs)
	if err != nil || !strings.Contains(resReplay.Content, "幂等重放") {
		t.Fatalf("replay create = (%+v, %v)", resReplay, err)
	}
	resConflict, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(userCtx, json.RawMessage(`{"host_id":"`+hostID+`","harness":"codex","work_dir":"C:\\work\\explicit","instruction":"改成别的指令"}`))
	if err != nil || !strings.Contains(resConflict.Content, "参数冲突") || !strings.Contains(resConflict.Content, "本轮已登记操作") {
		t.Fatalf("conflict create = (%+v, %v)", resConflict, err)
	}

	// 3. device_local_tool write_file reflects waiting + approval_required accurately.
	wfRes, err := plugin.Tools[byName[ToolDeviceLocalTool]].Execute(userCtx, json.RawMessage(`{"host_id":"`+hostID+`","tool":"write_file","path":"C:\\work\\explicit\\a.txt","content":"hello"}`))
	if err != nil || !strings.Contains(wfRes.Content, "op_status=waiting") || !strings.Contains(wfRes.Content, "approval_required=true") {
		t.Fatalf("write_file = (%+v, %v)", wfRes, err)
	}

	// 4. append_device_task, query_tasks (by message_id and task_id), and cancel_device_task.
	taskID, _ := DeriveCreateIDs(inputID, "harness", hostID, "codex", `C:\work\explicit`)
	appRes, err := plugin.Tools[byName[ToolAppendDeviceTask]].Execute(userCtx, json.RawMessage(`{"task_id":"`+taskID+`","instruction":"保留配色"}`))
	if err != nil || !strings.Contains(appRes.Content, "operation_seq=2") {
		t.Fatalf("append = (%+v, %v)", appRes, err)
	}
	qMsgRes, err := plugin.Tools[byName[ToolQueryTasks]].Execute(userCtx, json.RawMessage(`{"message_id":"`+msgID+`"}`))
	if err != nil || !strings.Contains(qMsgRes.Content, taskID) {
		t.Fatalf("query by message_id = (%+v, %v)", qMsgRes, err)
	}
	qTaskRes, err := plugin.Tools[byName[ToolQueryTasks]].Execute(userCtx, json.RawMessage(`{"task_id":"`+taskID+`"}`))
	if err != nil || !strings.Contains(qTaskRes.Content, "operations (2)") {
		t.Fatalf("query by task_id = (%+v, %v)", qTaskRes, err)
	}
	canRes, err := plugin.Tools[byName[ToolCancelDeviceTask]].Execute(userCtx, json.RawMessage(`{"task_id":"`+taskID+`","reason":"不做了"}`))
	if err != nil || !strings.Contains(canRes.Content, "task_status=canceled") {
		t.Fatalf("cancel = (%+v, %v)", canRes, err)
	}

	// 5. device_event scope MUST block every write tool while still allowing read-only query_tasks.
	evCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:        inputID,
		LeaseToken:     leaseTok,
		SourceKind:     "device_event",
		HistoryVersion: 3,
	})
	for _, writeTool := range []struct {
		name string
		args string
	}{
		{ToolCreateDeviceTask, string(createArgs)},
		{ToolAppendDeviceTask, `{"task_id":"` + taskID + `","instruction":"hijack"}`},
		{ToolDeviceLocalTool, `{"host_id":"` + hostID + `","tool":"list_dir","path":"C:\\work\\explicit"}`},
		{ToolCancelDeviceTask, `{"task_id":"` + taskID + `"}`},
		{ToolFetchTaskArtifact, `{"task_id":"` + taskID + `","path":"C:\\work\\explicit\\report.pdf"}`},
	} {
		out, err := plugin.Tools[byName[writeTool.name]].Execute(evCtx, json.RawMessage(writeTool.args))
		if err != nil || !strings.Contains(out.Content, "拒绝操作") {
			t.Fatalf("device_event must block %s, got (%+v, %v)", writeTool.name, out, err)
		}
	}
	readOut, err := plugin.Tools[byName[ToolQueryTasks]].Execute(evCtx, json.RawMessage(`{"task_id":"`+taskID+`"}`))
	if err != nil || !strings.Contains(readOut.Content, taskID) {
		t.Fatalf("device_event must still allow read-only query_tasks, got (%+v, %v)", readOut, err)
	}
}

func TestResolveRecoveryOperationToolIsStrictlyScopedAndOneShot(t *testing.T) {
	const (
		svcToken = "service-token-for-reconcile-unit-test-123456"
		inputID  = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
		leaseTok = "pat_reconcile_lease"
		taskID   = "11111111-1111-1111-1111-111111111111"
		opID     = "22222222-2222-2222-2222-222222222222"
		otherOp  = "33333333-3333-3333-3333-333333333333"
	)

	var (
		mu             sync.Mutex
		reconcileCalls int
		lastReq        chatapi.ReconcileOperationReq
	)
	mux := http.NewServeMux()
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/reconcile", func(w http.ResponseWriter, r *http.Request) {
		var req chatapi.ReconcileOperationReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		reconcileCalls++
		lastReq = req
		mu.Unlock()
		status := "queued"
		if req.Decision == "mark_completed" {
			status = "completed"
		}
		_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{
			Task:      chatapi.TaskView{ID: req.TaskID, Status: status},
			Operation: chatapi.TaskOperationView{ID: req.OperationID, TaskID: req.TaskID, Status: status},
		})
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	plugin := NewTaskPlugin(client, nil)
	var toolIdx int
	for i, tl := range plugin.Tools {
		if tl.Definition().Name == ToolResolveRecoveryOperation {
			toolIdx = i
			break
		}
	}
	tool := plugin.Tools[toolIdx]

	// 1. Normal user message turn cannot call resolve_recovery_operation.
	normalCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:    inputID,
		LeaseToken: leaseTok,
		SourceKind: "message",
	})
	out, err := tool.Execute(normalCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"continue"}`))
	if err != nil || !strings.Contains(out.Content, "拒绝操作") {
		t.Fatalf("normal turn must reject reconcile, got (%+v, %v)", out, err)
	}

	// 2. host_restarted_uncertain MUST reject autonomous recovery and require owner confirmation.
	uncertainCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:       inputID,
		LeaseToken:    leaseTok,
		SourceKind:    "device_event",
		ReconcileUsed: new(atomic.Bool),
		Reconcile: &chatapi.ClaimReconcileView{
			TaskID:           taskID,
			OperationID:      opID,
			Reason:           "host_restarted_uncertain",
			Status:           "pending",
			AllowedDecisions: nil,
		},
	})
	out, err = tool.Execute(uncertainCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"continue"}`))
	if err != nil || !strings.Contains(out.Content, "不可自动重做") {
		t.Fatalf("host_restarted_uncertain must reject reconcile, got (%+v, %v)", out, err)
	}

	// 3. offline_reconnect bound to (taskID, opID): rejects mismatched opID, rejects disallowed decision,
	//    allows exactly ONE valid decision, then rejects any second attempt!
	reconcileCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:       inputID,
		LeaseToken:    leaseTok,
		SourceKind:    "device_event",
		ReconcileUsed: new(atomic.Bool),
		Reconcile: &chatapi.ClaimReconcileView{
			TaskID:           taskID,
			OperationID:      opID,
			Reason:           "offline_reconnect",
			Status:           "pending",
			AllowedDecisions: []string{"continue", "adjust", "mark_completed"},
		},
	})
	out, err = tool.Execute(reconcileCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+otherOp+`","decision":"continue"}`))
	if err != nil || !strings.Contains(out.Content, "不匹配") {
		t.Fatalf("mismatched operation_id must be rejected, got (%+v, %v)", out, err)
	}

	out, err = tool.Execute(reconcileCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"adjust","adjusted_instruction":"只补跑剩余测试"}`))
	if err != nil || !strings.Contains(out.Content, "decision=adjust") {
		t.Fatalf("valid reconcile adjust failed: (%+v, %v)", out, err)
	}

	out2, err := tool.Execute(reconcileCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"mark_completed"}`))
	if err != nil || !strings.Contains(out2.Content, "禁止重复决定") {
		t.Fatalf("second reconcile call in same turn must be rejected, got (%+v, %v)", out2, err)
	}

	mu.Lock()
	calls, req := reconcileCalls, lastReq
	mu.Unlock()
	if calls != 1 || req.Decision != "adjust" || req.AdjustedInstruction != "只补跑剩余测试" {
		t.Fatalf("expected exactly 1 adjust call to Rust, got calls=%d req=%+v", calls, req)
	}

	// 4. Verbatim reconcile blocks adjust without consuming ReconcileUsed, allowing continue next.
	verbatimCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:       inputID,
		LeaseToken:    leaseTok,
		SourceKind:    "device_event",
		ReconcileUsed: new(atomic.Bool),
		Reconcile: &chatapi.ClaimReconcileView{
			TaskID:           taskID,
			OperationID:      opID,
			Reason:           "offline_reconnect",
			Status:           "pending",
			Verbatim:         true,
			AllowedDecisions: []string{"continue", "adjust", "mark_completed"},
		},
	})
	vOut, err := tool.Execute(verbatimCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"adjust","adjusted_instruction":"改写原文"}`))
	if err != nil || !strings.Contains(vOut.Content, "verbatim=true") {
		t.Fatalf("verbatim reconcile must reject adjust locally, got (%+v, %v)", vOut, err)
	}
	vContinue, err := tool.Execute(verbatimCtx, json.RawMessage(`{"task_id":"`+taskID+`","operation_id":"`+opID+`","decision":"continue"}`))
	if err != nil || !strings.Contains(vContinue.Content, "decision=continue") {
		t.Fatalf("verbatim continue after blocked adjust must succeed, got (%+v, %v)", vContinue, err)
	}
}

func TestVerbatimPreservationAndRegisteredOpReuseOnReclaim(t *testing.T) {
	const (
		svcToken     = "service-token-for-verbatim-reclaim-test-123456"
		inputID      = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"
		leaseTok     = "pat_verbatim_lease"
		hostID       = "22222222-2222-2222-2222-222222222222"
		legacyTaskID = "99999999-1111-1111-1111-111111111111"
		legacyOpID   = "99999999-2222-2222-2222-222222222222"
		rawVerbatim  = "   \t正文\r\n  END   \n"
	)

	var (
		mu       sync.Mutex
		opsByID  = map[string]chatapi.OperateTaskReq{}
		tasksMap = map[string]chatapi.TaskView{}
	)

	// Pre-seed a previously registered create op (simulating cross-process reclaim where the
	// already-registered op_id came from an older derivation for project "Proj-A").
	seedReq := chatapi.OperateTaskReq{
		Kind:        "create",
		TaskID:      legacyTaskID,
		OpID:        legacyOpID,
		TaskKind:    "harness",
		HostID:      hostID,
		Executor:    "codex",
		ProjectID:   "Proj-A",
		Instruction: rawVerbatim,
		Verbatim:    true,
	}
	opsByID[legacyOpID] = seedReq
	seedOp := chatapi.TaskOperationView{
		ID:          legacyOpID,
		TaskID:      legacyTaskID,
		Seq:         1,
		Kind:        "create",
		ToolName:    "harness_create",
		Status:      "queued",
		Instruction: rawVerbatim,
		Params:      json.RawMessage(`{"verbatim":true}`),
	}
	tasksMap[legacyTaskID] = chatapi.TaskView{
		ID:         legacyTaskID,
		HostID:     hostID,
		HostName:   "LinuxBox",
		TaskKind:   "harness",
		Executor:   "codex",
		ProjectID:  new("Proj-A"),
		WorkDir:    "/srv/App",
		Title:      "正文",
		Status:     "queued",
		Operations: []chatapi.TaskOperationView{seedOp},
	}

	mux := http.NewServeMux()
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/operate", func(w http.ResponseWriter, r *http.Request) {
		var req chatapi.OperateTaskReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		defer mu.Unlock()
		if prev, exists := opsByID[req.OpID]; exists {
			if prev.TaskID != req.TaskID || prev.Instruction != req.Instruction || prev.Verbatim != req.Verbatim {
				w.WriteHeader(http.StatusConflict)
				_ = json.NewEncoder(w).Encode(map[string]string{"code": "operation_conflict", "error": "conflict"})
				return
			}
			tv := tasksMap[req.TaskID]
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: tv.Operations[0], Replayed: true})
			return
		}
		opsByID[req.OpID] = req
		if req.Kind == "append" {
			tv := tasksMap[req.TaskID]
			op := chatapi.TaskOperationView{
				ID:          req.OpID,
				TaskID:      req.TaskID,
				Seq:         int64(len(tv.Operations) + 1),
				Kind:        "append",
				ToolName:    "harness_append",
				Status:      "queued",
				Instruction: req.Instruction,
				Params:      json.RawMessage(`{"verbatim":true}`),
			}
			tv.Operations = append(tv.Operations, op)
			tasksMap[req.TaskID] = tv
			_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op})
			return
		}
		op := chatapi.TaskOperationView{
			ID:          req.OpID,
			TaskID:      req.TaskID,
			Seq:         1,
			Kind:        "create",
			ToolName:    "harness_create",
			Status:      "queued",
			Instruction: req.Instruction,
			Params:      json.RawMessage(`{"verbatim":true}`),
		}
		tv := chatapi.TaskView{
			ID:         req.TaskID,
			HostID:     req.HostID,
			HostName:   "LinuxBox",
			TaskKind:   req.TaskKind,
			Executor:   req.Executor,
			ProjectID:  new(req.ProjectID),
			WorkDir:    req.WorkDir,
			Status:     "queued",
			Operations: []chatapi.TaskOperationView{op},
		}
		tasksMap[req.TaskID] = tv
		_ = json.NewEncoder(w).Encode(chatapi.OperateTaskResp{Task: tv, Operation: op})
	})
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		var list chatapi.InternalTasksListResp
		for _, tv := range tasksMap {
			list.Tasks = append(list.Tasks, tv)
			list.CurrentInputOperations = append(list.CurrentInputOperations, tv.Operations...)
		}
		_ = json.NewEncoder(w).Encode(list)
	})
	mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks/{tid}", func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		defer mu.Unlock()
		_ = json.NewEncoder(w).Encode(tasksMap[r.PathValue("tid")])
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	plugin := NewTaskPlugin(client, task.NewManager(NewHTTPStore(client)))
	byName := make(map[string]int, len(plugin.Tools))
	for i, tl := range plugin.Tools {
		byName[tl.Definition().Name] = i
	}

	reclaimCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:              inputID,
		LeaseToken:           leaseTok,
		SourceKind:           "message",
		HistoryVersion:       1,
		RegisteredOperations: []chatapi.TaskOperationView{seedOp},
	})

	// 1. Blank verbatim instruction is rejected locally.
	_, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(
		reclaimCtx,
		json.RawMessage(`{"host_id":"`+hostID+`","harness":"codex","project_id":"Proj-A","instruction":"  \t\r\n ","verbatim":true}`),
	)
	if err == nil || !errors.Is(err, ai.ErrInvalidToolParams) || !strings.Contains(err.Error(), "instruction is required") {
		t.Fatalf("blank verbatim instruction err = %v, want ErrInvalidToolParams containing %q", err, "instruction is required")
	}

	// 2. Reclaiming same project "Proj-A" with identical verbatim text reuses legacyOpID -> idempotent replay.
	sameArgs, _ := json.Marshal(map[string]any{
		"host_id": hostID, "harness": "codex", "project_id": "Proj-A",
		"instruction": rawVerbatim, "verbatim": true,
	})
	res, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(reclaimCtx, sameArgs)
	if err != nil || !strings.Contains(res.Content, "幂等重放") || !strings.Contains(res.Content, legacyTaskID) {
		t.Fatalf("reclaim same project should reuse legacy IDs and replay, got (%+v, %v)", res, err)
	}

	// 3. Same project "Proj-A" with mutated whitespace conflicts instead of duplicating a new task.
	mutatedArgs, _ := json.Marshal(map[string]any{
		"host_id": hostID, "harness": "codex", "project_id": "Proj-A",
		"instruction": "正文\r\n  END", "verbatim": true,
	})
	resMut, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(reclaimCtx, mutatedArgs)
	if err != nil || !strings.Contains(resMut.Content, "参数冲突") {
		t.Fatalf("mutated verbatim whitespace on reclaimed op must conflict, got (%+v, %v)", resMut, err)
	}

	// 4. Different-case project "proj-a" does NOT reuse "Proj-A" and preserves verbatim instruction.
	otherArgs, _ := json.Marshal(map[string]any{
		"host_id": hostID, "harness": "codex", "project_id": "proj-a",
		"instruction": rawVerbatim, "verbatim": true,
	})
	resOther, err := plugin.Tools[byName[ToolCreateDeviceTask]].Execute(reclaimCtx, otherArgs)
	if err != nil || strings.Contains(resOther.Content, legacyTaskID) || strings.Contains(resOther.Content, "幂等重放") {
		t.Fatalf("proj-a must create a distinct task from Proj-A, got (%+v, %v)", resOther, err)
	}

	// 5. Append verbatim + query detail preserves exact verbatim whitespace without trimming.
	appArgs, _ := json.Marshal(map[string]any{
		"task_id": legacyTaskID, "instruction": rawVerbatim, "verbatim": true,
	})
	if _, err := plugin.Tools[byName[ToolAppendDeviceTask]].Execute(reclaimCtx, appArgs); err != nil {
		t.Fatalf("append verbatim failed: %v", err)
	}
	mu.Lock()
	gotAppInstr := tasksMap[legacyTaskID].Operations[1].Instruction
	mu.Unlock()
	if gotAppInstr != rawVerbatim {
		t.Fatalf("appended verbatim instruction = %q, want %q", gotAppInstr, rawVerbatim)
	}
	detailOut, err := plugin.Tools[byName[ToolQueryTasks]].Execute(reclaimCtx, json.RawMessage(`{"task_id":"`+legacyTaskID+`"}`))
	if err != nil || !strings.Contains(detailOut.Content, "verbatim=true") || !strings.Contains(detailOut.Content, "指令："+rawVerbatim) {
		t.Fatalf("task detail lost verbatim formatting: %q (err=%v)", detailOut.Content, err)
	}
}

func TestFormatHostsAndDetailShowAntigravitySidecarAndNativeIDs(t *testing.T) {
	hostsOut := formatHosts([]chatapi.PersonalAgentHostView{
		{
			HostID:          "host-ag-1",
			Name:            "WinDesk",
			OS:              "windows",
			Online:          true,
			PersonalAgentV1: true,
			MyRole:          "owner",
			ApprovalMode:    "auto_read",
			DefaultHarness:  "codex",
			Harnesses:       []chatapi.HostHarnessView{{ID: "antigravity", Enabled: true, Capabilities: []string{"continue_only", "continue_session"}}},
			Projects:        []chatapi.HostProjectView{{ID: "proj-1", Name: "Chat", Directories: []string{"C:/repo/chat"}, PreferredHarness: "pi"}},
			Capabilities:    json.RawMessage(`{"antigravity_sidecar":{"install_status":"installed","connected":true,"agentapi_available":true,"supports_continue":true,"supports_create_in_existing_project":false}}`),
		},
	}, "deepseek")
	for _, want := range []string{
		"主人全局默认 Harness：deepseek",
		"default_harness=codex",
		"preferred_harness=pi",
		"antigravity[continue_only,continue_session]",
		"Antigravity Sidecar：install=installed connected=true agentapi=true continue_ready=true create_in_existing_project=false",
	} {
		if !strings.Contains(hostsOut, want) {
			t.Fatalf("formatHosts missing %q in:\n%s", want, hostsOut)
		}
	}
	if strings.Contains(hostsOut, "默认新建入口") {
		t.Fatalf("formatHosts should not emit guessed default entry:\n%s", hostsOut)
	}

	detail := formatTaskDetail(chatapi.TaskView{
		ID:              "task-ag-1",
		Title:           "Desktop A",
		Status:          "running",
		HostID:          "host-ag-1",
		HostName:        "WinDesk",
		HostOnline:      true,
		TaskKind:        "harness",
		Executor:        "antigravity",
		NativeProjectID: new("ag-proj-alpha"),
		NativeSessionID: new("conv-root-a"),
		WorkDir:         "C:/repo/chat",
		ApprovalPolicy:  "owner",
	})
	for _, want := range []string{"native_project_id=ag-proj-alpha", "native_session_id=conv-root-a"} {
		if !strings.Contains(detail, want) {
			t.Fatalf("formatTaskDetail missing %q in:\n%s", want, detail)
		}
	}
}

func TestDeviceLocalToolListDirLimits(t *testing.T) {
	// list_dir strict 4/300 validation in plugin tool handler.
	client := chatapi.NewClient("http://127.0.0.1:1", "tok", time.Second, nil)
	mgr := task.NewManager(NewHTTPStore(client))
	plugin := NewTaskPlugin(client, mgr)
	byName := make(map[string]int, len(plugin.Tools))
	for i, tool := range plugin.Tools {
		byName[tool.Definition().Name] = i
	}
	ctx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:        "11111111-1111-1111-1111-111111111111",
		LeaseToken:     "tok-1",
		SourceKind:     "message",
		HistoryVersion: 1,
	})
	const validHostID = "22222222-2222-2222-2222-222222222222"
	for _, tc := range []struct {
		name    string
		args    string
		wantMsg string
	}{
		{
			name:    "max_depth below lower bound",
			args:    `{"host_id":"` + validHostID + `","tool":"list_dir","path":"/tmp","max_depth":0}`,
			wantMsg: "max_depth must be between 1 and 4",
		},
		{
			name:    "max_depth above upper bound",
			args:    `{"host_id":"` + validHostID + `","tool":"list_dir","path":"/tmp","max_depth":5}`,
			wantMsg: "max_depth must be between 1 and 4",
		},
		{
			name:    "max_entries below lower bound",
			args:    `{"host_id":"` + validHostID + `","tool":"list_dir","path":"/tmp","max_entries":0}`,
			wantMsg: "max_entries must be between 1 and 300",
		},
		{
			name:    "max_entries above upper bound",
			args:    `{"host_id":"` + validHostID + `","tool":"list_dir","path":"/tmp","max_entries":301}`,
			wantMsg: "max_entries must be between 1 and 300",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			res, err := plugin.Tools[byName[ToolDeviceLocalTool]].Execute(ctx, json.RawMessage(tc.args))
			if err == nil || !errors.Is(err, ai.ErrInvalidToolParams) || !strings.Contains(err.Error(), tc.wantMsg) {
				t.Fatalf("Execute(%s) = (%+v, %v), want ErrInvalidToolParams containing %q", tc.name, res, err, tc.wantMsg)
			}
		})
	}
}

func TestFetchTaskArtifactToolAndArtifactFormatting(t *testing.T) {
	const (
		svcToken = "service-token-for-artifact-fetch-test-123456"
		inputID  = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
		leaseTok = "pat_artifact_lease"
		taskID   = "11111111-1111-1111-1111-111111111111"
		artID    = "22222222-2222-2222-2222-222222222222"
		attID    = "33333333-3333-3333-3333-333333333333"
		msgID    = "44444444-4444-4444-4444-444444444444"
	)

	var (
		mu      sync.Mutex
		calls   int
		lastReq chatapi.FetchTaskArtifactReq
	)
	mux := http.NewServeMux()
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/{tid}/artifacts/fetch", func(w http.ResponseWriter, r *http.Request) {
		var req chatapi.FetchTaskArtifactReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		calls++
		cur := calls
		lastReq = req
		mu.Unlock()
		if strings.Contains(req.Path, "denied") {
			w.WriteHeader(http.StatusForbidden)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"code":  "local_tools_disabled",
				"error": "目标设备未开启直接工具",
			})
			return
		}
		_ = json.NewEncoder(w).Encode(chatapi.HostArtifactUploadResp{
			ArtifactID:   artID,
			AttachmentID: attID,
			MessageID:    new(msgID),
			TaskID:       taskID,
			FileName:     "release-report.pdf",
			MIME:         "application/pdf",
			Size:         4096,
			Source:       "on_demand",
			SourcePath:   new(req.Path),
			Replayed:     cur > 1,
		})
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
	plugin := NewTaskPlugin(client, nil)
	var toolIdx int
	for i, tl := range plugin.Tools {
		if tl.Definition().Name == ToolFetchTaskArtifact {
			toolIdx = i
			break
		}
	}
	fetchTool := plugin.Tools[toolIdx]

	userCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:    inputID,
		LeaseToken: leaseTok,
		SourceKind: "message",
	})

	// 1. Success + deterministic client_upload_id across retries.
	args := json.RawMessage(`{"task_id":"` + taskID + `","path":"C:\\work\\repo\\dist\\release-report.pdf"}`)
	out1, err := fetchTool.Execute(userCtx, args)
	if err != nil || !strings.Contains(out1.Content, attID) || !strings.Contains(out1.Content, msgID) {
		t.Fatalf("first fetch = (%+v, %v)", out1, err)
	}
	mu.Lock()
	firstUploadID := lastReq.ClientUploadID
	mu.Unlock()
	if firstUploadID == "" || firstUploadID != DeriveArtifactUploadID(inputID, taskID, `C:\work\repo\dist\release-report.pdf`) {
		t.Fatalf("unexpected client_upload_id %q", firstUploadID)
	}

	out2, err := fetchTool.Execute(userCtx, args)
	if err != nil || !strings.Contains(out2.Content, "幂等重放") {
		t.Fatalf("second fetch replay = (%+v, %v)", out2, err)
	}
	mu.Lock()
	secondUploadID := lastReq.ClientUploadID
	mu.Unlock()
	if secondUploadID != firstUploadID {
		t.Fatalf("client_upload_id must be deterministic across retries: %q vs %q", firstUploadID, secondUploadID)
	}

	// 2. 403 capability denial surfaces clear user-facing limitation feedback.
	deniedOut, err := fetchTool.Execute(userCtx, json.RawMessage(`{"task_id":"`+taskID+`","path":"C:\\work\\repo\\denied.bin"}`))
	if err != nil || !strings.Contains(deniedOut.Content, "local_tools_disabled") {
		t.Fatalf("denied fetch = (%+v, %v)", deniedOut, err)
	}

	// 3. formatTaskDetail exposes verified task artifacts so the model can locate existing files.
	detail := formatTaskDetail(chatapi.TaskView{
		ID:             taskID,
		Title:          "Build release",
		Status:         "completed",
		HostID:         "host-1",
		HostName:       "DevPC",
		HostOnline:     true,
		TaskKind:       "harness",
		Executor:       "codex",
		WorkDir:        "C:/work/repo",
		ApprovalPolicy: "owner",
		Artifacts: []chatapi.TaskArtifactView{
			{
				ArtifactID:   artID,
				AttachmentID: attID,
				MessageID:    new(msgID),
				TaskID:       taskID,
				Source:       "on_demand",
				SourcePath:   new("C:/work/repo/dist/release-report.pdf"),
				Available:    true,
				FileName:     new("release-report.pdf"),
				MIME:         new("application/pdf"),
				Size:         new(int64(4096)),
			},
		},
	})
	for _, want := range []string{"artifacts (1):", "attachment_id=" + attID, "message_id=" + msgID, "release-report.pdf"} {
		if !strings.Contains(detail, want) {
			t.Fatalf("formatTaskDetail missing %q in:\n%s", want, detail)
		}
	}
}

func TestFetchTaskArtifactTimeoutTraceabilityAndDeterministicRetry(t *testing.T) {
	const (
		svcToken = "service-token-for-artifact-timeout-plugin-test-123456"
		inputID  = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
		leaseTok = "pat_artifact_timeout_lease"
		taskID   = "11111111-1111-1111-1111-111111111111"
		artID    = "22222222-2222-2222-2222-222222222222"
		attID    = "33333333-3333-3333-3333-333333333333"
		msgID    = "44444444-4444-4444-4444-444444444444"
	)

	var (
		mu        sync.Mutex
		uploadIDs []string
		attempts  int
	)
	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{id}/hosts", func(w http.ResponseWriter, r *http.Request) {
		select {
		case <-time.After(110 * time.Millisecond):
		case <-r.Context().Done():
			return
		}
		_ = json.NewEncoder(w).Encode([]chatapi.PersonalAgentHostView{})
	})
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/{tid}/artifacts/fetch", func(w http.ResponseWriter, r *http.Request) {
		var req chatapi.FetchTaskArtifactReq
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		mu.Lock()
		attempts++
		cur := attempts
		uploadIDs = append(uploadIDs, req.ClientUploadID)
		mu.Unlock()

		switch {
		case strings.Contains(req.Path, "gateway-timeout"):
			w.WriteHeader(http.StatusGatewayTimeout)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"code":  "gateway_timeout",
				"error": "宿主机器响应超时",
			})
			return
		case cur == 1:
			// Simulate slow RPC exceeding short artifact timeout on first attempt.
			select {
			case <-time.After(160 * time.Millisecond):
			case <-r.Context().Done():
			}
			return
		default:
			// Subsequent slow response (100ms) succeeds within artifactHTTPClient timeout (> httpClient 40ms).
			select {
			case <-time.After(100 * time.Millisecond):
			case <-r.Context().Done():
				return
			}
			_ = json.NewEncoder(w).Encode(chatapi.HostArtifactUploadResp{
				ArtifactID:   artID,
				AttachmentID: attID,
				MessageID:    new(msgID),
				TaskID:       taskID,
				FileName:     "slow-bundle.zip",
				MIME:         "application/zip",
				Size:         8192,
				Source:       "on_demand",
				SourcePath:   new(req.Path),
				Replayed:     cur == 2,
			})
		}
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()
	parsedSrv, err := url.Parse(srv.URL)
	if err != nil {
		t.Fatalf("url.Parse: %v", err)
	}

	// Normal httpClient uses 40ms timeout while artifactHTTPClient is configured separately.
	client := chatapi.NewClient(srv.URL, svcToken, 40*time.Millisecond, nil)
	client.SetArtifactFetchTimeout(35 * time.Millisecond)
	plugin := NewTaskPlugin(client, nil)
	byName := make(map[string]int, len(plugin.Tools))
	for i, tl := range plugin.Tools {
		byName[tl.Definition().Name] = i
	}
	fetchTool := plugin.Tools[byName[ToolFetchTaskArtifact]]
	discoverTool := plugin.Tools[byName[ToolDiscoverDevices]]

	userCtx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
		InputID:    inputID,
		LeaseToken: leaseTok,
		SourceKind: "message",
	})

	const slowPath = `C:\work\repo\dist\slow-bundle.zip`
	wantUploadID := DeriveArtifactUploadID(inputID, taskID, slowPath)
	args := json.RawMessage(`{"task_id":"` + taskID + `","path":"C:\\work\\repo\\dist\\slow-bundle.zip"}`)

	// 1. Timeout returns clear traceable tool output without leaking base URL or tokens.
	timeoutOut, err := fetchTool.Execute(userCtx, args)
	if err != nil {
		t.Fatalf("fetch timeout should return traceable tool message, got err=%v", err)
	}
	for _, want := range []string{"提取任务产物超时", taskID, wantUploadID, "artifact fetch timeout"} {
		if !strings.Contains(timeoutOut.Content, want) {
			t.Fatalf("timeout output missing %q in:\n%s", want, timeoutOut.Content)
		}
	}
	for _, forbidden := range []string{srv.URL, parsedSrv.Host, svcToken, leaseTok} {
		if strings.Contains(timeoutOut.Content, forbidden) {
			t.Fatalf("timeout output leaked %q in:\n%s", forbidden, timeoutOut.Content)
		}
	}

	// 2. Retry with artifact timeout > httpTimeout (300ms vs 40ms) succeeds on slow response (100ms)
	//    and sends identical deterministic client_upload_id so server replays without duplicate delivery.
	client.SetArtifactFetchTimeout(300 * time.Millisecond)
	replayOut, err := fetchTool.Execute(userCtx, args)
	if err != nil || !strings.Contains(replayOut.Content, "幂等重放") || !strings.Contains(replayOut.Content, attID) {
		t.Fatalf("retry after timeout = (%+v, %v)", replayOut, err)
	}

	mu.Lock()
	gotIDs := append([]string(nil), uploadIDs...)
	mu.Unlock()
	if len(gotIDs) != 2 || gotIDs[0] != wantUploadID || gotIDs[1] != wantUploadID {
		t.Fatalf("deterministic client_upload_id mismatch across timeout retry: %v (want %s)", gotIDs, wantUploadID)
	}

	// Normal discover_devices still uses the 40ms httpClient timeout and fails on 110ms response.
	if _, err := discoverTool.Execute(userCtx, json.RawMessage(`{}`)); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("discover_devices should still use 40ms httpClient timeout, got %v", err)
	}

	// 3. Server 504 gateway_timeout surfaces traceable error with task_id and deterministic upload id.
	gwOut, err := fetchTool.Execute(userCtx, json.RawMessage(`{"task_id":"`+taskID+`","path":"C:\\work\\repo\\gateway-timeout.bin"}`))
	if err != nil {
		t.Fatalf("gateway_timeout should return traceable tool message, got err=%v", err)
	}
	wantGWUploadID := DeriveArtifactUploadID(inputID, taskID, `C:\work\repo\gateway-timeout.bin`)
	for _, want := range []string{"gateway_timeout", "504", taskID, wantGWUploadID, "宿主机器响应超时"} {
		if !strings.Contains(gwOut.Content, want) {
			t.Fatalf("gateway_timeout output missing %q in:\n%s", want, gwOut.Content)
		}
	}
}

func TestHandleTaskMutationErrorConflictListTasksLeaseLostPropagation(t *testing.T) {
	const (
		svcToken = "service-token-for-conflict-lease-lost-test-123456"
		inputID  = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
		leaseTok = "pat_conflict_lease_tok"
		hostID   = "22222222-2222-2222-2222-222222222222"
	)

	t.Run("409 conflict follow-up ListTasks lease_lost notifies and propagates error", func(t *testing.T) {
		mux := http.NewServeMux()
		mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/operate", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusConflict)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"code":  "operation_conflict",
				"error": "operation_id already exists with different parameters",
			})
		})
		mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusConflict)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"code":  "lease_superseded",
				"error": "lease superseded by newer worker",
			})
		})
		srv := httptest.NewServer(mux)
		defer srv.Close()

		client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
		plugin := NewTaskPlugin(client, nil)
		var createToolIdx int
		for i, tl := range plugin.Tools {
			if tl.Definition().Name == ToolCreateDeviceTask {
				createToolIdx = i
				break
			}
		}

		var notifiedErr error
		ctx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
			InputID:        inputID,
			LeaseToken:     leaseTok,
			SourceKind:     "message",
			HistoryVersion: 1,
			OnLeaseLost: func(err error) {
				notifiedErr = err
			},
		})

		_, err := plugin.Tools[createToolIdx].Execute(ctx, json.RawMessage(`{"host_id":"`+hostID+`","harness":"codex","work_dir":"/work/repo","instruction":"run tests"}`))
		if !chatapi.IsLeaseLostError(err) {
			t.Fatalf("expected lease-lost error from conflict ListTasks, got %v", err)
		}
		if !chatapi.IsLeaseLostError(notifiedErr) {
			t.Fatalf("expected OnLeaseLost callback with lease-lost error, got %v", notifiedErr)
		}
	})

	t.Run("409 conflict follow-up ListTasks transient error still returns conflict explanation", func(t *testing.T) {
		mux := http.NewServeMux()
		mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/operate", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusConflict)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"code":  "operation_conflict",
				"error": "operation_id already exists with different parameters",
			})
		})
		mux.HandleFunc("GET /internal/agent/inputs/{id}/tasks", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusInternalServerError)
			_ = json.NewEncoder(w).Encode(map[string]string{
				"code":  "internal_error",
				"error": "db busy",
			})
		})
		srv := httptest.NewServer(mux)
		defer srv.Close()

		client := chatapi.NewClient(srv.URL, svcToken, 5*time.Second, nil)
		plugin := NewTaskPlugin(client, nil)
		var createToolIdx int
		for i, tl := range plugin.Tools {
			if tl.Definition().Name == ToolCreateDeviceTask {
				createToolIdx = i
				break
			}
		}

		notified := false
		ctx := chattools.WithTurnScope(t.Context(), &chattools.TurnScope{
			InputID:        inputID,
			LeaseToken:     leaseTok,
			SourceKind:     "message",
			HistoryVersion: 1,
			OnLeaseLost: func(error) {
				notified = true
			},
		})

		res, err := plugin.Tools[createToolIdx].Execute(ctx, json.RawMessage(`{"host_id":"`+hostID+`","harness":"codex","work_dir":"/work/repo","instruction":"run tests"}`))
		if err != nil {
			t.Fatalf("expected conflict explanation without error, got err=%v", err)
		}
		if notified {
			t.Fatal("OnLeaseLost must not be called for non-lease-lost ListTasks error")
		}
		if !strings.Contains(res.Content, "参数冲突") {
			t.Fatalf("expected conflict explanation, got %q", res.Content)
		}
	})
}
