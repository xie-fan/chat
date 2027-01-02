package chatapi

import (
	"encoding/json"
	"fmt"
	"time"
)

const (
	LeaseTokenHeader = "x-agent-lease-token"

	ProtocolOpenAIChat      = "openai_chat"
	ProtocolOpenAIResponses = "openai_responses"
	ProtocolGemini          = "gemini"
	ProtocolOpenAISTT       = "openai_stt"

	ModelKindLLM = "llm"
	ModelKindSTT = "stt"
)

// ClaimReq matches Rust worker::ClaimReq.
type ClaimReq struct {
	WorkerID     string `json:"worker_id,omitempty"`
	OwnerID      string `json:"owner_id,omitempty"`
	LeaseTTLSecs uint64 `json:"lease_ttl_secs,omitzero"`
}

// ClaimResp matches Rust worker::ClaimResp.
type ClaimResp struct {
	Claimed bool      `json:"claimed"`
	Job     *ClaimJob `json:"job"`
}

// ClaimJob matches Rust worker::ClaimJob.
type ClaimJob struct {
	Lease  LeaseView       `json:"lease"`
	Agent  ClaimAgentView  `json:"agent"`
	Input  ClaimInputView  `json:"input"`
	Models ClaimModelsView `json:"models"`
}

// LeaseView matches Rust worker::LeaseView.
type LeaseView struct {
	Token            string    `json:"token"`
	InputID          string    `json:"input_id"`
	OwnerID          string    `json:"owner_id"`
	ServerInstanceID string    `json:"server_instance_id"`
	RestoreEpoch     int64     `json:"restore_epoch"`
	HistoryVersion   int64     `json:"history_version"`
	Attempt          int32     `json:"attempt"`
	ClaimedAt        time.Time `json:"claimed_at"`
	ExpiresAt        time.Time `json:"expires_at"`
}

// String redacts the lease token.
func (l LeaseView) String() string {
	return fmt.Sprintf("input=%s owner=%s attempt=%d version=%d epoch=%d token=[REDACTED]",
		l.InputID, l.OwnerID, l.Attempt, l.HistoryVersion, l.RestoreEpoch)
}

// ClaimAgentView matches Rust worker::ClaimAgentView.
type ClaimAgentView struct {
	OwnerID             string `json:"owner_id"`
	AgentUserID         string `json:"agent_user_id"`
	DMID                string `json:"dm_id"`
	DisplayName         string `json:"display_name"`
	Persona             string `json:"persona"`
	DefaultHarness      string `json:"default_harness,omitempty"`
	HistoryVersion      int64  `json:"history_version"`
	LastHistorySeq      int64  `json:"last_history_seq"`
	CompactedThroughSeq int64  `json:"compacted_through_seq"`
}

// ClaimInputView matches Rust worker::ClaimInputView.
type ClaimInputView struct {
	ID                   string                `json:"id"`
	Seq                  int64                 `json:"seq"`
	SourceKind           string                `json:"source_kind"`
	SourceKey            string                `json:"source_key"`
	MessageID            *string               `json:"message_id"`
	BatchID              *string               `json:"batch_id"`
	CreatedAt            time.Time             `json:"created_at"`
	Messages             []InternalMessageView `json:"messages"`
	DeviceEvent          *ClaimDeviceEventView `json:"device_event,omitempty"`
	RegisteredOperations []TaskOperationView   `json:"registered_operations,omitempty"`
	ReferencedTasks      []MessageTaskLinkView `json:"referenced_tasks,omitempty"`
}

// ClaimModelsView matches Rust worker::ClaimModelsView.
type ClaimModelsView struct {
	Primary               ResolvedModelConfig  `json:"primary"`
	Summary               *ResolvedModelConfig `json:"summary"`
	SummaryFollowsPrimary bool                 `json:"summary_follows_primary"`
	SummaryError          string               `json:"summary_error,omitempty"`
	STT                   *ResolvedModelConfig `json:"stt"`
	STTError              string               `json:"stt_error,omitempty"`
}

