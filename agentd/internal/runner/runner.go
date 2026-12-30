package runner

import (
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"time"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/config"
	"github.com/xie-fan/chat/agentd/internal/history"
	"github.com/xie-fan/chat/agentd/internal/media"
	"github.com/xie-fan/chat/agentd/internal/models"
	chattools "github.com/xie-fan/chat/agentd/internal/tools"
)

const (
	minRenewInterval     = 50 * time.Millisecond
	maxRenewInterval     = 30 * time.Second
	maxCommitAttempts    = 3
	maxUsageRecordsLimit = 200
)

var errLeaseLost = errors.New("runner: input lease lost")

// Options configures optional Runner dependencies and future plugin extension points (e.g. T09).
type Options struct {
	Logger       *slog.Logger
	ExtraPlugins []agent.Plugin
}

type ownerGate struct {
	ch   chan struct{}
	refs int
}

// Runner polls Rust's internal claim endpoint, enforces per-owner serialization with
// cross-owner concurrency, maintains active lease renewals, executes SDK turns, and
// atomically commits history, checkpoints, usage, and replies.
type Runner struct {
	cfg          config.Config
	client       *chatapi.Client
	factory      *models.Factory
	sessions     *sessionCache
	logger       *slog.Logger
	extraPlugins []agent.Plugin

	ownerMu    sync.Mutex
	ownerGates map[string]*ownerGate
	wakeCh     chan struct{}
}

// New creates a Runner ready to execute Run.
func New(cfg config.Config, client *chatapi.Client, factory *models.Factory, opts Options) *Runner {
	logger := opts.Logger
	if logger == nil {
		logger = slog.Default()
	}
	if cfg.MaxConcurrency <= 0 {
		cfg.MaxConcurrency = 8
	}
	if cfg.PollMin <= 0 {
		cfg.PollMin = 300 * time.Millisecond
	}
	if cfg.PollMax < cfg.PollMin {
		cfg.PollMax = max(cfg.PollMin*4, 3*time.Second)
	}
	if cfg.LeaseTTL <= 0 {
		cfg.LeaseTTL = 60 * time.Second
	}
	if cfg.ShutdownTimeout <= 0 {
		cfg.ShutdownTimeout = 15 * time.Second
	}
	if cfg.HTTPTimeout <= 0 {
		cfg.HTTPTimeout = 30 * time.Second
	}
	if cfg.InternalRetryDelay <= 0 {
		cfg.InternalRetryDelay = 250 * time.Millisecond
	}
	if cfg.MaxSteps <= 0 {
		cfg.MaxSteps = 12
	}
	if cfg.MaxImageBytes <= 0 {
		cfg.MaxImageBytes = 10 << 20
	}
	if cfg.MaxAudioBytes <= 0 {
		cfg.MaxAudioBytes = 25 << 20
	}
	if cfg.MaxTextFileBytes <= 0 {
		cfg.MaxTextFileBytes = 4 << 20
	}
	return &Runner{
		cfg:          cfg,
		client:       client,
		factory:      factory,
		sessions:     newSessionCache(),
		logger:       logger,
		extraPlugins: opts.ExtraPlugins,
		ownerGates:   make(map[string]*ownerGate),
		wakeCh:       make(chan struct{}, 1),
	}
}

