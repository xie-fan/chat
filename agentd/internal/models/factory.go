package models

import (
	"cmp"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"regexp"
	"slices"
	"strings"
	"time"

	"github.com/xie-fan/agent/ai"
	"github.com/xie-fan/agent/ai/provider/gemini"
	"github.com/xie-fan/agent/ai/provider/openai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
)

const (
	defaultModelTimeout    = 90 * time.Second
	defaultRetryInitial    = 500 * time.Millisecond
	defaultRetryMax        = 8 * time.Second
	maxSameOriginRedirects = 3
	defaultMaxIdleConns    = 128
	defaultMaxIdlePerHost  = 32
	defaultIdleConnTimeout = 90 * time.Second
)

var (
	// ErrCrossOriginRedirect is returned when a model upstream tries to redirect to another origin.
	ErrCrossOriginRedirect = errors.New("models: cross-origin redirect rejected")

	urlUserinfoRegexp       = regexp.MustCompile(`([a-zA-Z][a-zA-Z0-9+.-]*://)([^\s/?#@"'<>]+)(@)`)
	urlSensitiveQueryRegexp = regexp.MustCompile(`(?i)([?&])(key|api_key|apikey|token|access_token|secret|auth|sig|signature|x-goog-api-key|x-api-key)=(?:\[REDACTED\]|[^\s&#"'\}\],\)]+)`)
	bearerTokenRegexp       = regexp.MustCompile(`(?i)\bBearer[ \t]+(?:\[REDACTED\]|[^\s"'\}\],\)]+)`)
)

// FactoryOptions tunes model client construction (timeout, retry policy, custom transport for tests).
type FactoryOptions struct {
	Timeout   time.Duration
	Retry     ai.RetryConfig
	Transport http.RoundTripper
}

// Factory builds SDK LLM and STT models from Rust's ResolvedModelConfig.
type Factory struct {
	timeout        time.Duration
	retry          ai.RetryConfig
	transport      http.RoundTripper
	ownedTransport *http.Transport
}

// NewFactory creates a model factory with safe defaults.
func NewFactory(opts FactoryOptions) *Factory {
	timeout := opts.Timeout
	if timeout <= 0 {
		timeout = defaultModelTimeout
	}
	retry := opts.Retry
	if retry.MaxAttempts == 0 {
		retry.MaxAttempts = 3
	}
	if retry.Backoff == nil {
		initial := cmp.Or(retry.InitialDelay, defaultRetryInitial)
		maxDelay := cmp.Or(retry.MaxDelay, defaultRetryMax)
		retry.InitialDelay = initial
		retry.MaxDelay = maxDelay
		retry.Backoff = ai.WithJitter(ai.ExponentialBackoff(initial, maxDelay, 2.0), 0.2)
	}
	transport := opts.Transport
	var ownedTransport *http.Transport
	if transport == nil {
		if dt, ok := http.DefaultTransport.(*http.Transport); ok && dt != nil {
			cloned := dt.Clone()
			cloned.MaxIdleConns = defaultMaxIdleConns
			cloned.MaxIdleConnsPerHost = defaultMaxIdlePerHost
			cloned.IdleConnTimeout = defaultIdleConnTimeout
			cloned.ResponseHeaderTimeout = timeout
			ownedTransport = cloned
		} else {
			ownedTransport = &http.Transport{
				MaxIdleConns:          defaultMaxIdleConns,
				MaxIdleConnsPerHost:   defaultMaxIdlePerHost,
				IdleConnTimeout:       defaultIdleConnTimeout,
				ResponseHeaderTimeout: timeout,
			}
		}
		transport = ownedTransport
	}
	return &Factory{
		timeout:        timeout,
		retry:          retry,
		transport:      transport,
		ownedTransport: ownedTransport,
	}
}

// Close closes idle connections on the shared HTTP transport owned by this Factory.
func (f *Factory) Close() {
	if f != nil && f.ownedTransport != nil {
		f.ownedTransport.CloseIdleConnections()
	}
}

// BuildLLM constructs an ai.Model (preserving ai.StreamingModel) and optional ThinkingConfig.
func (f *Factory) BuildLLM(ctx context.Context, cfg chatapi.ResolvedModelConfig) (ai.Model, *ai.ThinkingConfig, error) {
	if cfg.ModelKind != "" && cfg.ModelKind != chatapi.ModelKindLLM {
		return nil, nil, fmt.Errorf("models: expected llm model kind, got %q", cfg.ModelKind)
	}
	extra, err := parseExtraConfig(cfg.ExtraConfig)
	if err != nil {
		return nil, nil, err
	}
	thinking := extractThinkingConfig(cfg.Protocol, cfg.Capabilities, extra)

	var model ai.Model
	switch cfg.Protocol {
	case chatapi.ProtocolOpenAIChat:
		client := f.buildOpenAIClient(cfg, extra)
		model = client.ChatModel(cfg.ModelID)
	case chatapi.ProtocolOpenAIResponses:
		client := f.buildOpenAIClient(cfg, extra)
		model = client.ResponsesModel(cfg.ModelID)
	case chatapi.ProtocolGemini:
		client, err := f.buildGeminiClient(ctx, cfg, extra, 0)
		if err != nil {
			return nil, nil, err
		}
		model = client.Model(cfg.ModelID)
	default:
		return nil, nil, fmt.Errorf("models: unsupported llm protocol %q", cfg.Protocol)
	}

	return ai.WithRetry(model, f.retry), thinking, nil
}