// ModelCapabilities matches Rust models::ModelCapabilities.
type ModelCapabilities struct {
	Vision     bool `json:"vision"`
	Tools      bool `json:"tools"`
	Streaming  bool `json:"streaming"`
	Thinking   bool `json:"thinking"`
	AudioInput bool `json:"audio_input"`
}

// ResolvedModelConfig matches Rust models::ResolvedModelConfig.
type ResolvedModelConfig struct {
	ID               string            `json:"id"`
	ProviderID       string            `json:"provider_id"`
	ProviderName     string            `json:"provider_name"`
	ProviderProtocol string            `json:"provider_protocol"`
	Protocol         string            `json:"protocol"`
	ModelID          string            `json:"model_id"`
	DisplayName      string            `json:"display_name"`
	ModelKind        string            `json:"model_kind"`
	BaseURL          string            `json:"base_url"`
	APIKey           string            `json:"api_key"`
	ExtraConfig      json.RawMessage   `json:"extra_config"`
	Capabilities     ModelCapabilities `json:"capabilities"`
	ContextLimit     int               `json:"context_limit"`
	MaxOutputTokens  int               `json:"max_output_tokens"`
}

// String redacts the provider API key.
func (m ResolvedModelConfig) String() string {
	return fmt.Sprintf("id=%s protocol=%s model=%s provider=%s api_key=[REDACTED]",
		m.ID, m.Protocol, m.ModelID, m.ProviderName)
}

// AttachmentView matches Rust model::AttachmentView.
type AttachmentView struct {
	ID         string `json:"id"`
	FileName   string `json:"file_name"`
	MIME       string `json:"mime"`
	Size       int64  `json:"size"`
	Width      *int32 `json:"width"`
	Height     *int32 `json:"height"`
	HasThumb   bool   `json:"has_thumb"`
	DurationMs *int32 `json:"duration_ms"`
}

// IsVoice reports whether this attachment is a voice bar (distinguished by duration_ms).
func (a *AttachmentView) IsVoice() bool {
	return a != nil && a.DurationMs != nil && *a.DurationMs > 0
}

// ReplyPreview matches Rust model::ReplyPreview.
type ReplyPreview struct {
	MessageID      string  `json:"message_id"`
	Seq            int64   `json:"seq"`
	SenderName     string  `json:"sender_name"`
	Excerpt        string  `json:"excerpt"`
	Kind           string  `json:"kind"`
	Deleted        bool    `json:"deleted"`
	RecalledByName *string `json:"recalled_by_name"`
}

// RecordPreviewItem matches Rust model::RecordPreviewItem.
type RecordPreviewItem struct {
	SenderName string `json:"sender_name"`
	Kind       string `json:"kind"`
	Text       string `json:"text"`
}

// RecordPreview matches Rust model::RecordPreview.
type RecordPreview struct {
	Title string              `json:"title"`
	Count int64               `json:"count"`
	Items []RecordPreviewItem `json:"items"`
}

// AiBatchContext matches Rust model::AiBatchContext.
type AiBatchContext struct {
	ID    string `json:"id"`
	Index int32  `json:"index"`
	Count int32  `json:"count"`
}

// AiContext matches Rust model::AiContext.
type AiContext struct {
	ProjectID            string          `json:"project_id,omitempty"`
	ProjectName          string          `json:"project_name,omitempty"`
	IdentityID           string          `json:"identity_id,omitempty"`
	IdentityName         string          `json:"identity_name,omitempty"`
	ModelOverride        string          `json:"model_override,omitempty"`
	ThinkingLevel        string          `json:"thinking_level,omitempty"`
	PermissionPolicy     string          `json:"permission_policy,omitempty"`
	ReferencedMessageIDs []string        `json:"referenced_message_ids,omitempty"`
	Batch                *AiBatchContext `json:"batch,omitempty"`
}