// Run runs the claim-and-execute daemon loop until ctx is canceled, then waits up to
// ShutdownTimeout for in-flight turns to stop and closes all cached sessions.
func (r *Runner) Run(ctx context.Context) error {
	sem := make(chan struct{}, r.cfg.MaxConcurrency)
	var wg sync.WaitGroup
	runCtx, cancelRuns := context.WithCancel(ctx)
	defer cancelRuns()

	backoff := r.cfg.PollMin
	leaseSecs := uint64(max(int64(r.cfg.LeaseTTL/time.Second), 1))

	for {
		select {
		case <-ctx.Done():
			goto shutdown
		case sem <- struct{}{}:
		}

		if ctx.Err() != nil {
			<-sem
			goto shutdown
		}

		resp, err := r.client.Claim(ctx, chatapi.ClaimReq{
			WorkerID:     r.cfg.WorkerID,
			LeaseTTLSecs: leaseSecs,
		})
		if err != nil {
			<-sem
			if ctx.Err() != nil {
				goto shutdown
			}
			r.logger.Warn("claim failed; backing off",
				"err", models.RedactSecrets(err.Error(), r.cfg.ServiceToken),
				"backoff", backoff)
			if !r.sleepOrWake(ctx, backoff) {
				goto shutdown
			}
			backoff = min(backoff*2, r.cfg.PollMax)
			continue
		}

		if !resp.Claimed || resp.Job == nil {
			<-sem
			if !r.sleepOrWake(ctx, backoff) {
				goto shutdown
			}
			backoff = min(backoff*2, r.cfg.PollMax)
			continue
		}

		job := *resp.Job
		backoff = r.cfg.PollMin
		wg.Go(func() {
			defer func() {
				<-sem
				r.nudge()
			}()
			release, ok := r.acquireOwnerGate(runCtx, job.Lease.OwnerID)
			if !ok {
				return
			}
			defer release()
			r.handleJob(runCtx, job)
		})
	}

shutdown:
	cancelRuns()
	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()
	timer := time.NewTimer(r.cfg.ShutdownTimeout)
	defer timer.Stop()
	select {
	case <-done:
	case <-timer.C:
		r.logger.Warn("graceful shutdown timeout reached before all workers exited",
			"timeout", r.cfg.ShutdownTimeout)
	}
	r.sessions.CloseAll()
	return nil
}

func (r *Runner) acquireOwnerGate(ctx context.Context, ownerID string) (func(), bool) {
	r.ownerMu.Lock()
	gate := r.ownerGates[ownerID]
	if gate == nil {
		gate = &ownerGate{ch: make(chan struct{}, 1)}
		r.ownerGates[ownerID] = gate
	}
	gate.refs++
	r.ownerMu.Unlock()

	releaseRef := func() {
		r.ownerMu.Lock()
		gate.refs--
		if gate.refs == 0 && r.ownerGates[ownerID] == gate {
			delete(r.ownerGates, ownerID)
		}
		r.ownerMu.Unlock()
	}

	select {
	case gate.ch <- struct{}{}:
		return func() {
			<-gate.ch
			releaseRef()
		}, true
	case <-ctx.Done():
		releaseRef()
		return nil, false
	}
}

func (r *Runner) nudge() {
	select {
	case r.wakeCh <- struct{}{}:
	default:
	}
}

func (r *Runner) sleepOrWake(ctx context.Context, d time.Duration) bool {
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-r.wakeCh:
		return true
	case <-timer.C:
		return true
	}
}

