package config

import (
	"cmp"
	"errors"
	"fmt"
	"log/slog"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"
)

const (
	minServiceTokenLen = 32
	minLeaseTTLSecs    = 1
	maxLeaseTTLSecs    = 600

	defaultLeaseTTLSecs       = 60
	defaultMaxConcurrency     = 8
	defaultPollMin            = 300 * time.Millisecond
	defaultPollMax            = 3 * time.Second
	defaultHTTPTimeout        = 30 * time.Second
	defaultModelTimeout       = 90 * time.Second
	defaultShutdownTimeout    = 15 * time.Second
	defaultMaxSteps           = 12
	defaultModelRetryAttempts = 3
	defaultInternalRetryDelay = 250 * time.Millisecond
	defaultMaxImageBytes      = 10 << 20 // 10 MiB
	defaultMaxAudioBytes      = 25 << 20 // 25 MiB
	defaultMaxTextFileBytes   = 4 << 20  // 4 MiB
)

// Config holds validated runtime settings for chat-agentd.
type Config struct {
	InternalURL        string
	ServiceToken       string
	WorkerID           string
	LeaseTTL           time.Duration
	MaxConcurrency     int
	PollMin            time.Duration
	PollMax            time.Duration
	HTTPTimeout        time.Duration
	ModelTimeout       time.Duration
	ShutdownTimeout    time.Duration
	MaxSteps           int
	ModelRetryAttempts int
	InternalRetryDelay time.Duration
	CompactSoftTokens  int
	CompactHardTokens  int
	CompactKeepTokens  int
	CompactKeepGroups  int
	MaxImageBytes      int64
	MaxAudioBytes      int64
	MaxTextFileBytes   int64
	LogLevel           slog.Level
}