// InternalMessageView matches Rust worker::InternalMessageView (flattened MessageView + transcript + record).
type InternalMessageView struct {
	ID             string          `json:"id"`
	ConversationID string          `json:"conversation_id"`
	Seq            int64           `json:"seq"`
	SenderID       string          `json:"sender_id"`
	SenderUsername string          `json:"sender_username"`
	SenderName     string          `json:"sender_name"`
	Content        string          `json:"content"`
	Kind           string          `json:"kind"`
	Attachment     *AttachmentView `json:"attachment"`
	ReplyToID      *string         `json:"reply_to_id"`
	ReplyToPreview *ReplyPreview   `json:"reply_to_preview"`
	DeletedAt      *time.Time      `json:"deleted_at"`
	Recalled       bool            `json:"recalled"`
	RecalledByName *string         `json:"recalled_by_name"`
	ForwardedFrom  *string         `json:"forwarded_from"`
	RecordPreview  *RecordPreview  `json:"record_preview"`
	AIContext      *AiContext      `json:"ai_context"`
	CreatedAt      time.Time       `json:"created_at"`
	Transcript     *string         `json:"transcript"`
	Record         json.RawMessage `json:"record"`
}

// IsRecalled reports whether this message has been soft-deleted/recalled.
func (m InternalMessageView) IsRecalled() bool {
	return m.Recalled || m.DeletedAt != nil
}

// RenewReq matches Rust worker::RenewReq (lease token sent via header).
type RenewReq struct {
	LeaseTTLSecs uint64 `json:"lease_ttl_secs,omitzero"`
}

// RenewResp matches Rust worker::RenewResp.
type RenewResp struct {
	InputID          string    `json:"input_id"`
	OwnerID          string    `json:"owner_id"`
	ServerInstanceID string    `json:"server_instance_id"`
	RestoreEpoch     int64     `json:"restore_epoch"`
	HistoryVersion   int64     `json:"history_version"`
	Attempt          int32     `json:"attempt"`
	ExpiresAt        time.Time `json:"expires_at"`
}

// InputStatusResp matches Rust worker::InputStatusResp.
type InputStatusResp struct {
	InputID             string          `json:"input_id"`
	OwnerID             string          `json:"owner_id"`
	Seq                 int64           `json:"seq"`
	SourceKind          string          `json:"source_kind"`
	Status              string          `json:"status"`
	Attempt             int32           `json:"attempt"`
	HistoryVersion      int64           `json:"history_version"`
	LastHistorySeq      int64           `json:"last_history_seq"`
	CompactedThroughSeq int64           `json:"compacted_through_seq"`
	LeaseMatches        *bool           `json:"lease_matches,omitempty"`
	ReplyMessageID      *string         `json:"reply_message_id"`
	LastError           *string         `json:"last_error"`
	Result              json.RawMessage `json:"result"`
	UpdatedAt           time.Time       `json:"updated_at"`
}

// HistoryRecordView matches Rust worker::HistoryRecordView.
type HistoryRecordView struct {
	Seq       int64           `json:"seq"`
	Timestamp time.Time       `json:"timestamp"`
	Message   json.RawMessage `json:"message"`
}

// CheckpointPayload matches Rust checkpoint JSON in both ContextResp and FinishReq.
type CheckpointPayload struct {
	CompactedThroughSeq int64             `json:"compacted_through_seq"`
	Prefix              []json.RawMessage `json:"prefix"`
	UpdatedAt           *time.Time        `json:"updated_at,omitempty"`
}

// ContextResp matches Rust worker::ContextResp.
type ContextResp struct {
	OwnerID             string              `json:"owner_id"`
	AgentUserID         string              `json:"agent_user_id"`
	DMID                string              `json:"dm_id"`
	DisplayName         string              `json:"display_name"`
	Persona             string              `json:"persona"`
	DefaultHarness      string              `json:"default_harness,omitempty"`
	HistoryVersion      int64               `json:"history_version"`
	LastHistorySeq      int64               `json:"last_history_seq"`
	CompactedThroughSeq int64               `json:"compacted_through_seq"`
	Checkpoint          *CheckpointPayload  `json:"checkpoint"`
	Records             []HistoryRecordView `json:"records"`
}