func (r *Runner) handleJob(parentCtx context.Context, job chatapi.ClaimJob) {
	secrets := collectJobSecrets(r.cfg.ServiceToken, job)
	turnCtx, cancelTurn := context.WithCancelCause(parentCtx)
	defer cancelTurn(nil)

	renewCtx, stopRenew := context.WithCancel(turnCtx)
	var renewWG sync.WaitGroup
	renewWG.Go(func() {
		r.runLeaseRenewer(renewCtx, job.Lease, func(cause error) {
			cancelTurn(cause)
		})
	})
	stopRenewer := func() {
		stopRenew()
		renewWG.Wait()
	}
	defer stopRenewer()

	onLeaseLost := func(err error) {
		r.logger.Info("lease lost during turn; cancelling execution",
			"owner_id", job.Lease.OwnerID,
			"input_id", job.Lease.InputID,
			"err", models.RedactSecrets(err.Error(), secrets...))
		cancelTurn(errLeaseLost)
	}

	// 1. Filter out recalled messages; if all input messages were recalled, finish cleanly with no reply.
	activeMsgs := make([]chatapi.InternalMessageView, 0, len(job.Input.Messages))
	for _, m := range job.Input.Messages {
		if !m.IsRecalled() {
			activeMsgs = append(activeMsgs, m)
		}
	}
	if len(job.Input.Messages) > 0 && len(activeMsgs) == 0 {
		stopRenewer()
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		finResp, err := r.commitFinishWithRecovery(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FinishReq{
			BaseHistoryVersion: job.Lease.HistoryVersion,
			HistoryAppend:      []chatapi.HistoryRecordIn{},
			Reply:              nil,
		})
		if err != nil {
			r.sessions.Evict(job.Lease.OwnerID)
			r.logger.Warn("finish recalled input failed",
				"input_id", job.Lease.InputID, "err", models.RedactSecrets(err.Error(), secrets...))
			return
		}
		r.sessions.Evict(job.Lease.OwnerID)
		r.logger.Info("skipped recalled input", "input_id", job.Lease.InputID, "history_version", finResp.HistoryVersion)
		return
	}

	// 2. Transcribe voice messages (distinguished strictly by duration_ms) before entering the primary LLM.
	sttUsage, sttFail, aborted := r.transcribeVoiceMessages(turnCtx, parentCtx, job, activeMsgs, onLeaseLost)
	if aborted {
		r.sessions.Evict(job.Lease.OwnerID)
		return
	}
	if sttFail != nil {
		stopRenewer()
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, *sttFail, secrets)
		return
	}

	// 3. Standalone image/file without caption, voice, or reply target: record context only (reply: null).
	if isStandaloneMaterialOnly(activeMsgs) {
		userText, _, err := buildTurnInput(turnCtx, r.client, job, activeMsgs, job.Models.Primary.Capabilities.Vision, onLeaseLost)
		if err != nil {
			if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
				return
			}
			stopRenewer()
			r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
				ErrorCode:    "input_prepare_failed",
				ErrorMessage: err.Error(),
				UserNotice:   new("处理发送的材料时发生错误，请稍后重试。"),
				Retryable:    true,
			}, secrets)
			return
		}
		if err := r.commitStandaloneContext(parentCtx, turnCtx, stopRenewer, job, userText); err != nil {
			r.logger.Warn("standalone context finish failed",
				"input_id", job.Lease.InputID, "err", models.RedactSecrets(err.Error(), secrets...))
		}
		return
	}

	// 4. Prepare turn input (with reply/chat_record/reference snapshots) and open or reuse owner SDK session.
	userText, imageRefs, err := buildTurnInput(turnCtx, r.client, job, activeMsgs, job.Models.Primary.Capabilities.Vision, onLeaseLost)
	if err != nil {
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		stopRenewer()
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
			ErrorCode:    "input_prepare_failed",
			ErrorMessage: err.Error(),
			UserNotice:   new("加载消息上下文失败，请稍后重试。"),
			Retryable:    true,
			Usage:        sttUsage,
		}, secrets)
		return
	}

	sess, err := r.sessions.GetOrOpen(turnCtx, job, r.client, r.factory, r.cfg, r.extraPlugins, r.logger)
	if err != nil {
		if chatapi.IsLeaseLostError(err) {
			onLeaseLost(err)
		}
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		stopRenewer()
		code, notice := classifyModelError(err)
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
			ErrorCode:    code,
			ErrorMessage: err.Error(),
			UserNotice:   new(notice),
			Retryable:    true,
			Usage:        sttUsage,
		}, secrets)
		return
	}

	// 5. Bind per-turn ephemeral image loader and authorized tool scope on ctx (never persisted in history).
	tm := media.NewTurnMedia(
		job.Models.Primary.Capabilities.Vision,
		userText,
		imageRefs,
		func(ctx context.Context, ref media.ImageRef) (media.LoadedImage, error) {
			dl, err := r.client.DownloadAttachment(ctx, job.Lease.InputID, job.Lease.Token, ref.AttachmentID, r.cfg.MaxImageBytes, true)
			if err != nil {
				if chatapi.IsLeaseLostError(err) {
					onLeaseLost(err)
				}
				return media.LoadedImage{}, err
			}
			mt := media.ResolveAttachmentMIME(cmp.Or(ref.MIMEType, dl.ContentType), dl.Data)
			if !media.IsRasterImageMIME(mt) {
				return media.LoadedImage{}, fmt.Errorf("unsupported image mime %s", mt)
			}
			return media.LoadedImage{
				AttachmentID: ref.AttachmentID,
				MessageID:    ref.MessageID,
				FileName:     cmp.Or(ref.FileName, dl.FileName),
				MIMEType:     mt,
				Data:         dl.Data,
			}, nil
		},
	)
	defer tm.Close()

	scope := &chattools.TurnScope{
		InputID:          job.Lease.InputID,
		LeaseToken:       job.Lease.Token,
		DMID:             job.Agent.DMID,
		MaxImageBytes:    r.cfg.MaxImageBytes,
		MaxTextFileBytes: r.cfg.MaxTextFileBytes,
		OnLeaseLost:      onLeaseLost,
	}

	execCtx := media.WithTurnMedia(chattools.WithTurnScope(turnCtx, scope), tm)
	sess.store.BeginTurn()

	res, runErr := sess.session.SendMessage(execCtx, ai.UserText(userText), agent.WithOnEvent(func(ev agent.Event) {
		if ev.Type == agent.EventCompacted && ev.Compact != nil {
			r.logger.Info("session compacted",
				"owner_id", job.Lease.OwnerID,
				"input_id", job.Lease.InputID,
				"before_msgs", ev.Compact.BeforeMessages,
				"after_msgs", ev.Compact.AfterMessages,
				"compacted_through_seq", ev.Compact.CompactedThroughSeq)
		}
	}))

	// Collect all usage records (STT + agent + compaction) even if the turn failed partway.
	allUsage := collectUsageRecords(sttUsage, res, job.Models)

	if runErr != nil {
		sess.store.DiscardTurn()
		if chatapi.IsLeaseLostError(runErr) {
			onLeaseLost(runErr)
		}
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		stopRenewer()
		code, notice := classifyModelError(runErr)
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
			ErrorCode:    code,
			ErrorMessage: runErr.Error(),
			UserNotice:   new(notice),
			Retryable:    true,
			Usage:        allUsage,
		}, secrets)
		return
	}

	replyText := strings.TrimSpace(res.Output)
	if replyText == "" {
		sess.store.DiscardTurn()
		r.sessions.Evict(job.Lease.OwnerID)
		if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
			return
		}
		stopRenewer()
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
			ErrorCode:    "empty_model_response",
			ErrorMessage: "model returned empty output",
			UserNotice:   new("模型未返回有效回复，请稍后重试或切换其他模型。"),
			Retryable:    true,
			Usage:        allUsage,
		}, secrets)
		return
	}
	replyText = truncateReply(replyText, maxReplyRunes)

	historyAppend, checkpoint, err := sess.store.StagedDelta()
	if err != nil {
		sess.store.DiscardTurn()
		r.sessions.Evict(job.Lease.OwnerID)
		stopRenewer()
		r.commitFailWithRetry(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FailReq{
			ErrorCode:    "history_encode_failed",
			ErrorMessage: err.Error(),
			UserNotice:   new("保存对话历史失败，请稍后重试。"),
			Retryable:    true,
			Usage:        allUsage,
		}, secrets)
		return
	}

	// Stop lease renewer before /finish so a renew tick cannot race with a committed /finish.
	stopRenewer()
	if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
		sess.store.DiscardTurn()
		r.sessions.Evict(job.Lease.OwnerID)
		return
	}

	finishReq := chatapi.FinishReq{
		BaseHistoryVersion: job.Lease.HistoryVersion,
		HistoryAppend:      historyAppend,
		Checkpoint:         checkpoint,
		Usage:              allUsage,
		Reply: &chatapi.FinishReplyIn{
			Content:   replyText,
			ReplyToID: selectReplyToID(job, activeMsgs),
		},
	}

	finResp, err := r.commitFinishWithRecovery(parentCtx, job.Lease.InputID, job.Lease.Token, finishReq)
	if err != nil {
		sess.store.DiscardTurn()
		r.sessions.Evict(job.Lease.OwnerID)
		r.logger.Warn("finish commit failed; discarded staged history and evicted session cache",
			"owner_id", job.Lease.OwnerID,
			"input_id", job.Lease.InputID,
			"err", models.RedactSecrets(err.Error(), secrets...))
		return
	}

	r.sessions.UpdateCommitted(job.Lease.OwnerID, sess, finResp.HistoryVersion, finResp.LastHistorySeq, finResp.CompactedThroughSeq)
	r.logger.Info("input turn finished",
		"owner_id", job.Lease.OwnerID,
		"input_id", job.Lease.InputID,
		"history_version", finResp.HistoryVersion,
		"last_history_seq", finResp.LastHistorySeq,
		"appended", len(finResp.AppendedSeqs))
}