// LoadFromEnv loads and validates daemon configuration from environment variables.
func LoadFromEnv() (Config, error) {
	rawURL := strings.TrimSpace(os.Getenv("AGENT_INTERNAL_URL"))
	if rawURL == "" {
		return Config{}, errors.New("AGENT_INTERNAL_URL is required")
	}
	parsed, err := url.Parse(rawURL)
	if err != nil || (parsed.Scheme != "http" && parsed.Scheme != "https") || parsed.Host == "" {
		return Config{}, fmt.Errorf("AGENT_INTERNAL_URL must be a valid http(s) URL")
	}
	if parsed.User != nil {
		return Config{}, errors.New("AGENT_INTERNAL_URL must not contain embedded credentials")
	}
	if parsed.RawQuery != "" || parsed.Fragment != "" || parsed.ForceQuery || strings.ContainsAny(rawURL, "?#") {
		return Config{}, errors.New("AGENT_INTERNAL_URL must not contain query or fragment")
	}

	token := strings.TrimSpace(os.Getenv("AGENT_SERVICE_TOKEN"))
	if len(token) < minServiceTokenLen {
		return Config{}, fmt.Errorf("AGENT_SERVICE_TOKEN must be at least %d characters", minServiceTokenLen)
	}

	workerID := strings.TrimSpace(os.Getenv("AGENT_WORKER_ID"))
	if workerID == "" {
		if host, err := os.Hostname(); err == nil && strings.TrimSpace(host) != "" {
			workerID = "chat-agentd-" + strings.TrimSpace(host)
		} else {
			workerID = "chat-agentd"
		}
	}

	leaseSecs, err := parseIntEnv("AGENT_LEASE_TTL_SECS", defaultLeaseTTLSecs, minLeaseTTLSecs, maxLeaseTTLSecs)
	if err != nil {
		return Config{}, err
	}
	maxConc, err := parseIntEnv("AGENT_MAX_CONCURRENCY", defaultMaxConcurrency, 1, 128)
	if err != nil {
		return Config{}, err
	}
	pollMinMs, err := parseIntEnv("AGENT_POLL_MIN_MS", int(defaultPollMin/time.Millisecond), 20, 60_000)
	if err != nil {
		return Config{}, err
	}
	pollMaxMs, err := parseIntEnv("AGENT_POLL_MAX_MS", int(defaultPollMax/time.Millisecond), pollMinMs, 120_000)
	if err != nil {
		return Config{}, err
	}
	httpSecs, err := parseIntEnv("AGENT_HTTP_TIMEOUT_SECS", int(defaultHTTPTimeout/time.Second), 1, 300)
	if err != nil {
		return Config{}, err
	}
	modelSecs, err := parseIntEnv("AGENT_MODEL_TIMEOUT_SECS", int(defaultModelTimeout/time.Second), 5, 600)
	if err != nil {
		return Config{}, err
	}
	shutdownSecs, err := parseIntEnv("AGENT_SHUTDOWN_TIMEOUT_SECS", int(defaultShutdownTimeout/time.Second), 1, 120)
	if err != nil {
		return Config{}, err
	}
	maxSteps, err := parseIntEnv("AGENT_MAX_STEPS", defaultMaxSteps, 1, 50)
	if err != nil {
		return Config{}, err
	}
	compactSoft, err := parseIntEnv("AGENT_COMPACT_SOFT_TOKENS", 0, 0, 10_000_000)
	if err != nil {
		return Config{}, err
	}
	compactHard, err := parseIntEnv("AGENT_COMPACT_HARD_TOKENS", 0, 0, 10_000_000)
	if err != nil {
		return Config{}, err
	}
	compactKeep, err := parseIntEnv("AGENT_COMPACT_KEEP_RECENT_TOKENS", 0, 0, 10_000_000)
	if err != nil {
		return Config{}, err
	}
	compactGroups, err := parseIntEnv("AGENT_COMPACT_KEEP_RECENT_GROUPS", 0, 0, 100)
	if err != nil {
		return Config{}, err
	}
	if compactSoft > 0 && compactHard > 0 && compactSoft > compactHard {
		return Config{}, errors.New("AGENT_COMPACT_SOFT_TOKENS must not exceed AGENT_COMPACT_HARD_TOKENS")
	}
	if compactKeep > 0 && compactSoft > 0 && compactKeep > compactSoft {
		return Config{}, errors.New("AGENT_COMPACT_KEEP_RECENT_TOKENS must not exceed AGENT_COMPACT_SOFT_TOKENS")
	}
	if compactKeep > 0 && compactSoft == 0 && compactHard > 0 && compactKeep > compactHard {
		return Config{}, errors.New("AGENT_COMPACT_KEEP_RECENT_TOKENS must not exceed AGENT_COMPACT_HARD_TOKENS")
	}

	return Config{
		InternalURL:        strings.TrimRight(rawURL, "/"),
		ServiceToken:       token,
		WorkerID:           workerID,
		LeaseTTL:           time.Duration(leaseSecs) * time.Second,
		MaxConcurrency:     maxConc,
		PollMin:            time.Duration(pollMinMs) * time.Millisecond,
		PollMax:            time.Duration(pollMaxMs) * time.Millisecond,
		HTTPTimeout:        time.Duration(httpSecs) * time.Second,
		ModelTimeout:       time.Duration(modelSecs) * time.Second,
		ShutdownTimeout:    time.Duration(shutdownSecs) * time.Second,
		MaxSteps:           maxSteps,
		ModelRetryAttempts: defaultModelRetryAttempts,
		InternalRetryDelay: defaultInternalRetryDelay,
		CompactSoftTokens:  compactSoft,
		CompactHardTokens:  compactHard,
		CompactKeepTokens:  compactKeep,
		CompactKeepGroups:  compactGroups,
		MaxImageBytes:      defaultMaxImageBytes,
		MaxAudioBytes:      defaultMaxAudioBytes,
		MaxTextFileBytes:   defaultMaxTextFileBytes,
		LogLevel:           parseLogLevel(os.Getenv("AGENT_LOG_LEVEL")),
	}, nil
}

// String returns a redacted summary safe for logging.
func (c Config) String() string {
	return fmt.Sprintf(
		"internal_url=%s worker_id=%s lease_ttl=%s max_concurrency=%d poll=%s..%s shutdown_timeout=%s token=[REDACTED]",
		c.InternalURL, c.WorkerID, c.LeaseTTL, c.MaxConcurrency, c.PollMin, c.PollMax, c.ShutdownTimeout,
	)
}

func parseIntEnv(key string, fallback, minVal, maxVal int) (int, error) {
	raw := strings.TrimSpace(os.Getenv(key))
	if raw == "" {
		return fallback, nil
	}
	v, err := strconv.Atoi(raw)
	if err != nil || v < minVal || v > maxVal {
		return 0, fmt.Errorf("%s must be an integer in [%d, %d]", key, minVal, maxVal)
	}
	return v, nil
}

func parseLogLevel(raw string) slog.Level {
	switch strings.ToLower(cmp.Or(strings.TrimSpace(raw), "info")) {
	case "debug":
		return slog.LevelDebug
	case "warn", "warning":
		return slog.LevelWarn
	case "error":
		return slog.LevelError
	default:
		return slog.LevelInfo
	}
}