// SearchMessagesParams holds query parameters for GET /messages/search.
type SearchMessagesParams struct {
	Query          string
	ConversationID string
	SenderID       string
	Kind           string
	From           string
	To             string
	Before         string
	BeforeID       string
	Limit          int
}

// InternalMessagesPage matches Rust worker::InternalMessagesPage.
type InternalMessagesPage struct {
	Messages []InternalMessageView `json:"messages"`
	HasMore  bool                  `json:"has_more"`
}

// SaveTranscriptReq matches Rust worker::SaveTranscriptReq.
type SaveTranscriptReq struct {
	Transcript    string `json:"transcript"`
	Language      string `json:"language,omitempty"`
	ModelID       string `json:"model_id,omitempty"`
	ProviderModel string `json:"provider_model,omitempty"`
}

// TranscriptView matches Rust worker::TranscriptView.
type TranscriptView struct {
	MessageID     string    `json:"message_id"`
	Transcript    string    `json:"transcript"`
	Language      *string   `json:"language"`
	ModelID       *string   `json:"model_id"`
	ProviderModel *string   `json:"provider_model"`
	UpdatedAt     time.Time `json:"updated_at"`
}

// HistoryRecordIn matches Rust worker::HistoryRecordIn.
type HistoryRecordIn struct {
	Seq       *int64          `json:"seq,omitempty"`
	Timestamp *time.Time      `json:"timestamp,omitempty"`
	Message   json.RawMessage `json:"message"`
}

// UsageRecordIn matches Rust worker::UsageRecordIn.
type UsageRecordIn struct {
	Source           string     `json:"source"`
	ProviderID       string     `json:"provider_id,omitempty"`
	ModelID          string     `json:"model_id,omitempty"`
	ProviderModel    string     `json:"provider_model,omitempty"`
	Step             int        `json:"step,omitzero"`
	InputTokens      int        `json:"input_tokens,omitzero"`
	OutputTokens     int        `json:"output_tokens,omitzero"`
	CachedTokens     int        `json:"cached_tokens,omitzero"`
	CacheWriteTokens int        `json:"cache_write_tokens,omitzero"`
	ReasoningTokens  int        `json:"reasoning_tokens,omitzero"`
	TotalTokens      int        `json:"total_tokens,omitzero"`
	Timestamp        *time.Time `json:"timestamp,omitempty"`
}

// FinishReplyIn matches Rust worker::FinishReplyIn.
type FinishReplyIn struct {
	Content   string  `json:"content"`
	ReplyToID *string `json:"reply_to_id,omitempty"`
}

// FinishReq matches Rust worker::FinishReq.
type FinishReq struct {
	BaseHistoryVersion int64              `json:"base_history_version"`
	HistoryAppend      []HistoryRecordIn  `json:"history_append"`
	Checkpoint         *CheckpointPayload `json:"checkpoint,omitempty"`
	Usage              []UsageRecordIn    `json:"usage,omitempty"`
	Reply              *FinishReplyIn     `json:"reply"`
}

// FinishResp matches Rust worker::FinishResp.
type FinishResp struct {
	InputID             string  `json:"input_id"`
	OwnerID             string  `json:"owner_id"`
	Status              string  `json:"status"`
	HistoryVersion      int64   `json:"history_version"`
	LastHistorySeq      int64   `json:"last_history_seq"`
	CompactedThroughSeq int64   `json:"compacted_through_seq"`
	AppendedSeqs        []int64 `json:"appended_seqs"`
	ReplyMessageID      *string `json:"reply_message_id"`
	ReplySeq            *int64  `json:"reply_seq"`
}

// FailReq matches Rust worker::FailReq.
type FailReq struct {
	ErrorCode    string          `json:"error_code"`
	ErrorMessage string          `json:"error_message,omitempty"`
	UserNotice   *string         `json:"user_notice,omitempty"`
	Retryable    bool            `json:"retryable"`
	Usage        []UsageRecordIn `json:"usage,omitempty"`
}