func (r *Runner) commitStandaloneContext(
	parentCtx, turnCtx context.Context,
	stopRenewer func(),
	job chatapi.ClaimJob,
	userText string,
) error {
	userRaw, err := history.EncodeMessage(ai.UserText(userText))
	if err != nil {
		return err
	}
	ackRaw, err := history.EncodeMessage(ai.AssistantParts(ai.TextPart{Text: standaloneContextAck}))
	if err != nil {
		return err
	}
	now := time.Now().UTC()
	seq1 := job.Agent.LastHistorySeq + 1
	seq2 := job.Agent.LastHistorySeq + 2

	stopRenewer()
	if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
		return nil
	}

	finResp, err := r.commitFinishWithRecovery(parentCtx, job.Lease.InputID, job.Lease.Token, chatapi.FinishReq{
		BaseHistoryVersion: job.Lease.HistoryVersion,
		HistoryAppend: []chatapi.HistoryRecordIn{
			{Seq: &seq1, Timestamp: &now, Message: userRaw},
			{Seq: &seq2, Timestamp: &now, Message: ackRaw},
		},
		Reply: nil,
	})
	if err != nil {
		r.sessions.Evict(job.Lease.OwnerID)
		return err
	}
	// Evict any cached session so the next turn reloads cleanly with the recorded material context.
	r.sessions.Evict(job.Lease.OwnerID)
	r.logger.Info("recorded standalone attachment context",
		"owner_id", job.Lease.OwnerID,
		"input_id", job.Lease.InputID,
		"history_version", finResp.HistoryVersion)
	return nil
}

