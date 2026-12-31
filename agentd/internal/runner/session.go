package runner

import (
	"context"
	"fmt"
	"log/slog"
	"sync"

	"github.com/xie-fan/agent/agent"
	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/compaction"
	historyplugin "github.com/xie-fan/agent/plugins/history"
	"github.com/xie-fan/agent/task"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/config"
	"github.com/xie-fan/chat/agentd/internal/history"
	"github.com/xie-fan/chat/agentd/internal/media"
	"github.com/xie-fan/chat/agentd/internal/models"
	"github.com/xie-fan/chat/agentd/internal/tasks"
	chattools "github.com/xie-fan/chat/agentd/internal/tools"
)

type sessionFingerprint struct {
	serverInstanceID      string
	restoreEpoch          int64
	historyVersion        int64
	lastHistorySeq        int64
	compactedThroughSeq   int64
	displayName           string
	persona               string
	defaultHarness        string
	primaryModelFP        string
	summaryModelFP        string
	summaryFollowsPrimary bool
}

type ownerSession struct {
	fp        sessionFingerprint
	store     *history.Store
	agent     *agent.Agent
	session   *agent.Session
	compactor *compaction.AsyncSummary
}

func (s *ownerSession) Close() {
	if s == nil {
		return
	}
	if s.session != nil {
		_ = s.session.Close()
	}
	if s.agent != nil {
		_ = s.agent.Close()
	}
	if s.compactor != nil {
		s.compactor.Close()
	}
}

type sessionCache struct {
	mu       sync.Mutex
	sessions map[string]*ownerSession
}

func newSessionCache() *sessionCache {
	return &sessionCache{sessions: make(map[string]*ownerSession)}
}

func fingerprintForJob(job chatapi.ClaimJob) sessionFingerprint {
	return sessionFingerprint{
		serverInstanceID:      job.Lease.ServerInstanceID,
		restoreEpoch:          job.Lease.RestoreEpoch,
		historyVersion:        job.Lease.HistoryVersion,
		lastHistorySeq:        job.Agent.LastHistorySeq,
		compactedThroughSeq:   job.Agent.CompactedThroughSeq,
		displayName:           job.Agent.DisplayName,
		persona:               job.Agent.Persona,
		defaultHarness:        job.Agent.DefaultHarness,
		primaryModelFP:        models.ConfigFingerprint(&job.Models.Primary),
		summaryModelFP:        models.ConfigFingerprint(job.Models.Summary),
		summaryFollowsPrimary: job.Models.SummaryFollowsPrimary,
	}
}

// GetOrOpen reuses the cached session for owner_id only when server instance, restore epoch,
// committed history version/seq/checkpoint, persona/name, and resolved models all match.
// Otherwise it closes the old runtime, loads full context from Rust, and opens a fresh session.
func (c *sessionCache) GetOrOpen(
	ctx context.Context,
	job chatapi.ClaimJob,
	client *chatapi.Client,
	taskMgr *task.Manager,
	factory *models.Factory,
	cfg config.Config,
	extraPlugins []agent.Plugin,
	logger *slog.Logger,
) (*ownerSession, error) {
	ownerID := job.Lease.OwnerID
	want := fingerprintForJob(job)

	c.mu.Lock()
	existing := c.sessions[ownerID]
	if existing != nil && existing.fp == want {
		c.mu.Unlock()
		return existing, nil
	}
	if existing != nil {
		delete(c.sessions, ownerID)
	}
	c.mu.Unlock()

	if existing != nil {
		existing.Close()
	}

	ctxResp, err := client.LoadFullContext(ctx, job.Lease.InputID, job.Lease.Token)
	if err != nil {
		return nil, err
	}
	store, err := history.NewFromContext(ctxResp)
	if err != nil {
		return nil, err
	}

	primaryLLM, thinking, err := factory.BuildLLM(ctx, job.Models.Primary)
	if err != nil {
		return nil, fmt.Errorf("build primary model: %w", err)
	}
	wrappedPrimary := media.WrapModel(primaryLLM)

	sessionSecrets := []string{job.Models.Primary.APIKey}
	if job.Models.Summary != nil {
		sessionSecrets = append(sessionSecrets, job.Models.Summary.APIKey)
	}
	sdkLog := sdkLoggerAdapter{logger: logger, secrets: sessionSecrets}

	var compactor *compaction.AsyncSummary
	if job.Models.Summary != nil {
		summaryLLM := primaryLLM
		if !job.Models.SummaryFollowsPrimary || job.Models.Summary.ID != job.Models.Primary.ID {
			summaryLLM, _, err = factory.BuildLLM(ctx, *job.Models.Summary)
			if err != nil {
				logger.Warn("summary model init failed; continuing without compaction",
					"owner_id", ownerID, "summary_model_id", job.Models.Summary.ID,
					"err", models.RedactSecrets(err.Error(), sessionSecrets...))
				summaryLLM = nil
			}
		}
		if summaryLLM != nil {
			compactor, err = buildCompactor(summaryLLM, job.Models.Primary, cfg, sdkLog)
			if err != nil {
				logger.Warn("compactor init failed; continuing without compaction",
					"owner_id", ownerID, "err", models.RedactSecrets(err.Error(), sessionSecrets...))
				compactor = nil
			}
		}
	}

	plugins := buildPlugins(client, taskMgr, compactor, job.Models.Primary.Capabilities.Tools, extraPlugins)
	ag, err := agent.New(agent.Config{
		Model:        wrappedPrimary,
		Plugins:      plugins,
		SystemPrompt: buildSystemPrompt(job.Agent, job.Models.Primary),
		Logger:       sdkLog,
		MaxSteps:     cfg.MaxSteps,
		MaxTokens:    job.Models.Primary.MaxOutputTokens,
		Thinking:     thinking,
		Stream:       job.Models.Primary.Capabilities.Streaming,
	})
	if err != nil {
		if compactor != nil {
			compactor.Close()
		}
		return nil, fmt.Errorf("create sdk agent: %w", err)
	}

	sess, err := ag.OpenSession(ctx, store)
	if err != nil {
		_ = ag.Close()
		if compactor != nil {
			compactor.Close()
		}
		return nil, fmt.Errorf("open sdk session: %w", err)
	}

	want.historyVersion = store.HistoryVersion()
	want.lastHistorySeq = int64(store.LastSeq())
	want.compactedThroughSeq = store.CompactedThroughSeq()

	created := &ownerSession{
		fp:        want,
		store:     store,
		agent:     ag,
		session:   sess,
		compactor: compactor,
	}

	c.mu.Lock()
	if prev := c.sessions[ownerID]; prev != nil {
		delete(c.sessions, ownerID)
		c.mu.Unlock()
		prev.Close()
		c.mu.Lock()
	}
	c.sessions[ownerID] = created
	c.mu.Unlock()
	return created, nil
}