// FailResp matches Rust worker::FailResp.
type FailResp struct {
	InputID         string  `json:"input_id"`
	OwnerID         string  `json:"owner_id"`
	Status          string  `json:"status"`
	ErrorCode       string  `json:"error_code"`
	Retryable       bool    `json:"retryable"`
	NoticeMessageID *string `json:"notice_message_id"`
}

// DownloadedAttachment holds downloaded attachment bytes and HTTP metadata.
type DownloadedAttachment struct {
	Data        []byte
	ContentType string
	FileName    string
	Truncated   bool
}

// HostHarnessView matches one harness entry inside PersonalAgentHostView.Harnesses.
type HostHarnessView struct {
	ID                string   `json:"id"`
	Enabled           bool     `json:"enabled"`
	Installed         *bool    `json:"installed,omitempty"`
	Available         *bool    `json:"available,omitempty"`
	SupportsCreate    *bool    `json:"supports_create,omitempty"`
	Version           string   `json:"version,omitempty"`
	Capabilities      []string `json:"capabilities,omitempty"`
	VerifiedAt        string   `json:"verified_at,omitempty"`
	UnavailableCode   string   `json:"unavailable_code,omitempty"`
	UnavailableReason string   `json:"unavailable_reason,omitempty"`
}

// HostProjectView matches one project entry inside PersonalAgentHostView.Projects.
type HostProjectView struct {
	ID               string   `json:"id"`
	Name             string   `json:"name"`
	Aliases          []string `json:"aliases,omitempty"`
	Directories      []string `json:"directories,omitempty"`
	NativeHarness    string   `json:"native_harness,omitempty"`
	NativeProjectID  string   `json:"native_project_id,omitempty"`
	PreferredHarness string   `json:"preferred_harness,omitempty"`
	Source           string   `json:"source,omitempty"`
}

// PersonalAgentHostView matches Rust devices::PersonalAgentHostView.
type PersonalAgentHostView struct {
	HostID            string            `json:"host_id"`
	Name              string            `json:"name"`
	OS                string            `json:"os"`
	Online            bool              `json:"online"`
	PersonalAgentV1   bool              `json:"personal_agent_v1"`
	MyRole            string            `json:"my_role"`
	GrantsVersion     int64             `json:"grants_version"`
	BoundMachineID    *string           `json:"bound_machine_id"`
	BoundMachineName  *string           `json:"bound_machine_name"`
	BoundAt           *time.Time        `json:"bound_at"`
	LocalToolsEnabled bool              `json:"local_tools_enabled"`
	ApprovalMode      string            `json:"approval_mode"`
	DefaultHarness    string            `json:"default_harness"`
	AllowedRoots      []string          `json:"allowed_roots"`
	Harnesses         []HostHarnessView `json:"harnesses"`
	Projects          []HostProjectView `json:"projects"`
	Capabilities      json.RawMessage   `json:"capabilities"`
	SnapshotUpdatedAt *time.Time        `json:"snapshot_updated_at"`
}

// TaskAttachmentView matches Rust tasks::TaskAttachmentView.
type TaskAttachmentView struct {
	AttachmentID string  `json:"attachment_id"`
	Available    bool    `json:"available"`
	FileName     *string `json:"file_name,omitempty"`
	MIME         *string `json:"mime,omitempty"`
	Size         *int64  `json:"size,omitempty"`
}

// TaskArtifactView matches Rust artifacts::TaskArtifactView.
type TaskArtifactView struct {
	ArtifactID   string    `json:"artifact_id"`
	AttachmentID string    `json:"attachment_id"`
	MessageID    *string   `json:"message_id,omitempty"`
	TaskID       string    `json:"task_id"`
	OperationID  *string   `json:"operation_id,omitempty"`
	EventID      *string   `json:"event_id,omitempty"`
	Source       string    `json:"source"`
	SourcePath   *string   `json:"source_path,omitempty"`
	Available    bool      `json:"available"`
	FileName     *string   `json:"file_name,omitempty"`
	MIME         *string   `json:"mime,omitempty"`
	Size         *int64    `json:"size,omitempty"`
	Width        *int32    `json:"width,omitempty"`
	Height       *int32    `json:"height,omitempty"`
	HasThumb     bool      `json:"has_thumb"`
	CreatedAt    time.Time `json:"created_at"`
}

