package history

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/storage/jsonl"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
)

const maxInMemoryHistoryRecords = 512

var (
	_ agent.HistoryStore    = (*Store)(nil)
	_ agent.CheckpointStore = (*Store)(nil)
)

// Store adapts Rust's personal-agent history and checkpoint endpoints to the SDK's
// HistoryStore and CheckpointStore interfaces. Writes from StagedStore.Flush
// (Append and SaveCheckpoint) are buffered in memory per turn and committed atomically
// by the runner via Rust's /finish endpoint.
type Store struct {
	mu                sync.RWMutex
	maxRecords        int
	historyVersion    int64
	lastSeq           int
	records           []agent.HistoryRecord
	checkpoint        *agent.CompactionCheckpoint
	pendingAppend     []agent.HistoryRecord
	pendingCheckpoint *agent.CompactionCheckpoint
}

// NewFromContext decodes Rust's ContextResp into an initialized Store using the
// SDK's exported storage/jsonl codec so seqs, ThoughtSignature, and tool pairs remain intact.
func NewFromContext(ctxResp chatapi.ContextResp) (*Store, error) {
	records := make([]agent.HistoryRecord, 0, len(ctxResp.Records))
	maxSeq := int(ctxResp.LastHistorySeq)
	for _, r := range ctxResp.Records {
		msg, err := jsonl.UnmarshalMessage(r.Message)
		if err != nil {
			return nil, fmt.Errorf("history: decode record seq=%d: %w", r.Seq, err)
		}
		seq := int(r.Seq)
		maxSeq = max(maxSeq, seq)
		records = append(records, agent.HistoryRecord{
			Seq:       seq,
			Timestamp: r.Timestamp,
			Message:   msg,
		})
	}

	var cp *agent.CompactionCheckpoint
	if ctxResp.Checkpoint != nil && ctxResp.Checkpoint.CompactedThroughSeq > 0 {
		prefix := make([]ai.Message, 0, len(ctxResp.Checkpoint.Prefix))
		for i, raw := range ctxResp.Checkpoint.Prefix {
			msg, err := jsonl.UnmarshalMessage(raw)
			if err != nil {
				return nil, fmt.Errorf("history: decode checkpoint prefix[%d]: %w", i, err)
			}
			prefix = append(prefix, msg)
		}
		var updatedAt time.Time
		if ctxResp.Checkpoint.UpdatedAt != nil {
			updatedAt = *ctxResp.Checkpoint.UpdatedAt
		}
		cp = &agent.CompactionCheckpoint{
			Prefix:              prefix,
			CompactedThroughSeq: int(ctxResp.Checkpoint.CompactedThroughSeq),
			UpdatedAt:           updatedAt,
		}
	}

	return &Store{
		historyVersion: ctxResp.HistoryVersion,
		lastSeq:        maxSeq,
		records:        records,
		checkpoint:     cp,
	}, nil
}

// HistoryVersion returns the latest committed Rust history_version.
func (s *Store) HistoryVersion() int64 {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.historyVersion
}

// LastSeq returns the highest committed sequence number (used by SDK StagedStore).
func (s *Store) LastSeq() int {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.lastSeq
}

// CompactedThroughSeq returns the committed compaction boundary, or 0 if uncompacted.
func (s *Store) CompactedThroughSeq() int64 {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.checkpoint == nil {
		return 0
	}
	return int64(s.checkpoint.CompactedThroughSeq)
}

// BeginTurn resets per-turn staged buffers before invoking Session.SendMessage.
func (s *Store) BeginTurn() {
	s.mu.Lock()
	s.pendingAppend = nil
	s.pendingCheckpoint = nil
	s.mu.Unlock()
}

// DiscardTurn clears uncommitted turn buffers after any failure or lease loss.
func (s *Store) DiscardTurn() {
	s.mu.Lock()
	s.pendingAppend = nil
	s.pendingCheckpoint = nil
	s.mu.Unlock()
}

// ReplaceFinalAssistantText strips any existing ai.TextPart parts on the last
// ai.RoleAssistant record in pendingAppend and appends a single ai.TextPart{Text: reply},
// preserving Seq, Timestamp, and non-text parts (e.g. ThinkingPart, ToolCallPart).
func (s *Store) ReplaceFinalAssistantText(reply string) bool {
	s.mu.Lock()
	defer s.mu.Unlock()

	for i := len(s.pendingAppend) - 1; i >= 0; i-- {
		if s.pendingAppend[i].Message.Role != ai.RoleAssistant {
			continue
		}
		parts := make([]ai.Part, 0, len(s.pendingAppend[i].Message.Parts)+1)
		for _, raw := range s.pendingAppend[i].Message.Parts {
			if _, isText := ai.DerefPart(raw).(ai.TextPart); isText {
				continue
			}
			parts = append(parts, raw)
		}
		parts = append(parts, ai.TextPart{Text: reply})
		s.pendingAppend[i].Message.Parts = parts
		return true
	}
	return false
}

