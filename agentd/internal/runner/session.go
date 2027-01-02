package runner

import (
	"container/list"
	"context"
	"fmt"
	"log/slog"
	"slices"
	"sync"
	"sync/atomic"
	"time"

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

const (
	defaultMaxCachedSessions = 64
	defaultSessionIdleTTL    = 30 * time.Minute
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
	ownerID       string
	fp            sessionFingerprint
	store         *history.Store
	agent         *agent.Agent
	session       *agent.Session
	compactor     *compaction.AsyncSummary
	secrets       *secretStore
	inUse         int
	lastUsed      time.Time
	lruElem       *list.Element
	deferredClose bool
	closeOnce     sync.Once
}

func (s *ownerSession) SetExtraSecrets(secrets []string) {
	if s == nil || s.secrets == nil {
		return
	}
	s.secrets.Set(secrets)
}

func (s *ownerSession) Close() {
	if s == nil {
		return
	}
	s.closeOnce.Do(func() {
		if s.session != nil {
			_ = s.session.Close()
		}
		if s.agent != nil {
			_ = s.agent.Close()
		}
		if s.compactor != nil {
			s.compactor.Close()
		}
	})
}

type sessionCache struct {
	mu          sync.Mutex
	sessions    map[string]*ownerSession
	lru         *list.List
	maxSessions int
	idleTTL     time.Duration
	now         func() time.Time
}

func newSessionCache() *sessionCache {
	return newSessionCacheWithOptions(defaultMaxCachedSessions, defaultSessionIdleTTL)
}

func newSessionCacheWithOptions(maxSessions int, idleTTL time.Duration) *sessionCache {
	if maxSessions <= 0 {
		maxSessions = defaultMaxCachedSessions
	}
	if idleTTL <= 0 {
		idleTTL = defaultSessionIdleTTL
	}
	return &sessionCache{
		sessions:    make(map[string]*ownerSession),
		lru:         list.New(),
		maxSessions: maxSessions,
		idleTTL:     idleTTL,
		now:         time.Now,
	}
}

func (c *sessionCache) nowTime() time.Time {
	if c != nil && c.now != nil {
		return c.now()
	}
	return time.Now()
}

func (c *sessionCache) sweepInterval() time.Duration {
	if c == nil || c.idleTTL <= 0 {
		return 0
	}
	return min(max(c.idleTTL/4, 10*time.Millisecond), time.Minute)
}

func (c *sessionCache) touchLRULocked(s *ownerSession) {
	if s != nil && s.lruElem != nil && c.lru != nil {
		c.lru.MoveToFront(s.lruElem)
	}
}

func (c *sessionCache) removeLocked(s *ownerSession) {
	if s == nil {
		return
	}
	if s.ownerID != "" && c.sessions[s.ownerID] == s {
		delete(c.sessions, s.ownerID)
	}
	if s.lruElem != nil && c.lru != nil {
		c.lru.Remove(s.lruElem)
		s.lruElem = nil
	}
}

func (c *sessionCache) collectExpiredLocked(now time.Time) []*ownerSession {
	if c.idleTTL <= 0 || len(c.sessions) == 0 {
		return nil
	}
	var expired []*ownerSession
	for _, s := range c.sessions {
		if s.inUse == 0 && !s.lastUsed.IsZero() && now.Sub(s.lastUsed) >= c.idleTTL {
			c.removeLocked(s)
			expired = append(expired, s)
		}
	}
	return expired
}

func (c *sessionCache) evictExcessIdleLocked() []*ownerSession {
	if c.maxSessions <= 0 || c.lru == nil {
		return nil
	}
	var evicted []*ownerSession
	for len(c.sessions) > c.maxSessions {
		var victim *ownerSession
		for el := c.lru.Back(); el != nil; el = el.Prev() {
			cand, ok := el.Value.(*ownerSession)
			if ok && cand != nil && cand.inUse == 0 {
				victim = cand
				break
			}
		}
		if victim == nil {
			break
		}
		c.removeLocked(victim)
		evicted = append(evicted, victim)
	}
	return evicted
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
	now := c.nowTime()

	c.mu.Lock()
	toClose := c.collectExpiredLocked(now)
	existing := c.sessions[ownerID]
	if existing != nil && existing.fp == want {
		existing.inUse++
		existing.lastUsed = now
		c.touchLRULocked(existing)
		existing.SetExtraSecrets(collectJobSecrets(cfg.ServiceToken, job))
		c.mu.Unlock()
		for _, s := range toClose {
			s.Close()
		}
		return existing, nil
	}
	if existing != nil {
		c.removeLocked(existing)
		if existing.inUse > 0 {
			existing.deferredClose = true
		} else {
			toClose = append(toClose, existing)
		}
	}
	c.mu.Unlock()

	for _, s := range toClose {
		s.Close()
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

	secretSt := newSecretStore(collectJobSecrets(cfg.ServiceToken, job))
	sdkLog := sdkLoggerAdapter{logger: logger, store: secretSt}

	var compactor *compaction.AsyncSummary
	if job.Models.Summary != nil {
		summaryLLM := primaryLLM
		if !job.Models.SummaryFollowsPrimary || job.Models.Summary.ID != job.Models.Primary.ID {
			summaryLLM, _, err = factory.BuildLLM(ctx, *job.Models.Summary)
			if err != nil {
				logger.Warn("summary model init failed; continuing without compaction",
					"owner_id", ownerID, "summary_model_id", job.Models.Summary.ID,
					"err", models.RedactSecrets(err.Error(), secretSt.Get()...))
				summaryLLM = nil
			}
		}
		if summaryLLM != nil {
			compactor, err = buildCompactor(summaryLLM, job.Models.Primary, cfg, sdkLog)
			if err != nil {
				logger.Warn("compactor init failed; continuing without compaction",
					"owner_id", ownerID, "err", models.RedactSecrets(err.Error(), secretSt.Get()...))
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
		ownerID:   ownerID,
		fp:        want,
		store:     store,
		agent:     ag,
		session:   sess,
		compactor: compactor,
		secrets:   secretSt,
		inUse:     1,
		lastUsed:  c.nowTime(),
	}

	var closeAfter []*ownerSession
	c.mu.Lock()
	if c.lru == nil {
		c.lru = list.New()
	}
	if prev := c.sessions[ownerID]; prev != nil {
		c.removeLocked(prev)
		if prev.inUse > 0 {
			prev.deferredClose = true
		} else {
			closeAfter = append(closeAfter, prev)
		}
	}
	c.sessions[ownerID] = created
	created.lruElem = c.lru.PushFront(created)
	closeAfter = append(closeAfter, c.evictExcessIdleLocked()...)
	c.mu.Unlock()

	for _, s := range closeAfter {
		s.Close()
	}
	return created, nil
}

func (c *sessionCache) Release(sess *ownerSession) {
	if c == nil || sess == nil {
		return
	}
	now := c.nowTime()
	var toClose []*ownerSession

	c.mu.Lock()
	if sess.inUse > 0 {
		sess.inUse--
	}
	sess.lastUsed = now
	c.touchLRULocked(sess)
	if sess.deferredClose && sess.inUse == 0 {
		toClose = append(toClose, sess)
	}
	toClose = append(toClose, c.evictExcessIdleLocked()...)
	c.mu.Unlock()

	for _, s := range toClose {
		s.Close()
	}
}

func (c *sessionCache) SweepExpired() int {
	if c == nil {
		return 0
	}
	now := c.nowTime()
	c.mu.Lock()
	expired := c.collectExpiredLocked(now)
	c.mu.Unlock()
	for _, s := range expired {
		s.Close()
	}
	return len(expired)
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
	var toClose *ownerSession
	c.mu.Lock()
	existing := c.sessions[ownerID]
	if existing != nil {
		delete(c.sessions, ownerID)
		c.removeLocked(existing)
		if existing.inUse > 0 {
			existing.deferredClose = true
		} else {
			toClose = existing
		}
	}
	c.mu.Unlock()
	if toClose != nil {
		toClose.Close()
	}
}

func (c *sessionCache) CloseAll() {
	c.mu.Lock()
	all := make([]*ownerSession, 0, len(c.sessions))
	for _, s := range c.sessions {
		s.lruElem = nil
		s.deferredClose = true
		all = append(all, s)
	}
	clear(c.sessions)
	if c.lru != nil {
		c.lru.Init()
	}
	c.mu.Unlock()
	for _, s := range all {
		s.Close()
	}
}

func (c *sessionCache) CloseAllWithTimeout(timeout time.Duration) bool {
	c.mu.Lock()
	all := make([]*ownerSession, 0, len(c.sessions))
	for _, s := range c.sessions {
		s.lruElem = nil
		s.deferredClose = true
		all = append(all, s)
	}
	clear(c.sessions)
	if c.lru != nil {
		c.lru.Init()
	}
	c.mu.Unlock()
	if len(all) == 0 {
		return true
	}

	var wg sync.WaitGroup
	for _, s := range all {
		wg.Go(s.Close)
	}
	done := make(chan struct{})
	go func() {
		wg.Wait()
		close(done)
	}()

	if timeout <= 0 {
		select {
		case <-done:
			return true
		default:
			return false
		}
	}

	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case <-done:
		return true
	case <-timer.C:
		return false
	}
}

func buildPlugins(client *chatapi.Client, taskMgr *task.Manager, compactor *compaction.AsyncSummary, allowTools bool, extra []agent.Plugin) []agent.Plugin {
	if !allowTools {
		capHint := len(extra)
		if compactor != nil {
			capHint++
		}
		if capHint == 0 {
			return nil
		}
		plugins := make([]agent.Plugin, 0, capHint)
		if compactor != nil {
			plugins = append(plugins, agent.HooksPlugin("compaction", agent.CompactionHooks(compactor)))
		}
		plugins = append(plugins, extra...)
		return plugins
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

type secretStore struct {
	secrets atomic.Pointer[[]string]
}

func newSecretStore(secrets []string) *secretStore {
	s := &secretStore{}
	s.Set(secrets)
	return s
}

func (s *secretStore) Set(secrets []string) {
	if s == nil {
		return
	}
	cloned := slices.Clone(secrets)
	s.secrets.Store(&cloned)
}

func (s *secretStore) Get() []string {
	if s == nil {
		return nil
	}
	p := s.secrets.Load()
	if p == nil {
		return nil
	}
	return *p
}

// sdkLoggerAdapter bridges *slog.Logger to agent.Logger while redacting provider secrets.
type sdkLoggerAdapter struct {
	logger *slog.Logger
	store  *secretStore
}

func (a sdkLoggerAdapter) sanitize(args []any) []any {
	secrets := a.store.Get()
	if len(secrets) == 0 || len(args) == 0 {
		return args
	}
	out := make([]any, len(args))
	for i, v := range args {
		switch tv := v.(type) {
		case string:
			out[i] = models.RedactSecrets(tv, secrets...)
		case error:
			out[i] = models.RedactSecrets(tv.Error(), secrets...)
		default:
			out[i] = v
		}
	}
	return out
}

func (a sdkLoggerAdapter) Debug(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Debug(models.RedactSecrets(msg, a.store.Get()...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Info(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Info(models.RedactSecrets(msg, a.store.Get()...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Warn(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Warn(models.RedactSecrets(msg, a.store.Get()...), a.sanitize(args)...)
	}
}
func (a sdkLoggerAdapter) Error(msg string, args ...any) {
	if a.logger != nil {
		a.logger.Error(models.RedactSecrets(msg, a.store.Get()...), a.sanitize(args)...)
	}
}