// TaskOperationView matches Rust tasks::TaskOperationView.
type TaskOperationView struct {
	ID                            string               `json:"id"`
	TaskID                        string               `json:"task_id"`
	Seq                           int64                `json:"seq"`
	Kind                          string               `json:"kind"`
	ToolName                      string               `json:"tool_name"`
	Status                        string               `json:"status"`
	ApprovalRequired              bool                 `json:"approval_required"`
	DispatchState                 string               `json:"dispatch_state,omitempty"`
	QueuedWhileOffline            bool                 `json:"queued_while_offline,omitzero"`
	ApprovalID                    *string              `json:"approval_id,omitempty"`
	ApprovalStatus                *string              `json:"approval_status,omitempty"`
	ApprovalDecidedBy             *string              `json:"approval_decided_by,omitempty"`
	ApprovalDecidedAt             *time.Time           `json:"approval_decided_at,omitempty"`
	ReconcileStatus               *string              `json:"reconcile_status,omitempty"`
	ReconcileReason               *string              `json:"reconcile_reason,omitempty"`
	ReconcileEventID              *string              `json:"reconcile_event_id,omitempty"`
	InputID                       *string              `json:"input_id"`
	SourceMessageID               *string              `json:"source_message_id"`
	ReplyMessageID                *string              `json:"reply_message_id"`
	TargetOpID                    *string              `json:"target_op_id"`
	SourceRecalled                bool                 `json:"source_recalled,omitzero"`
	Instruction                   string               `json:"instruction"`
	DeliveredInstruction          *string              `json:"delivered_instruction,omitempty"`
	DeliveredInstructionTruncated bool                 `json:"delivered_instruction_truncated,omitzero"`
	DeliveredAttachments          json.RawMessage      `json:"delivered_attachments,omitempty"`
	Params                        json.RawMessage      `json:"params"`
	AttachmentIDs                 []string             `json:"attachment_ids"`
	Attachments                   []TaskAttachmentView `json:"attachments"`
	ReceiptID                     *string              `json:"receipt_id"`
	ReceiptStatus                 *string              `json:"receipt_status"`
	Receipt                       json.RawMessage      `json:"receipt"`
	ReceiptAt                     *time.Time           `json:"receipt_at"`
	ResultSummary                 *string              `json:"result_summary"`
	Result                        json.RawMessage      `json:"result"`
	CreatedAt                     time.Time            `json:"created_at"`
	UpdatedAt                     time.Time            `json:"updated_at"`
}

// TaskEventView matches Rust tasks::TaskEventView.
type TaskEventView struct {
	ID              string          `json:"id"`
	TaskID          string          `json:"task_id"`
	OperationID     *string         `json:"operation_id"`
	HostID          string          `json:"host_id"`
	ExternalEventID string          `json:"external_event_id"`
	Kind            string          `json:"kind"`
	NativeSessionID *string         `json:"native_session_id"`
	NativeTurnID    *string         `json:"native_turn_id"`
	Summary         string          `json:"summary"`
	Content         string          `json:"content"`
	Artifacts       json.RawMessage `json:"artifacts"`
	Payload         json.RawMessage `json:"payload"`
	InputID         *string         `json:"input_id"`
	ReplyMessageID  *string         `json:"reply_message_id"`
	OccurredAt      time.Time       `json:"occurred_at"`
	CreatedAt       time.Time       `json:"created_at"`
}

