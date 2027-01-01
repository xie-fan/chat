package tasks

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"

	"github.com/xie-fan/agent/task"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	chattools "github.com/xie-fan/chat/agentd/internal/tools"
)

var (
	_ task.Store = (*HTTPStore)(nil)

	// ErrHostOnlyMutation is returned when Go code attempts to write receipts or external
	// events directly; those mutations are strictly restricted to authenticated Rust host connections.
	ErrHostOnlyMutation = errors.New("tasks: receipts and external events can only be written by authenticated Rust host connections")
)

// HTTPStore adapts github.com/xie-fan/agent/task.Store directly onto Rust's transactional
// /internal/agent/inputs/{input_id}/tasks/* endpoints without duplicating state machine logic.
type HTTPStore struct {
	client *chatapi.Client
}

// NewHTTPStore constructs a Rust HTTP backed task.Store for task.NewManager.
func NewHTTPStore(client *chatapi.Client) *HTTPStore {
	return &HTTPStore{client: client}
}

func (s *HTTPStore) ApplyOperation(ctx context.Context, kind task.OperationKind, req task.OperationRequest) (task.OperationResult, error) {
	scope, err := requireScope(ctx)
	if err != nil {
		return task.OperationResult{}, err
	}
	var opReq chatapi.OperateTaskReq
	if len(req.Payload) > 0 {
		if err := json.Unmarshal(req.Payload, &opReq); err != nil {
			return task.OperationResult{}, fmt.Errorf("%w: invalid operation payload: %w", task.ErrInvalidArgument, err)
		}
	}
	opReq.Kind = string(kind)
	opReq.TaskID = req.TaskID
	opReq.OpID = req.OpID
	if opReq.BaseHistoryVersion == nil && scope.HistoryVersion >= 0 {
		opReq.BaseHistoryVersion = new(scope.HistoryVersion)
	}

	resp, err := s.client.OperateTask(ctx, scope.InputID, scope.LeaseToken, opReq)
	if err != nil {
		notifyIfLeaseLost(scope, err)
		return task.OperationResult{}, mapRustTaskError(err)
	}

	return task.OperationResult{
		Task:      toSDKTask(resp.Task),
		Operation: toSDKOperation(resp.Operation),
		Replayed:  resp.Replayed,
	}, nil
}

func (s *HTTPStore) RecordReceipt(context.Context, task.ReceiptRequest) (task.OperationResult, error) {
	return task.OperationResult{}, ErrHostOnlyMutation
}

func (s *HTTPStore) RecordEvent(context.Context, task.Event) (task.EventResult, error) {
	return task.EventResult{}, ErrHostOnlyMutation
}

func (s *HTTPStore) GetTask(ctx context.Context, taskID string) (task.Task, error) {
	scope, err := requireScope(ctx)
	if err != nil {
		return task.Task{}, err
	}
	view, err := s.client.GetTask(ctx, scope.InputID, scope.LeaseToken, taskID)
	if err != nil {
		notifyIfLeaseLost(scope, err)
		return task.Task{}, mapRustTaskError(err)
	}
	return toSDKTask(view), nil
}

func toSDKTask(v chatapi.TaskView) task.Task {
	ops := make([]task.Operation, len(v.Operations))
	for i, op := range v.Operations {
		ops[i] = toSDKOperation(op)
	}
	var lastEv *task.Event
	if v.LastEvent != nil {
		ev := toSDKEvent(*v.LastEvent)
		lastEv = &ev
	}
	extRef := ""
	if v.NativeSessionID != nil {
		extRef = *v.NativeSessionID
	}
	// Preserve full Chat task view JSON in Task.Result so callers using task.Manager
	// can inspect rich Chat fields (host_name, work_dir, approval_required, events) without parallel state.
	rawView, _ := json.Marshal(v)
	return task.Task{
		ID:              v.ID,
		Status:          task.Status(v.Status),
		CancelRequested: v.CancelRequested,
		ExternalRef:     extRef,
		Result:          rawView,
		LastEvent:       lastEv,
		Operations:      ops,
		CreatedAt:       v.CreatedAt,
		UpdatedAt:       v.UpdatedAt,
	}
}

func toSDKOperation(v chatapi.TaskOperationView) task.Operation {
	var rcpt *task.Receipt
	if v.ReceiptAt != nil || v.ReceiptID != nil || v.ReceiptStatus != nil {
		r := &task.Receipt{
			Payload: v.Receipt,
		}
		if v.ReceiptID != nil {
			r.ID = *v.ReceiptID
		}
		if v.ReceiptStatus != nil {
			r.Status = *v.ReceiptStatus
		}
		if v.ReceiptAt != nil {
			r.ReceivedAt = *v.ReceiptAt
		}
		rcpt = r
	}
	rawOp, _ := json.Marshal(v)
	return task.Operation{
		ID:        v.ID,
		TaskID:    v.TaskID,
		Kind:      task.OperationKind(v.Kind),
		Status:    task.Status(v.Status),
		Payload:   rawOp,
		Result:    v.Result,
		Receipt:   rcpt,
		CreatedAt: v.CreatedAt,
	}
}

func toSDKEvent(v chatapi.TaskEventView) task.Event {
	opID := ""
	if v.OperationID != nil {
		opID = *v.OperationID
	}
	rawEv, _ := json.Marshal(v)
	return task.Event{
		ID:         v.ExternalEventID,
		TaskID:     v.TaskID,
		OpID:       opID,
		Kind:       task.EventKind(v.Kind),
		Payload:    rawEv,
		OccurredAt: v.OccurredAt,
	}
}

func decodeTaskView(t task.Task) (chatapi.TaskView, bool) {
	if len(t.Result) == 0 {
		return chatapi.TaskView{}, false
	}
	var view chatapi.TaskView
	if json.Unmarshal(t.Result, &view) != nil || view.ID == "" {
		return chatapi.TaskView{}, false
	}
	return view, true
}

func decodeOpView(op task.Operation) (chatapi.TaskOperationView, bool) {
	if len(op.Payload) == 0 {
		return chatapi.TaskOperationView{}, false
	}
	var view chatapi.TaskOperationView
	if json.Unmarshal(op.Payload, &view) != nil || view.ID == "" {
		return chatapi.TaskOperationView{}, false
	}
	return view, true
}

func mapRustTaskError(err error) error {
	apiErr, ok := errors.AsType[*chatapi.APIError](err)
	if !ok {
		return err
	}
	switch apiErr.StatusCode {
	case http.StatusNotFound:
		return fmt.Errorf("%w: %w", task.ErrNotFound, apiErr)
	case http.StatusConflict:
		if apiErr.Code == "operation_conflict" || apiErr.Code == "task_conflict" {
			return fmt.Errorf("%w: %w", task.ErrConflict, apiErr)
		}
		return apiErr
	case http.StatusBadRequest:
		return fmt.Errorf("%w: %w", task.ErrInvalidArgument, apiErr)
	default:
		return apiErr
	}
}

func requireScope(ctx context.Context) (*chattools.TurnScope, error) {
	scope := chattools.ScopeFromContext(ctx)
	if scope == nil || scope.InputID == "" || scope.LeaseToken == "" {
		return nil, errors.New("tasks: missing active turn lease scope")
	}
	return scope, nil
}

func notifyIfLeaseLost(scope *chattools.TurnScope, err error) {
	if scope != nil && scope.OnLeaseLost != nil && chatapi.IsLeaseLostError(err) {
		scope.OnLeaseLost(err)
	}
}