func (r *Runner) transcribeVoiceMessages(
	turnCtx, parentCtx context.Context,
	job chatapi.ClaimJob,
	activeMsgs []chatapi.InternalMessageView,
	onLeaseLost func(error),
) ([]chatapi.UsageRecordIn, *chatapi.FailReq, bool) {
	var (
		usage    []chatapi.UsageRecordIn
		sttModel ai.STTModel
	)

	for i := range activeMsgs {
		msg := &activeMsgs[i]
		if !msg.Attachment.IsVoice() {
			continue
		}
		if msg.Transcript != nil && strings.TrimSpace(*msg.Transcript) != "" {
			continue
		}
		if job.Models.STT == nil {
			code := cmp.Or(job.Models.STTError, "stt_not_configured")
			return usage, &chatapi.FailReq{
				ErrorCode:    truncateRunesSimple(code, maxErrorCodeRunes),
				ErrorMessage: "voice transcription model is not configured or unavailable",
				UserNotice:   new("当前未配置可用的语音转写模型，请在个人 Agent 设置中选择语音转写模型，或直接发送文字重试。"),
				Retryable:    true,
				Usage:        usage,
			}, false
		}
		if sttModel == nil {
			built, err := r.factory.BuildSTT(turnCtx, *job.Models.STT)
			if err != nil {
				return usage, &chatapi.FailReq{
					ErrorCode:    "stt_init_failed",
					ErrorMessage: err.Error(),
					UserNotice:   new("语音转写模型初始化失败，请稍后重试或切换语音转写模型。"),
					Retryable:    true,
					Usage:        usage,
				}, false
			}
			sttModel = built
		}

		dl, err := r.client.DownloadAttachment(turnCtx, job.Lease.InputID, job.Lease.Token, msg.Attachment.ID, r.cfg.MaxAudioBytes, true)
		if err != nil {
			if chatapi.IsLeaseLostError(err) {
				onLeaseLost(err)
			}
			if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
				return usage, nil, true
			}
			return usage, &chatapi.FailReq{
				ErrorCode:    "voice_download_failed",
				ErrorMessage: err.Error(),
				UserNotice:   new("读取语音附件失败，请重新发送语音或改发文字重试。"),
				Retryable:    true,
				Usage:        usage,
			}, false
		}

		mimeType := cmp.Or(media.NormalizeMIME(msg.Attachment.MIME), media.NormalizeMIME(dl.ContentType), "audio/webm")
		sttResp, err := sttModel.Transcribe(turnCtx, &ai.TranscribeRequest{
			Audio:    dl.Data,
			MIMEType: mimeType,
			Filename: cmp.Or(msg.Attachment.FileName, dl.FileName),
		})
		if err != nil {
			if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
				return usage, nil, true
			}
			return usage, &chatapi.FailReq{
				ErrorCode:    "stt_failed",
				ErrorMessage: err.Error(),
				UserNotice:   new("语音转写失败，请重新发送语音、补充文字或稍后重试。"),
				Retryable:    true,
				Usage:        usage,
			}, false
		}

		now := time.Now().UTC()
		sttCfg := *job.Models.STT
		respModel := ""
		if sttResp != nil {
			respModel = strings.TrimSpace(sttResp.Model)
			u := sttResp.Usage
			total := u.TotalTokens
			if total <= 0 {
				total = u.InputTokens + u.OutputTokens
			}
			usage = append(usage, chatapi.UsageRecordIn{
				Source:           "stt",
				ProviderID:       sttCfg.ProviderID,
				ModelID:          sttCfg.ID,
				ProviderModel:    truncateRunesSimple(cmp.Or(respModel, sttCfg.ModelID), 160),
				Step:             0,
				InputTokens:      max(u.InputTokens, 0),
				OutputTokens:     max(u.OutputTokens, 0),
				CachedTokens:     max(u.CachedTokens, 0),
				CacheWriteTokens: max(u.CacheWriteTokens, 0),
				ReasoningTokens:  max(u.ReasoningTokens, 0),
				TotalTokens:      max(total, 0),
				Timestamp:        &now,
			})
		}

		text := ""
		lang := ""
		if sttResp != nil {
			text = strings.TrimSpace(sttResp.Text)
			lang = strings.TrimSpace(sttResp.Language)
		}
		if text == "" {
			return usage, &chatapi.FailReq{
				ErrorCode:    "stt_empty_transcript",
				ErrorMessage: "stt returned empty transcript",
				UserNotice:   new("未能识别出有效语音内容，请重新发送语音或补充文字后重试。"),
				Retryable:    true,
				Usage:        usage,
			}, false
		}

		_, err = r.client.SaveTranscript(turnCtx, job.Lease.InputID, job.Lease.Token, msg.ID, chatapi.SaveTranscriptReq{
			Transcript:    text,
			Language:      lang,
			ModelID:       sttCfg.ID,
			ProviderModel: truncateRunesSimple(cmp.Or(respModel, sttCfg.ModelID), 160),
		})
		if err != nil {
			if chatapi.IsLeaseLostError(err) {
				onLeaseLost(err)
			}
			if r.checkAborted(parentCtx, turnCtx, job.Lease.OwnerID) {
				return usage, nil, true
			}
			return usage, &chatapi.FailReq{
				ErrorCode:    "save_transcript_failed",
				ErrorMessage: err.Error(),
				UserNotice:   new("保存语音转写结果失败，请稍后重试。"),
				Retryable:    true,
				Usage:        usage,
			}, false
		}
		msg.Transcript = new(text)
	}

	return usage, nil, false
}