// TaskView matches Rust tasks::TaskView.
type TaskView struct {
	ID              string              `json:"id"`
	OwnerID         string              `json:"owner_id"`
	DMID            string              `json:"dm_id"`
	HostID          string              `json:"host_id"`
	HostName        string              `json:"host_name"`
	HostOnline      bool                `json:"host_online"`
	TaskKind        string              `json:"task_kind"`
	Executor        string              `json:"executor"`
	ProjectID       *string             `json:"project_id"`
	ProjectName     *string             `json:"project_name"`
	NativeProjectID *string             `json:"native_project_id"`
	WorkDir         string              `json:"work_dir"`
	NativeSessionID *string             `json:"native_session_id"`
	Title           string              `json:"title"`
	Status          string              `json:"status"`
	CancelRequested bool                `json:"cancel_requested"`
	ApprovalPolicy  string              `json:"approval_policy"`
	SourceInputID   *string             `json:"source_input_id"`
	SourceMessageID *string             `json:"source_message_id"`
	ReplyMessageID  *string             `json:"reply_message_id"`
	ResultSummary   *string             `json:"result_summary"`
	Result          json.RawMessage     `json:"result"`
	LastEvent       *TaskEventView      `json:"last_event"`
	Artifacts       []TaskArtifactView  `json:"artifacts,omitempty"`
	Operations      []TaskOperationView `json:"operations"`
	Events          []TaskEventView     `json:"events"`
	CreatedAt       time.Time           `json:"created_at"`
	UpdatedAt       time.Time           `json:"updated_at"`
}

// MessageTaskLinkView matches Rust tasks::MessageTaskLinkView.
type MessageTaskLinkView struct {
	MessageID          string  `json:"message_id"`
	LinkSource         string  `json:"link_source"`
	TaskID             string  `json:"task_id"`
	OperationID        *string `json:"operation_id"`
	OperationSeq       *int64  `json:"operation_seq"`
	EventID            *string `json:"event_id"`
	HostID             string  `json:"host_id"`
	HostName           string  `json:"host_name"`
	TaskKind           string  `json:"task_kind"`
	Executor           string  `json:"executor"`
	ProjectName        *string `json:"project_name"`
	WorkDir            string  `json:"work_dir"`
	Title              string  `json:"title"`
	Status             string  `json:"status"`
	CancelRequested    bool    `json:"cancel_requested"`
	InstructionExcerpt *string `json:"instruction_excerpt"`
}

// ClaimReconcileView matches Rust task_events::ClaimReconcileView.
type ClaimReconcileView struct {
	TaskID                string   `json:"task_id"`
	OperationID           string   `json:"operation_id"`
	Reason                string   `json:"reason"`
	Status                string   `json:"status"`
	AllowedDecisions      []string `json:"allowed_decisions"`
	Verbatim              bool     `json:"verbatim,omitzero"`
	HasNewerOwnerMessages bool     `json:"has_newer_owner_messages,omitzero"`
}

// ClaimDeviceEventView matches Rust task_events::ClaimDeviceEventView.
type ClaimDeviceEventView struct {
	EventID              string              `json:"event_id"`
	ExternalEventID      string              `json:"external_event_id"`
	TaskID               string              `json:"task_id"`
	OperationID          *string             `json:"operation_id"`
	HostID               string              `json:"host_id"`
	HostName             string              `json:"host_name"`
	TaskKind             string              `json:"task_kind"`
	Executor             string              `json:"executor"`
	ProjectID            *string             `json:"project_id"`
	ProjectName          *string             `json:"project_name"`
	NativeProjectID      *string             `json:"native_project_id,omitempty"`
	WorkDir              string              `json:"work_dir"`
	NativeSessionID      *string             `json:"native_session_id"`
	NativeTurnID         *string             `json:"native_turn_id"`
	Title                string              `json:"title"`
	TaskStatus           string              `json:"task_status"`
	EventKind            string              `json:"event_kind"`
	Summary              string              `json:"summary"`
	Content              string              `json:"content"`
	Artifacts            json.RawMessage     `json:"artifacts"`
	Payload              json.RawMessage     `json:"payload,omitempty"`
	OperationInstruction *string             `json:"operation_instruction"`
	SourceMessageID      *string             `json:"source_message_id"`
	OccurredAt           time.Time           `json:"occurred_at"`
	Reconcile            *ClaimReconcileView `json:"reconcile,omitempty"`
}