func (c *sessionCache) UpdateCommitted(ownerID string, sess *ownerSession, newVersion, newLastSeq, newCompactedThrough int64) {
	if sess == nil {
		return
	}
	sess.store.CommitTurn(newVersion, newLastSeq)
	c.mu.Lock()
	if c.sessions[ownerID] == sess {
		sess.fp.historyVersion = newVersion
		sess.fp.lastHistorySeq = newLastSeq
		sess.fp.compactedThroughSeq = newCompactedThrough
	}
	c.mu.Unlock()
}

func (c *sessionCache) Evict(ownerID string) {
	c.mu.Lock()
	existing := c.sessions[ownerID]
	delete(c.sessions, ownerID)
	c.mu.Unlock()
	if existing != nil {
		existing.Close()
	}
}

func (c *sessionCache) CloseAll() {
	c.mu.Lock()
	all := make([]*ownerSession, 0, len(c.sessions))
	for _, s := range c.sessions {
		all = append(all, s)
	}
	clear(c.sessions)
	c.mu.Unlock()
	for _, s := range all {
		s.Close()
	}
}

func buildPlugins(client *chatapi.Client, taskMgr *task.Manager, compactor *compaction.AsyncSummary, allowTools bool, extra []agent.Plugin) []agent.Plugin {
	if !allowTools {
		if compactor == nil {
			return nil
		}
		return []agent.Plugin{agent.HooksPlugin("compaction", agent.CompactionHooks(compactor))}
	}
	var c agent.Compactor
	if compactor != nil {
		c = compactor
	}
	plugins := make([]agent.Plugin, 0, 3+len(extra))
	plugins = append(plugins,
		historyplugin.New(c),
		chattools.NewChatPlugin(client),
		tasks.NewTaskPlugin(client, taskMgr),
	)
	plugins = append(plugins, extra...)
	return plugins
}

func buildCompactor(summaryModel ai.Model, primary chatapi.ResolvedModelConfig, cfg config.Config, logger agent.Logger) (*compaction.AsyncSummary, error) {
	if summaryModel == nil {
		return nil, nil
	}

	soft := cfg.CompactSoftTokens
	hard := cfg.CompactHardTokens
	keepTokens := cfg.CompactKeepTokens
	keepGroups := cfg.CompactKeepGroups

	if soft == 0 && hard == 0 && primary.ContextLimit > 0 {
		ctxLimit := primary.ContextLimit
		outReserve := min(max(primary.MaxOutputTokens, 2048), ctxLimit/4)
		usable := max(ctxLimit-outReserve, 512)
		soft = max(int(float64(usable)*0.65), 256)
		hard = max(int(float64(usable)*0.85), soft)
		if keepTokens == 0 {
			keepTokens = max(int(float64(soft)*0.30), 64)
		}
	}

	return compaction.NewAsyncSummary(compaction.AsyncSummaryConfig{
		Model:            summaryModel,
		SoftLimitTokens:  soft,
		HardLimitTokens:  hard,
		KeepRecentTokens: keepTokens,
		KeepRecentGroups: keepGroups,
		Logger:           logger,
	})
}

// sdkLoggerAdapter bridges *slog.Logger to agent.Logger while redacting provider secrets.
type sdkLoggerAdapter struct {
	logger  *slog.Logger
	secrets []string
}

func (a sdkLoggerAdapter) sanitize(args []any) []any {
	if len(a.secrets) == 0 || len(args) == 0 {
		return args
	}
	out := make([]any, len(args))
	for i, v := range args {
		switch tv := v.(type) {
		case string:
			out[i] = models.RedactSecrets(tv, a.secrets...)
		case error:
			out[i] = models.RedactSecrets(tv.Error(), a.secrets...)
		default:
			out[i] = v
		}
	}
	return out
}

func (a sdkLoggerAdapter) Debug(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Debug(models.RedactSecrets(msg, a.secrets...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Info(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Info(models.RedactSecrets(msg, a.secrets...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Warn(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Warn(models.RedactSecrets(msg, a.secrets...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Error(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Error(models.RedactSecrets(msg, a.secrets...), a.sanitize(args)...)
	}
}