// CommitTurn promotes staged turn records and checkpoint into committed state after
// Rust /finish returns success.
func (s *Store) CommitTurn(newVersion, newLastSeq int64) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.pendingAppend) > 0 {
		s.records = append(s.records, s.pendingAppend...)
		s.lastSeq = max(s.lastSeq, s.pendingAppend[len(s.pendingAppend)-1].Seq)
	}
	if int(newLastSeq) > s.lastSeq {
		s.lastSeq = int(newLastSeq)
	}
	if s.pendingCheckpoint != nil {
		s.checkpoint = cloneCheckpoint(s.pendingCheckpoint)
	}
	s.historyVersion = newVersion
	s.pendingAppend = nil
	s.pendingCheckpoint = nil
	s.pruneCompactedLocked()
}

func (s *Store) pruneCompactedLocked() {
	limit := s.maxRecords
	if limit <= 0 {
		limit = maxInMemoryHistoryRecords
	}
	if s.checkpoint == nil || s.checkpoint.CompactedThroughSeq <= 0 || len(s.records) <= limit {
		return
	}
	excess := len(s.records) - limit
	compactedThrough := s.checkpoint.CompactedThroughSeq
	pruned := 0
	for pruned < excess && pruned < len(s.records) && s.records[pruned].Seq <= compactedThrough {
		pruned++
	}
	if pruned == 0 {
		return
	}
	remaining := make([]agent.HistoryRecord, len(s.records)-pruned)
	copy(remaining, s.records[pruned:])
	s.records = remaining
}

// StagedDelta encodes the buffered turn records and optional checkpoint for Rust /finish
// using the SDK's exported jsonl.MarshalMessage codec.
func (s *Store) StagedDelta() ([]chatapi.HistoryRecordIn, *chatapi.CheckpointPayload, error) {
	s.mu.RLock()
	pending := cloneRecords(s.pendingAppend)
	cp := cloneCheckpoint(s.pendingCheckpoint)
	s.mu.RUnlock()

	outRecs := make([]chatapi.HistoryRecordIn, 0, len(pending))
	for _, rec := range pending {
		raw, err := jsonl.MarshalMessage(rec.Message)
		if err != nil {
			return nil, nil, fmt.Errorf("history: encode record seq=%d: %w", rec.Seq, err)
		}
		seq := int64(rec.Seq)
		ts := rec.Timestamp.UTC()
		outRecs = append(outRecs, chatapi.HistoryRecordIn{
			Seq:       &seq,
			Timestamp: &ts,
			Message:   json.RawMessage(raw),
		})
	}

	var outCP *chatapi.CheckpointPayload
	if cp != nil && cp.CompactedThroughSeq > 0 {
		prefix := make([]json.RawMessage, 0, len(cp.Prefix))
		for i, msg := range cp.Prefix {
			raw, err := jsonl.MarshalMessage(msg)
			if err != nil {
				return nil, nil, fmt.Errorf("history: encode checkpoint prefix[%d]: %w", i, err)
			}
			prefix = append(prefix, json.RawMessage(raw))
		}
		ts := cp.UpdatedAt.UTC()
		if ts.IsZero() {
			ts = time.Now().UTC()
		}
		outCP = &chatapi.CheckpointPayload{
			CompactedThroughSeq: int64(cp.CompactedThroughSeq),
			Prefix:              prefix,
			UpdatedAt:           &ts,
		}
	}

	return outRecs, outCP, nil
}

// Append stages messages for atomic Rust /finish commit without mutating committed records.
func (s *Store) Append(ctx context.Context, msgs ...ai.Message) ([]agent.HistoryRecord, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if len(msgs) == 0 {
		return nil, nil
	}

	now := time.Now().UTC()
	s.mu.Lock()
	defer s.mu.Unlock()

	baseSeq := s.lastSeq + len(s.pendingAppend)
	added := make([]agent.HistoryRecord, len(msgs))
	for i, msg := range msgs {
		// Round-trip through jsonl codec to guarantee every part is valid and lossless.
		raw, err := jsonl.MarshalMessage(msg)
		if err != nil {
			return nil, fmt.Errorf("history: marshal staged message: %w", err)
		}
		decoded, err := jsonl.UnmarshalMessage(raw)
		if err != nil {
			return nil, fmt.Errorf("history: unmarshal staged message: %w", err)
		}
		added[i] = agent.HistoryRecord{
			Seq:       baseSeq + i + 1,
			Timestamp: now,
			Message:   decoded,
		}
	}
	s.pendingAppend = append(s.pendingAppend, added...)
	return cloneRecords(added), nil
}

// Load returns a copy of committed history records.
func (s *Store) Load(ctx context.Context) ([]agent.HistoryRecord, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	return cloneRecords(s.records), nil
}