// BuildSTT constructs an ai.STTModel from a resolved STT configuration.
func (f *Factory) BuildSTT(ctx context.Context, cfg chatapi.ResolvedModelConfig) (ai.STTModel, error) {
	if cfg.ModelKind != "" && cfg.ModelKind != chatapi.ModelKindSTT {
		return nil, fmt.Errorf("models: expected stt model kind, got %q", cfg.ModelKind)
	}
	extra, err := parseExtraConfig(cfg.ExtraConfig)
	if err != nil {
		return nil, err
	}

	var stt ai.STTModel
	switch cfg.Protocol {
	case chatapi.ProtocolOpenAISTT:
		client := f.buildOpenAIClient(cfg, extra)
		stt = client.STTModel(cfg.ModelID)
	case chatapi.ProtocolGemini:
		client, err := f.buildGeminiClient(ctx, cfg, extra, f.timeout)
		if err != nil {
			return nil, err
		}
		stt = client.STTModel(cfg.ModelID)
	default:
		return nil, fmt.Errorf("models: unsupported stt protocol %q", cfg.Protocol)
	}

	return ai.WithSTTRetry(stt, f.retry), nil
}

func (f *Factory) buildOpenAIClient(cfg chatapi.ResolvedModelConfig, extra map[string]any) *openai.Client {
	ocfg := openai.Config{
		Name:                 cmp.Or(strings.TrimSpace(cfg.ProviderName), "openai"),
		BaseURL:              strings.TrimSpace(cfg.BaseURL),
		APIKey:               cfg.APIKey,
		Timeout:              f.timeout,
		HttpClient:           f.newSafeHTTPClient(f.timeout),
		Headers:              extractSafeHeaders(extra),
		ExtraBody:            extractExtraBody(extra),
		ThinkingStyle:        openai.ThinkingStyle(stringField(extra, "thinking_style")),
		SendReasoningContent: boolField(extra, "send_reasoning_content"),
	}
	return openai.NewClient(ocfg)
}

func (f *Factory) buildGeminiClient(ctx context.Context, cfg chatapi.ResolvedModelConfig, extra map[string]any, httpTimeout time.Duration) (*gemini.Client, error) {
	backend := gemini.BackendAIStudio
	switch strings.ToLower(stringField(extra, "backend")) {
	case "vertex", "googlecloud":
		backend = gemini.BackendVertexAI
	}
	gcfg := gemini.Config{
		Name:       cmp.Or(strings.TrimSpace(cfg.ProviderName), "gemini"),
		Backend:    backend,
		APIKey:     cfg.APIKey,
		BaseURL:    strings.TrimSpace(cfg.BaseURL),
		APIVersion: stringField(extra, "api_version"),
		Headers:    extractSafeHeaders(extra),
		ExtraBody:  extractExtraBody(extra),
		Timeout:    f.timeout,
		HTTPClient: f.newSafeHTTPClient(httpTimeout),
	}
	if backend == gemini.BackendVertexAI {
		gcfg.Project = stringField(extra, "project")
		gcfg.Location = stringField(extra, "location")
	}
	return gemini.NewClient(ctx, gcfg)
}

func (f *Factory) newSafeHTTPClient(timeout time.Duration) *http.Client {
	return &http.Client{
		Timeout:       timeout,
		Transport:     f.transport,
		CheckRedirect: rejectCrossOriginRedirect,
	}
}

func rejectCrossOriginRedirect(req *http.Request, via []*http.Request) error {
	if len(via) >= maxSameOriginRedirects {
		return errors.New("models: stopped after too many redirects")
	}
	if len(via) == 0 || via[0] == nil || via[0].URL == nil || req == nil || req.URL == nil {
		return ErrCrossOriginRedirect
	}
	if !sameOrigin(via[0].URL, req.URL) {
		return ErrCrossOriginRedirect
	}
	return nil
}

func sameOrigin(a, b *url.URL) bool {
	return strings.EqualFold(a.Scheme, b.Scheme) && strings.EqualFold(a.Host, b.Host)
}

// ConfigFingerprint returns a SHA-256 hex digest covering all runtime-relevant fields
// of ResolvedModelConfig without retaining plaintext credentials.
func ConfigFingerprint(cfg *chatapi.ResolvedModelConfig) string {
	if cfg == nil {
		return "none"
	}
	h := sha256.New()
	writePart := func(s string) {
		h.Write([]byte(s))
		h.Write([]byte{0})
	}
	writePart(cfg.ID)
	writePart(cfg.ProviderID)
	writePart(cfg.ProviderName)
	writePart(cfg.ProviderProtocol)
	writePart(cfg.Protocol)
	writePart(cfg.ModelID)
	writePart(cfg.ModelKind)
	writePart(cfg.BaseURL)
	writePart(cfg.APIKey)
	writePart(fmt.Sprintf("%t:%t:%t:%t:%t:%d:%d",
		cfg.Capabilities.Vision,
		cfg.Capabilities.Tools,
		cfg.Capabilities.Streaming,
		cfg.Capabilities.Thinking,
		cfg.Capabilities.AudioInput,
		cfg.ContextLimit,
		cfg.MaxOutputTokens,
	))
	h.Write(cfg.ExtraConfig)
	return hex.EncodeToString(h.Sum(nil))
}