func (r *Runner) runLeaseRenewer(ctx context.Context, lease chatapi.LeaseView, onLost func(error)) {
	claimNow := time.Now()
	ttl := lease.ExpiresAt.Sub(lease.ClaimedAt)
	if ttl <= 0 {
		ttl = r.cfg.LeaseTTL
	}
	hasServerClock := !lease.ClaimedAt.IsZero()
	var serverOffset time.Duration
	if hasServerClock {
		serverOffset = lease.ClaimedAt.Sub(claimNow)
	}
	localDeadline := claimNow.Add(ttl)
	interval := min(max(ttl/3, minRenewInterval), maxRenewInterval)
	leaseSecs := uint64(max(int64(r.cfg.LeaseTTL/time.Second), 1))

	timer := time.NewTimer(interval)
	defer timer.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
		}

		remaining := time.Until(localDeadline)
		if remaining <= 0 {
			onLost(errLeaseLost)
			return
		}
		callDeadline := localDeadline
		if httpDeadline := time.Now().Add(r.cfg.HTTPTimeout); httpDeadline.Before(callDeadline) {
			callDeadline = httpDeadline
		}
		callCtx, cancelCall := context.WithDeadline(ctx, callDeadline)
		resp, err := r.client.Renew(callCtx, lease.InputID, lease.Token, leaseSecs)
		cancelCall()
		if ctx.Err() != nil {
			return
		}

		if err == nil {
			if resp.ExpiresAt.IsZero() {
				onLost(errLeaseLost)
				return
			}
			nextDeadline := resp.ExpiresAt
			if hasServerClock {
				nextDeadline = resp.ExpiresAt.Add(-serverOffset)
			}
			nextTTL := time.Until(nextDeadline)
			if nextTTL <= 0 {
				onLost(errLeaseLost)
				return
			}
			localDeadline = nextDeadline
			interval = min(max(nextTTL/3, minRenewInterval), maxRenewInterval)
			timer.Reset(interval)
			continue
		}

		if chatapi.IsLeaseLostError(err) || chatapi.IsNotFoundError(err) {
			onLost(errLeaseLost)
			return
		}
		remaining = time.Until(localDeadline)
		if remaining <= 0 {
			onLost(errLeaseLost)
			return
		}
		retryIn := min(max(interval/2, minRenewInterval), 500*time.Millisecond, remaining)
		timer.Reset(retryIn)
	}
}