// Range returns committed records within [startSeq, endSeq].
func (s *Store) Range(ctx context.Context, startSeq, endSeq int) ([]agent.HistoryRecord, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if startSeq <= 0 {
		startSeq = 1
	}
	if endSeq > 0 && endSeq < startSeq {
		return nil, nil
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	var out []agent.HistoryRecord
	for _, rec := range s.records {
		if rec.Seq < startSeq {
			continue
		}
		if endSeq > 0 && rec.Seq > endSeq {
			break
		}
		out = append(out, cloneRecord(rec))
	}
	return out, nil
}

// Search performs case-insensitive substring search across committed history records.
func (s *Store) Search(ctx context.Context, query string, limit int) ([]agent.HistoryRecord, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	needle := strings.ToLower(strings.TrimSpace(query))
	if needle == "" {
		return nil, nil
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	var matches []agent.HistoryRecord
	for _, rec := range s.records {
		if strings.Contains(strings.ToLower(rec.Message.Text()), needle) {
			matches = append(matches, cloneRecord(rec))
			if limit > 0 && len(matches) >= limit {
				break
			}
		}
	}
	return matches, nil
}

// DeleteLastTurns is unsupported because Rust owns persisted history immutability.
func (s *Store) DeleteLastTurns(context.Context, int) ([]agent.HistoryRecord, error) {
	return nil, fmt.Errorf("%w: remote history store does not support DeleteLastTurns", ai.ErrUnsupported)
}

// Clear is unsupported because Rust owns persisted history.
func (s *Store) Clear(context.Context) error {
	return fmt.Errorf("%w: remote history store does not support Clear", ai.ErrUnsupported)
}

// SaveCheckpoint stages the latest compaction checkpoint for atomic Rust /finish commit.
func (s *Store) SaveCheckpoint(ctx context.Context, cp agent.CompactionCheckpoint) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	prefix := make([]ai.Message, len(cp.Prefix))
	for i, msg := range cp.Prefix {
		raw, err := jsonl.MarshalMessage(msg)
		if err != nil {
			return fmt.Errorf("history: marshal checkpoint prefix[%d]: %w", i, err)
		}
		decoded, err := jsonl.UnmarshalMessage(raw)
		if err != nil {
			return fmt.Errorf("history: unmarshal checkpoint prefix[%d]: %w", i, err)
		}
		prefix[i] = decoded
	}
	updatedAt := cp.UpdatedAt.UTC()
	if updatedAt.IsZero() {
		updatedAt = time.Now().UTC()
	}
	s.mu.Lock()
	s.pendingCheckpoint = &agent.CompactionCheckpoint{
		Prefix:              prefix,
		CompactedThroughSeq: cp.CompactedThroughSeq,
		UpdatedAt:           updatedAt,
	}
	s.mu.Unlock()
	return nil
}

// LoadCheckpoint returns a copy of the latest committed compaction checkpoint.
func (s *Store) LoadCheckpoint(ctx context.Context) (*agent.CompactionCheckpoint, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	return cloneCheckpoint(s.checkpoint), nil
}

// EncodeMessage encodes a single ai.Message with the SDK's exported JSONL codec.
func EncodeMessage(msg ai.Message) (json.RawMessage, error) {
	raw, err := jsonl.MarshalMessage(msg)
	if err != nil {
		return nil, err
	}
	return json.RawMessage(raw), nil
}

func cloneRecords(src []agent.HistoryRecord) []agent.HistoryRecord {
	if len(src) == 0 {
		return nil
	}
	out := make([]agent.HistoryRecord, len(src))
	for i, rec := range src {
		out[i] = cloneRecord(rec)
	}
	return out
}

func cloneRecord(rec agent.HistoryRecord) agent.HistoryRecord {
	return agent.HistoryRecord{
		Seq:       rec.Seq,
		Timestamp: rec.Timestamp,
		Message:   cloneMessage(rec.Message),
	}
}

func cloneCheckpoint(cp *agent.CompactionCheckpoint) *agent.CompactionCheckpoint {
	if cp == nil {
		return nil
	}
	prefix := make([]ai.Message, len(cp.Prefix))
	for i, msg := range cp.Prefix {
		prefix[i] = cloneMessage(msg)
	}
	return &agent.CompactionCheckpoint{
		Prefix:              prefix,
		CompactedThroughSeq: cp.CompactedThroughSeq,
		UpdatedAt:           cp.UpdatedAt,
	}
}

func cloneMessage(msg ai.Message) ai.Message {
	if len(msg.Parts) == 0 {
		return ai.Message{Role: msg.Role}
	}
	parts := make([]ai.Part, len(msg.Parts))
	for i, raw := range msg.Parts {
		switch p := ai.DerefPart(raw).(type) {
		case ai.ImagePart:
			p.Data = slices.Clone(p.Data)
			parts[i] = p
		case ai.AudioPart:
			p.Data = slices.Clone(p.Data)
			parts[i] = p
		case ai.VideoPart:
			p.Data = slices.Clone(p.Data)
			parts[i] = p
		case ai.ToolCallPart:
			p.Arguments = slices.Clone(p.Arguments)
			parts[i] = p
		default:
			parts[i] = p
		}
	}
	return ai.Message{Role: msg.Role, Parts: parts}
}