// ReconcileOperationReq matches Rust tasks::ReconcileOperationReq (strictly deny_unknown_fields).
type ReconcileOperationReq struct {
	TaskID              string `json:"task_id"`
	OperationID         string `json:"operation_id"`
	Decision            string `json:"decision"`
	AdjustedInstruction string `json:"adjusted_instruction,omitempty"`
	Summary             string `json:"summary,omitempty"`
}

// OperateTaskReq matches Rust tasks::OperateTaskReq (strictly deny_unknown_fields on Rust side).
type OperateTaskReq struct {
	Kind               string          `json:"kind"`
	TaskID             string          `json:"task_id"`
	OpID               string          `json:"op_id"`
	BaseHistoryVersion *int64          `json:"base_history_version,omitempty"`
	SourceMessageID    *string         `json:"source_message_id,omitempty"`
	TaskKind           string          `json:"task_kind,omitempty"`
	HostID             string          `json:"host_id,omitempty"`
	Executor           string          `json:"executor,omitempty"`
	ProjectID          string          `json:"project_id,omitempty"`
	WorkDir            string          `json:"work_dir,omitempty"`
	Title              string          `json:"title,omitempty"`
	Instruction        string          `json:"instruction,omitempty"`
	ToolArgs           json.RawMessage `json:"tool_args,omitempty"`
	AttachmentIDs      []string        `json:"attachment_ids,omitempty"`
	Verbatim           bool            `json:"verbatim,omitzero"`
	TargetOpID         string          `json:"target_op_id,omitempty"`
	Reason             string          `json:"reason,omitempty"`
}

// OperateTaskResp matches Rust tasks::OperateTaskResp.
type OperateTaskResp struct {
	Task      TaskView          `json:"task"`
	Operation TaskOperationView `json:"operation"`
	Replayed  bool              `json:"replayed"`
}

// ListTasksParams holds query parameters for GET /internal/agent/inputs/{id}/tasks.
type ListTasksParams struct {
	Status           string
	HostID           string
	MessageID        string
	CurrentInputOnly bool
	Limit            int
}

// InternalTasksListResp matches Rust tasks::InternalTasksListResp.
type InternalTasksListResp struct {
	Tasks                  []TaskView            `json:"tasks"`
	CurrentInputOperations []TaskOperationView   `json:"current_input_operations"`
	MessageMatches         []MessageTaskLinkView `json:"message_matches"`
}

// FetchTaskArtifactReq matches Rust host_attachments::FetchTaskArtifactReq (deny_unknown_fields).
type FetchTaskArtifactReq struct {
	Path           string `json:"path"`
	OperationID    string `json:"operation_id,omitempty"`
	EventID        string `json:"event_id,omitempty"`
	ClientUploadID string `json:"client_upload_id,omitempty"`
	Caption        string `json:"caption,omitempty"`
	DeliverMessage *bool  `json:"deliver_message,omitempty"`
}

// HostArtifactUploadResp matches Rust host_attachments::HostArtifactUploadResp.
type HostArtifactUploadResp struct {
	ArtifactID   string  `json:"artifact_id"`
	AttachmentID string  `json:"attachment_id"`
	MessageID    *string `json:"message_id,omitempty"`
	TaskID       string  `json:"task_id"`
	OperationID  *string `json:"operation_id,omitempty"`
	EventID      *string `json:"event_id,omitempty"`
	FileName     string  `json:"file_name"`
	MIME         string  `json:"mime"`
	Size         int64   `json:"size"`
	Width        *int32  `json:"width,omitempty"`
	Height       *int32  `json:"height,omitempty"`
	HasThumb     bool    `json:"has_thumb"`
	Source       string  `json:"source"`
	SourcePath   *string `json:"source_path,omitempty"`
	Replayed     bool    `json:"replayed"`
}