func (r *Runner) checkAborted(parentCtx, turnCtx context.Context, ownerID string) bool {
	if errors.Is(context.Cause(turnCtx), errLeaseLost) {
		r.sessions.Evict(ownerID)
		return true
	}
	return parentCtx.Err() != nil
}

// commitFinishWithRecovery commits /finish with bounded idempotent retries on transient
// errors and falls back to GET /inputs/{id} if the response was dropped after commit.
func (r *Runner) commitFinishWithRecovery(
	parentCtx context.Context,
	inputID, leaseToken string,
	req chatapi.FinishReq,
) (chatapi.FinishResp, error) {
	var lastErr error
	for attempt := range maxCommitAttempts {
		if parentCtx.Err() != nil {
			return chatapi.FinishResp{}, parentCtx.Err()
		}
		callCtx, cancel := context.WithTimeout(parentCtx, r.cfg.HTTPTimeout)
		resp, err := r.client.Finish(callCtx, inputID, leaseToken, req)
		cancel()
		if err == nil {
			return resp, nil
		}
		lastErr = err

		// Do not retry non-transient 4xx or lease conflicts.
		if apiErr, ok := errors.AsType[*chatapi.APIError](err); ok && !apiErr.IsTransient() {
			return chatapi.FinishResp{}, err
		}

		if attempt+1 < maxCommitAttempts {
			if !sleepCtx(parentCtx, r.cfg.InternalRetryDelay*time.Duration(attempt+1)) {
				return chatapi.FinishResp{}, parentCtx.Err()
			}
		}
	}

	// Fallback: response may have been lost after Rust committed the transaction.
	statusCtx, cancel := context.WithTimeout(parentCtx, r.cfg.HTTPTimeout)
	defer cancel()
	status, err := r.client.GetInputStatus(statusCtx, inputID)
	if err == nil && status.Status == "done" && len(status.Result) > 0 {
		var recovered chatapi.FinishResp
		if json.Unmarshal(status.Result, &recovered) == nil &&
			recovered.InputID == inputID &&
			recovered.Status == "done" &&
			recovered.HistoryVersion == req.BaseHistoryVersion+1 {
			return recovered, nil
		}
	}
	return chatapi.FinishResp{}, lastErr
}

func (r *Runner) commitFailWithRetry(
	parentCtx context.Context,
	inputID, leaseToken string,
	req chatapi.FailReq,
	secrets []string,
) {
	req.ErrorCode = truncateRunesSimple(cmp.Or(req.ErrorCode, "agent_error"), maxErrorCodeRunes)
	req.ErrorMessage = truncateRunesSimple(models.RedactSecrets(req.ErrorMessage, secrets...), maxErrorMessageRunes)
	if req.UserNotice != nil {
		cleaned := truncateReply(models.RedactSecrets(*req.UserNotice, secrets...), maxReplyRunes)
		req.UserNotice = &cleaned
	}
	for attempt := range maxCommitAttempts {
		if parentCtx.Err() != nil {
			return
		}
		callCtx, cancel := context.WithTimeout(parentCtx, r.cfg.HTTPTimeout)
		_, err := r.client.Fail(callCtx, inputID, leaseToken, req)
		cancel()
		if err == nil {
			return
		}
		if apiErr, ok := errors.AsType[*chatapi.APIError](err); ok && !apiErr.IsTransient() {
			return
		}
		if attempt+1 < maxCommitAttempts {
			if !sleepCtx(parentCtx, r.cfg.InternalRetryDelay*time.Duration(attempt+1)) {
				return
			}
		}
	}
}

