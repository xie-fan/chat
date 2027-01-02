package history

import (
	"encoding/json"
	"fmt"
	"testing"
	"time"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
)

func TestStoreStagingPreservesSeqSignaturesToolsAndDiscardsOnFailure(t *testing.T) {
	initialUser, err := EncodeMessage(ai.UserText("hi"))
	if err != nil {
		t.Fatal(err)
	}
	store, err := NewFromContext(chatapi.ContextResp{
		HistoryVersion:      1,
		LastHistorySeq:      1,
		CompactedThroughSeq: 0,
		Records: []chatapi.HistoryRecordView{{
			Seq:       1,
			Timestamp: time.Now().UTC(),
			Message:   initialUser,
		}},
	})
	if err != nil {
		t.Fatal(err)
	}

	store.BeginTurn()
	assistantMsg := ai.AssistantParts(
		ai.ThinkingPart{Text: "plan", ThoughtSignature: "c2lnLTE="},
		ai.ToolCallPart{ID: "call_1", Name: "get_message", Arguments: json.RawMessage(`{"message_id":"x"}`), ThoughtSignature: "c2lnLTI="},
	)
	toolMsg := ai.ToolResults(ai.ToolResultPart{ToolCallID: "call_1", Name: "get_message", Content: "found"})

	recs, err := store.Append(t.Context(), assistantMsg, toolMsg)
	if err != nil {
		t.Fatal(err)
	}
	if len(recs) != 2 || recs[0].Seq != 2 || recs[1].Seq != 3 {
		t.Fatalf("unexpected staged seqs: %+v", recs)
	}
	if err := store.SaveCheckpoint(t.Context(), agent.CompactionCheckpoint{
		CompactedThroughSeq: 2,
		Prefix:              []ai.Message{ai.UserText("summary prefix")},
	}); err != nil {
		t.Fatal(err)
	}

	// Committed state must remain untouched before CommitTurn.
	committed, err := store.Load(t.Context())
	if err != nil || len(committed) != 1 {
		t.Fatalf("committed store modified before commit: len=%d err=%v", len(committed), err)
	}

	// Encode delta for Rust /finish and verify round-trip decoding retains signatures and tool calls.
	delta, cp, err := store.StagedDelta()
	if err != nil {
		t.Fatal(err)
	}
	if len(delta) != 2 || *delta[0].Seq != 2 || *delta[1].Seq != 3 || cp == nil || cp.CompactedThroughSeq != 2 {
		t.Fatalf("unexpected staged delta: delta=%+v cp=%+v", delta, cp)
	}

	reloaded, err := NewFromContext(chatapi.ContextResp{
		HistoryVersion:      2,
		LastHistorySeq:      3,
		CompactedThroughSeq: 2,
		Checkpoint:          cp,
		Records: []chatapi.HistoryRecordView{
			{Seq: 1, Timestamp: time.Now().UTC(), Message: initialUser},
			{Seq: *delta[0].Seq, Timestamp: *delta[0].Timestamp, Message: delta[0].Message},
			{Seq: *delta[1].Seq, Timestamp: *delta[1].Timestamp, Message: delta[1].Message},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	loadedRecs, _ := reloaded.Load(t.Context())
	if len(loadedRecs) != 3 {
		t.Fatalf("expected 3 records, got %d", len(loadedRecs))
	}
	tp, ok := loadedRecs[1].Message.Parts[0].(ai.ThinkingPart)
	if !ok || tp.ThoughtSignature != "c2lnLTE=" {
		t.Fatalf("thinking signature lost: %+v", loadedRecs[1].Message.Parts[0])
	}
	tc, ok := loadedRecs[1].Message.Parts[1].(ai.ToolCallPart)
	if !ok || tc.ThoughtSignature != "c2lnLTI=" || tc.ID != "call_1" {
		t.Fatalf("tool call signature lost: %+v", loadedRecs[1].Message.Parts[1])
	}
	loadedCP, _ := reloaded.LoadCheckpoint(t.Context())
	if loadedCP == nil || loadedCP.CompactedThroughSeq != 2 || len(loadedCP.Prefix) != 1 || loadedCP.Prefix[0].Text() != "summary prefix" {
		t.Fatalf("checkpoint lost: %+v", loadedCP)
	}

	// DiscardTurn drops staged records cleanly.
	store.DiscardTurn()
	d2, cp2, err := store.StagedDelta()
	if err != nil || len(d2) != 0 || cp2 != nil {
		t.Fatalf("DiscardTurn did not clear staged buffers: %+v %+v %v", d2, cp2, err)
	}
}

func TestReplaceFinalAssistantText(t *testing.T) {
	store, err := NewFromContext(chatapi.ContextResp{
		HistoryVersion: 1,
		LastHistorySeq: 1,
	})
	if err != nil {
		t.Fatal(err)
	}

	store.BeginTurn()
	if store.ReplaceFinalAssistantText("no assistant yet") {
		t.Fatal("expected false on empty pendingAppend")
	}

	// Only user/tool records -> still false.
	if _, err := store.Append(t.Context(), ai.UserText("u1")); err != nil {
		t.Fatal(err)
	}
	if store.ReplaceFinalAssistantText("still no assistant") {
		t.Fatal("expected false when pendingAppend has no assistant message")
	}

	// Earlier assistant with text/tool call, tool result, and final assistant with ThinkingPart only (0 TextParts).
	earlierAsst := ai.AssistantParts(
		ai.TextPart{Text: "calling tool"},
		ai.ToolCallPart{ID: "call_1", Name: "query_tasks", Arguments: json.RawMessage(`{}`)},
	)
	toolRes := ai.ToolResults(ai.ToolResultPart{ToolCallID: "call_1", Name: "query_tasks", Content: "ok"})
	finalThinkingOnly := ai.AssistantParts(
		ai.ThinkingPart{Text: "reasoning", ThoughtSignature: "c2lnLWZpbmFs"},
	)
	if _, err := store.Append(t.Context(), earlierAsst, toolRes, finalThinkingOnly); err != nil {
		t.Fatal(err)
	}

	tsBefore := store.pendingAppend[3].Timestamp
	seqBefore := store.pendingAppend[3].Seq

	if !store.ReplaceFinalAssistantText("authoritative fallback reply") {
		t.Fatal("expected true when replacing thinking-only final assistant message")
	}

	// Also verify replacing again when TextPart already exists strips old TextParts and preserves non-text parts.
	if !store.ReplaceFinalAssistantText("final reply v2") {
		t.Fatal("expected true on second replace")
	}

	if store.pendingAppend[1].Message.Text() != "calling tool" {
		t.Fatalf("earlier assistant text was modified: %q", store.pendingAppend[1].Message.Text())
	}
	finalRec := store.pendingAppend[3]
	if finalRec.Seq != seqBefore || !finalRec.Timestamp.Equal(tsBefore) {
		t.Fatalf("seq/timestamp mutated: got seq=%d ts=%v, want seq=%d ts=%v", finalRec.Seq, finalRec.Timestamp, seqBefore, tsBefore)
	}
	if finalRec.Message.Text() != "final reply v2" {
		t.Fatalf("unexpected final assistant text: %q", finalRec.Message.Text())
	}
	if len(finalRec.Message.Parts) != 2 {
		t.Fatalf("expected ThinkingPart + 1 TextPart, got %d parts: %+v", len(finalRec.Message.Parts), finalRec.Message.Parts)
	}
	tp, ok := finalRec.Message.Parts[0].(ai.ThinkingPart)
	if !ok || tp.ThoughtSignature != "c2lnLWZpbmFs" {
		t.Fatalf("ThinkingPart lost or modified: %+v", finalRec.Message.Parts[0])
	}

	// StagedDelta and CommitTurn remain consistent.
	delta, _, err := store.StagedDelta()
	if err != nil {
		t.Fatal(err)
	}
	if len(delta) != 4 || *delta[3].Seq != int64(seqBefore) {
		t.Fatalf("unexpected delta after replace: %+v", delta)
	}
	store.CommitTurn(2, int64(seqBefore))
	committed, err := store.Load(t.Context())
	if err != nil {
		t.Fatal(err)
	}
	if len(committed) != 4 || committed[3].Message.Text() != "final reply v2" {
		t.Fatalf("unexpected committed records: %+v", committed)
	}
}

func TestCommitTurnPrunesCompactedInMemoryHistory(t *testing.T) {
	t.Run("uncompacted_history_exceeding_cap_is_not_pruned", func(t *testing.T) {
		store, err := NewFromContext(chatapi.ContextResp{
			HistoryVersion: 1,
			LastHistorySeq: 0,
		})
		if err != nil {
			t.Fatal(err)
		}

		total := maxInMemoryHistoryRecords + 40
		store.BeginTurn()
		msgs := make([]ai.Message, total)
		for i := range total {
			msgs[i] = ai.UserText(fmt.Sprintf("msg-%d", i+1))
		}
		if _, err := store.Append(t.Context(), msgs...); err != nil {
			t.Fatal(err)
		}
		store.CommitTurn(2, int64(total))

		loaded, err := store.Load(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		if len(loaded) != total {
			t.Fatalf("expected uncompacted history to retain all %d records, got %d", total, len(loaded))
		}
	})

	t.Run("compacted_history_prunes_oldest_records_down_to_cap", func(t *testing.T) {
		store, err := NewFromContext(chatapi.ContextResp{
			HistoryVersion: 1,
			LastHistorySeq: 0,
		})
		if err != nil {
			t.Fatal(err)
		}

		total := maxInMemoryHistoryRecords + 88 // 600
		compactedThrough := maxInMemoryHistoryRecords + 38
		store.BeginTurn()
		msgs := make([]ai.Message, total)
		for i := range total {
			msgs[i] = ai.UserText(fmt.Sprintf("msg-%d", i+1))
		}
		if _, err := store.Append(t.Context(), msgs...); err != nil {
			t.Fatal(err)
		}
		if err := store.SaveCheckpoint(t.Context(), agent.CompactionCheckpoint{
			CompactedThroughSeq: compactedThrough,
			Prefix:              []ai.Message{ai.UserText("summary")},
		}); err != nil {
			t.Fatal(err)
		}
		store.CommitTurn(2, int64(total))

		loaded, err := store.Load(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		if len(loaded) != maxInMemoryHistoryRecords {
			t.Fatalf("expected compacted history pruned to %d records, got %d", maxInMemoryHistoryRecords, len(loaded))
		}
		wantFirstSeq := total - maxInMemoryHistoryRecords + 1 // 89
		if loaded[0].Seq != wantFirstSeq || loaded[len(loaded)-1].Seq != total {
			t.Fatalf("unexpected seq range after pruning: first=%d last=%d, want %d..%d",
				loaded[0].Seq, loaded[len(loaded)-1].Seq, wantFirstSeq, total)
		}
		cp, err := store.LoadCheckpoint(t.Context())
		if err != nil || cp == nil || cp.CompactedThroughSeq != compactedThrough {
			t.Fatalf("expected checkpoint preserved after pruning, got %+v err=%v", cp, err)
		}
	})

	t.Run("never_prunes_records_past_compacted_through_seq", func(t *testing.T) {
		store, err := NewFromContext(chatapi.ContextResp{
			HistoryVersion: 1,
			LastHistorySeq: 0,
		})
		if err != nil {
			t.Fatal(err)
		}

		total := maxInMemoryHistoryRecords + 10 // 522
		const compactedThrough = 3
		store.BeginTurn()
		msgs := make([]ai.Message, total)
		for i := range total {
			msgs[i] = ai.UserText(fmt.Sprintf("msg-%d", i+1))
		}
		if _, err := store.Append(t.Context(), msgs...); err != nil {
			t.Fatal(err)
		}
		if err := store.SaveCheckpoint(t.Context(), agent.CompactionCheckpoint{
			CompactedThroughSeq: compactedThrough,
			Prefix:              []ai.Message{ai.UserText("summary")},
		}); err != nil {
			t.Fatal(err)
		}
		store.CommitTurn(2, int64(total))

		loaded, err := store.Load(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		wantLen := total - compactedThrough
		if len(loaded) != wantLen {
			t.Fatalf("expected %d records remaining (only seq <= %d pruned), got %d", wantLen, compactedThrough, len(loaded))
		}
		if loaded[0].Seq != compactedThrough+1 {
			t.Fatalf("expected first remaining seq=%d, got %d", compactedThrough+1, loaded[0].Seq)
		}
	})
}