// RedactSecrets replaces credentials, sensitive URL components, Bearer tokens, and
// any non-empty secret strings (including URL-escaped forms) in text with "[REDACTED]".
func RedactSecrets(text string, secrets ...string) string {
	if text == "" {
		return ""
	}
	out := urlUserinfoRegexp.ReplaceAllString(text, "${1}[REDACTED]${3}")
	out = urlSensitiveQueryRegexp.ReplaceAllString(out, "${1}${2}=[REDACTED]")
	out = bearerTokenRegexp.ReplaceAllString(out, "Bearer [REDACTED]")

	seen := make(map[string]struct{}, len(secrets)*3)
	var needles []string
	addNeedle := func(v string) {
		if len(v) < 4 {
			return
		}
		if _, ok := seen[v]; ok {
			return
		}
		seen[v] = struct{}{}
		needles = append(needles, v)
	}
	for _, raw := range secrets {
		s := strings.TrimSpace(raw)
		if len(s) < 4 {
			continue
		}
		addNeedle(s)
		addNeedle(url.QueryEscape(s))
		addNeedle(url.PathEscape(s))
	}
	slices.SortFunc(needles, func(a, b string) int {
		if c := cmp.Compare(len(b), len(a)); c != 0 {
			return c
		}
		return cmp.Compare(a, b)
	})
	for _, s := range needles {
		out = strings.ReplaceAll(out, s, "[REDACTED]")
	}
	return out
}

func parseExtraConfig(raw json.RawMessage) (map[string]any, error) {
	trimmed := strings.TrimSpace(string(raw))
	if trimmed == "" || trimmed == "null" {
		return nil, nil
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		return nil, fmt.Errorf("models: invalid extra_config json: %w", err)
	}
	return m, nil
}

func extractSafeHeaders(extra map[string]any) map[string]string {
	raw, ok := extra["headers"].(map[string]any)
	if !ok || len(raw) == 0 {
		return nil
	}
	out := make(map[string]string, len(raw))
	for k, v := range raw {
		key := strings.TrimSpace(k)
		if key == "" || isSensitiveHeader(key) {
			continue
		}
		if s, ok := v.(string); ok && strings.TrimSpace(s) != "" {
			out[key] = strings.TrimSpace(s)
		}
	}
	if len(out) == 0 {
		return nil
	}
	return out
}

func isSensitiveHeader(key string) bool {
	switch strings.ToLower(strings.TrimSpace(key)) {
	case "authorization", "proxy-authorization", "cookie", "x-api-key", "x-goog-api-key", "x-agent-lease-token":
		return true
	default:
		return false
	}
}

func extractExtraBody(extra map[string]any) map[string]any {
	raw, ok := extra["extra_body"].(map[string]any)
	if !ok || len(raw) == 0 {
		return nil
	}
	return raw
}

func extractThinkingConfig(protocol string, caps chatapi.ModelCapabilities, extra map[string]any) *ai.ThinkingConfig {
	effort := ai.ReasoningEffort(cmp.Or(stringField(extra, "reasoning_effort"), stringField(extra, "thinking_level")))
	summary := stringField(extra, "reasoning_summary")
	if protocol == chatapi.ProtocolGemini {
		summary = ""
	}
	budget := intField(extra, "thinking_budget")
	var enabled *bool
	if v, ok := optionalBoolField(extra, "thinking_enabled"); ok {
		enabled = new(v)
	} else if v, ok := optionalBoolField(extra, "include_thoughts"); ok {
		enabled = new(v)
	}

	if effort == "" && summary == "" && budget <= 0 && enabled == nil {
		if !caps.Thinking {
			return nil
		}
		return &ai.ThinkingConfig{Enabled: new(true)}
	}
	return &ai.ThinkingConfig{
		Enabled:      enabled,
		Effort:       effort,
		BudgetTokens: max(budget, 0),
		Summary:      summary,
	}
}

func stringField(m map[string]any, key string) string {
	if m == nil {
		return ""
	}
	v, ok := m[key].(string)
	if !ok {
		return ""
	}
	return strings.TrimSpace(v)
}

func boolField(m map[string]any, key string) bool {
	v, _ := optionalBoolField(m, key)
	return v
}

func optionalBoolField(m map[string]any, key string) (bool, bool) {
	if m == nil {
		return false, false
	}
	v, ok := m[key].(bool)
	return v, ok
}

func intField(m map[string]any, key string) int {
	if m == nil {
		return 0
	}
	switch v := m[key].(type) {
	case float64:
		return int(v)
	case int:
		return v
	default:
		return 0
	}
}