func selectReplyToID(job chatapi.ClaimJob, activeMsgs []chatapi.InternalMessageView) *string {
	if job.Input.MessageID == nil || strings.TrimSpace(*job.Input.MessageID) == "" {
		return nil
	}
	target := strings.TrimSpace(*job.Input.MessageID)
	for _, m := range activeMsgs {
		if m.ID == target && m.ConversationID == job.Agent.DMID {
			return new(target)
		}
	}
	return nil
}

func collectUsageRecords(sttUsage []chatapi.UsageRecordIn, res *agent.RunResult, m chatapi.ClaimModelsView) []chatapi.UsageRecordIn {
	out := make([]chatapi.UsageRecordIn, 0, len(sttUsage)+4)
	out = append(out, sttUsage...)
	if res != nil {
		for _, rec := range res.UsageSummary.Records {
			if len(out) >= maxUsageRecordsLimit {
				break
			}
			source := "agent"
			cfg := m.Primary
			if rec.Source == agent.UsageSourceCompaction {
				source = "compaction"
				if m.Summary != nil {
					cfg = *m.Summary
				}
			}
			ts := rec.Timestamp.UTC()
			if ts.IsZero() {
				ts = time.Now().UTC()
			}
			total := rec.Usage.TotalTokens
			if total <= 0 {
				total = rec.Usage.InputTokens + rec.Usage.OutputTokens
			}
			out = append(out, chatapi.UsageRecordIn{
				Source:           source,
				ProviderID:       cfg.ProviderID,
				ModelID:          cfg.ID,
				ProviderModel:    truncateRunesSimple(cmp.Or(strings.TrimSpace(rec.Model), cfg.ModelID), 160),
				Step:             max(rec.Step, 0),
				InputTokens:      max(rec.Usage.InputTokens, 0),
				OutputTokens:     max(rec.Usage.OutputTokens, 0),
				CachedTokens:     max(rec.Usage.CachedTokens, 0),
				CacheWriteTokens: max(rec.Usage.CacheWriteTokens, 0),
				ReasoningTokens:  max(rec.Usage.ReasoningTokens, 0),
				TotalTokens:      max(total, 0),
				Timestamp:        &ts,
			})
		}
	}
	if len(out) > maxUsageRecordsLimit {
		out = out[:maxUsageRecordsLimit]
	}
	return out
}

func classifyModelError(err error) (code, notice string) {
	if errors.Is(err, agent.ErrMaxStepsReached) {
		return "max_steps_reached", "本轮工具调用次数已达上限，请补充说明或重试。"
	}
	if pe, ok := errors.AsType[*ai.ProviderError](err); ok && pe != nil {
		switch pe.Kind {
		case ai.ErrKindAuth:
			return "model_auth_failed", "当前模型鉴权失败，请联系管理员检查配置或切换其他模型后重试。"
		case ai.ErrKindRateLimit:
			return "model_rate_limited", "当前模型请求限流，请稍后重试或切换其他模型。"
		case ai.ErrKindInvalidInput:
			return "model_invalid_request", "当前模型请求参数不被支持，请重试或切换其他模型。"
		case ai.ErrKindServer:
			return "model_upstream_error", "模型服务暂时不可用，请稍后重试或切换其他模型。"
		}
	}
	return "model_call_failed", "模型调用失败，请稍后重试或切换其他模型。"
}

func collectJobSecrets(serviceToken string, job chatapi.ClaimJob) []string {
	secrets := []string{serviceToken, job.Lease.Token, job.Models.Primary.APIKey}
	if job.Models.Summary != nil {
		secrets = append(secrets, job.Models.Summary.APIKey)
	}
	if job.Models.STT != nil {
		secrets = append(secrets, job.Models.STT.APIKey)
	}
	return secrets
}

func sleepCtx(ctx context.Context, d time.Duration) bool {
	if d <= 0 {
		return ctx.Err() == nil
	}
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}
