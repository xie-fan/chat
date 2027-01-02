package config

import (
	"fmt"
	"log/slog"
	"os"
	"strconv"
	"strings"
	"testing"
	"time"
)

const (
	testBaseURL = "https://chat.example.com///"
	testToken   = "0123456789abcdef0123456789abcdef"
)

var allConfigEnvKeys = []string{
	"AGENT_INTERNAL_URL",
	"AGENT_SERVICE_TOKEN",
	"AGENT_WORKER_ID",
	"AGENT_LEASE_TTL_SECS",
	"AGENT_MAX_CONCURRENCY",
	"AGENT_POLL_MIN_MS",
	"AGENT_POLL_MAX_MS",
	"AGENT_HTTP_TIMEOUT_SECS",
	"AGENT_MODEL_TIMEOUT_SECS",
	"AGENT_SHUTDOWN_TIMEOUT_SECS",
	"AGENT_MAX_STEPS",
	"AGENT_COMPACT_SOFT_TOKENS",
	"AGENT_COMPACT_HARD_TOKENS",
	"AGENT_COMPACT_KEEP_RECENT_TOKENS",
	"AGENT_COMPACT_KEEP_RECENT_GROUPS",
	"AGENT_LOG_LEVEL",
}

func setBaseEnv(t *testing.T) {
	t.Helper()
	for _, key := range allConfigEnvKeys {
		t.Setenv(key, "")
		if err := os.Unsetenv(key); err != nil {
			t.Fatalf("Unsetenv(%s): %v", key, err)
		}
	}
	t.Setenv("AGENT_INTERNAL_URL", testBaseURL)
	t.Setenv("AGENT_SERVICE_TOKEN", testToken)
}

func TestLoadFromEnvDefaults(t *testing.T) {
	setBaseEnv(t)

	cfg, err := LoadFromEnv()
	if err != nil {
		t.Fatalf("LoadFromEnv() unexpected error: %v", err)
	}

	if cfg.InternalURL != "https://chat.example.com" {
		t.Errorf("InternalURL = %q, want %q", cfg.InternalURL, "https://chat.example.com")
	}
	if cfg.ServiceToken != testToken {
		t.Errorf("ServiceToken = %q, want %q", cfg.ServiceToken, testToken)
	}
	if !strings.HasPrefix(cfg.WorkerID, "chat-agentd") {
		t.Errorf("WorkerID = %q, want prefix %q", cfg.WorkerID, "chat-agentd")
	}
	if cfg.LeaseTTL != 60*time.Second {
		t.Errorf("LeaseTTL = %v, want %v", cfg.LeaseTTL, 60*time.Second)
	}
	if cfg.MaxConcurrency != 8 {
		t.Errorf("MaxConcurrency = %d, want 8", cfg.MaxConcurrency)
	}
	if cfg.PollMin != 300*time.Millisecond {
		t.Errorf("PollMin = %v, want %v", cfg.PollMin, 300*time.Millisecond)
	}
	if cfg.PollMax != 3*time.Second {
		t.Errorf("PollMax = %v, want %v", cfg.PollMax, 3*time.Second)
	}
	if cfg.HTTPTimeout != 30*time.Second {
		t.Errorf("HTTPTimeout = %v, want %v", cfg.HTTPTimeout, 30*time.Second)
	}
	if cfg.ModelTimeout != 90*time.Second {
		t.Errorf("ModelTimeout = %v, want %v", cfg.ModelTimeout, 90*time.Second)
	}
	if cfg.ShutdownTimeout != 15*time.Second {
		t.Errorf("ShutdownTimeout = %v, want %v", cfg.ShutdownTimeout, 15*time.Second)
	}
	if cfg.MaxSteps != 12 {
		t.Errorf("MaxSteps = %d, want 12", cfg.MaxSteps)
	}
	if cfg.ModelRetryAttempts != 3 {
		t.Errorf("ModelRetryAttempts = %d, want 3", cfg.ModelRetryAttempts)
	}
	if cfg.InternalRetryDelay != 250*time.Millisecond {
		t.Errorf("InternalRetryDelay = %v, want %v", cfg.InternalRetryDelay, 250*time.Millisecond)
	}
	if cfg.CompactSoftTokens != 0 || cfg.CompactHardTokens != 0 || cfg.CompactKeepTokens != 0 || cfg.CompactKeepGroups != 0 {
		t.Errorf("Compact defaults = (%d, %d, %d, %d), want all 0",
			cfg.CompactSoftTokens, cfg.CompactHardTokens, cfg.CompactKeepTokens, cfg.CompactKeepGroups)
	}
	if cfg.MaxImageBytes != 10<<20 {
		t.Errorf("MaxImageBytes = %d, want %d", cfg.MaxImageBytes, 10<<20)
	}
	if cfg.MaxAudioBytes != 25<<20 {
		t.Errorf("MaxAudioBytes = %d, want %d", cfg.MaxAudioBytes, 25<<20)
	}
	if cfg.MaxTextFileBytes != 4<<20 {
		t.Errorf("MaxTextFileBytes = %d, want %d", cfg.MaxTextFileBytes, 4<<20)
	}
	if cfg.LogLevel != slog.LevelInfo {
		t.Errorf("LogLevel = %v, want %v", cfg.LogLevel, slog.LevelInfo)
	}
}

func TestLoadFromEnvInternalURLValidation(t *testing.T) {
	for _, tc := range []struct {
		name    string
		rawURL  string
		unset   bool
		wantURL string
		wantErr string
	}{
		{
			name:    "missing",
			unset:   true,
			wantErr: "AGENT_INTERNAL_URL is required",
		},
		{
			name:    "whitespace only",
			rawURL:  "   \t\n ",
			wantErr: "AGENT_INTERNAL_URL is required",
		},
		{
			name:    "ftp scheme",
			rawURL:  "ftp://example.com",
			wantErr: "AGENT_INTERNAL_URL must be a valid http(s) URL",
		},
		{
			name:    "ws scheme",
			rawURL:  "ws://example.com",
			wantErr: "AGENT_INTERNAL_URL must be a valid http(s) URL",
		},
		{
			name:    "file scheme",
			rawURL:  "file:///tmp",
			wantErr: "AGENT_INTERNAL_URL must be a valid http(s) URL",
		},
		{
			name:    "missing host",
			rawURL:  "http://",
			wantErr: "AGENT_INTERNAL_URL must be a valid http(s) URL",
		},
		{
			name:    "embedded credentials",
			rawURL:  "http://user:pass@localhost:8080",
			wantErr: "AGENT_INTERNAL_URL must not contain embedded credentials",
		},
		{
			name:    "embedded username only",
			rawURL:  "https://user@localhost:8080",
			wantErr: "AGENT_INTERNAL_URL must not contain embedded credentials",
		},
		{
			name:    "query string rejected",
			rawURL:  "https://chat.example.com/internal?token=secret",
			wantErr: "AGENT_INTERNAL_URL must not contain query or fragment",
		},
		{
			name:    "trailing question mark rejected",
			rawURL:  "https://chat.example.com?",
			wantErr: "AGENT_INTERNAL_URL must not contain query or fragment",
		},
		{
			name:    "fragment rejected",
			rawURL:  "https://chat.example.com#section",
			wantErr: "AGENT_INTERNAL_URL must not contain query or fragment",
		},
		{
			name:    "query and fragment rejected",
			rawURL:  "http://localhost:8080/?a=1#b",
			wantErr: "AGENT_INTERNAL_URL must not contain query or fragment",
		},
		{
			name:    "valid http with trailing slashes and spaces",
			rawURL:  "  http://localhost:8080///  ",
			wantURL: "http://localhost:8080",
		},
		{
			name:    "valid https with path and trailing slash",
			rawURL:  "https://chat.example.com/internal/",
			wantURL: "https://chat.example.com/internal",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setBaseEnv(t)
			if tc.unset {
				if err := os.Unsetenv("AGENT_INTERNAL_URL"); err != nil {
					t.Fatalf("Unsetenv: %v", err)
				}
			} else {
				t.Setenv("AGENT_INTERNAL_URL", tc.rawURL)
			}

			cfg, err := LoadFromEnv()
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("LoadFromEnv() err = %v, want substring %q", err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("LoadFromEnv() unexpected err = %v", err)
			}
			if cfg.InternalURL != tc.wantURL {
				t.Errorf("InternalURL = %q, want %q", cfg.InternalURL, tc.wantURL)
			}
		})
	}
}

func TestLoadFromEnvServiceTokenValidation(t *testing.T) {
	for _, tc := range []struct {
		name      string
		token     string
		unset     bool
		wantToken string
		wantErr   string
	}{
		{
			name:    "missing",
			unset:   true,
			wantErr: "AGENT_SERVICE_TOKEN must be at least 32 characters",
		},
		{
			name:    "31 chars",
			token:   strings.Repeat("x", 31),
			wantErr: "AGENT_SERVICE_TOKEN must be at least 32 characters",
		},
		{
			name:    "31 chars with surrounding whitespace",
			token:   "  " + strings.Repeat("x", 31) + "\t ",
			wantErr: "AGENT_SERVICE_TOKEN must be at least 32 characters",
		},
		{
			name:      "32 chars accepted",
			token:     strings.Repeat("x", 32),
			wantToken: strings.Repeat("x", 32),
		},
		{
			name:      "32 chars with surrounding whitespace trimmed",
			token:     "  " + strings.Repeat("y", 32) + "  ",
			wantToken: strings.Repeat("y", 32),
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setBaseEnv(t)
			if tc.unset {
				if err := os.Unsetenv("AGENT_SERVICE_TOKEN"); err != nil {
					t.Fatalf("Unsetenv: %v", err)
				}
			} else {
				t.Setenv("AGENT_SERVICE_TOKEN", tc.token)
			}

			cfg, err := LoadFromEnv()
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("LoadFromEnv() err = %v, want substring %q", err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("LoadFromEnv() unexpected err = %v", err)
			}
			if cfg.ServiceToken != tc.wantToken {
				t.Errorf("ServiceToken = %q, want %q", cfg.ServiceToken, tc.wantToken)
			}
		})
	}
}

func TestLoadFromEnvWorkerID(t *testing.T) {
	t.Run("explicit trimmed", func(t *testing.T) {
		setBaseEnv(t)
		t.Setenv("AGENT_WORKER_ID", "  worker-alpha-01\t")

		cfg, err := LoadFromEnv()
		if err != nil {
			t.Fatalf("LoadFromEnv() unexpected err = %v", err)
		}
		if cfg.WorkerID != "worker-alpha-01" {
			t.Errorf("WorkerID = %q, want %q", cfg.WorkerID, "worker-alpha-01")
		}
	})

	t.Run("whitespace falls back to default", func(t *testing.T) {
		setBaseEnv(t)
		t.Setenv("AGENT_WORKER_ID", "   \t ")

		cfg, err := LoadFromEnv()
		if err != nil {
			t.Fatalf("LoadFromEnv() unexpected err = %v", err)
		}
		if !strings.HasPrefix(cfg.WorkerID, "chat-agentd") {
			t.Errorf("WorkerID = %q, want prefix %q", cfg.WorkerID, "chat-agentd")
		}
	})
}

func TestLoadFromEnvIntRanges(t *testing.T) {
	type intRangeSpec struct {
		envKey    string
		minVal    int
		maxVal    int
		extraEnv  map[string]string
		checkFunc func(t *testing.T, cfg Config, want int)
	}

	specs := []intRangeSpec{
		{
			envKey: "AGENT_LEASE_TTL_SECS",
			minVal: 1,
			maxVal: 600,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.LeaseTTL != time.Duration(want)*time.Second {
					t.Errorf("LeaseTTL = %v, want %v", cfg.LeaseTTL, time.Duration(want)*time.Second)
				}
			},
		},
		{
			envKey: "AGENT_MAX_CONCURRENCY",
			minVal: 1,
			maxVal: 128,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.MaxConcurrency != want {
					t.Errorf("MaxConcurrency = %d, want %d", cfg.MaxConcurrency, want)
				}
			},
		},
		{
			envKey: "AGENT_POLL_MIN_MS",
			minVal: 20,
			maxVal: 60_000,
			extraEnv: map[string]string{
				"AGENT_POLL_MAX_MS": "60000",
			},
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.PollMin != time.Duration(want)*time.Millisecond {
					t.Errorf("PollMin = %v, want %v", cfg.PollMin, time.Duration(want)*time.Millisecond)
				}
			},
		},
		{
			envKey: "AGENT_POLL_MAX_MS",
			minVal: 300,
			maxVal: 120_000,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.PollMax != time.Duration(want)*time.Millisecond {
					t.Errorf("PollMax = %v, want %v", cfg.PollMax, time.Duration(want)*time.Millisecond)
				}
			},
		},
		{
			envKey: "AGENT_POLL_MAX_MS",
			minVal: 1000,
			maxVal: 120_000,
			extraEnv: map[string]string{
				"AGENT_POLL_MIN_MS": "1000",
			},
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.PollMax != time.Duration(want)*time.Millisecond {
					t.Errorf("PollMax = %v, want %v", cfg.PollMax, time.Duration(want)*time.Millisecond)
				}
			},
		},
		{
			envKey: "AGENT_HTTP_TIMEOUT_SECS",
			minVal: 1,
			maxVal: 300,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.HTTPTimeout != time.Duration(want)*time.Second {
					t.Errorf("HTTPTimeout = %v, want %v", cfg.HTTPTimeout, time.Duration(want)*time.Second)
				}
			},
		},
		{
			envKey: "AGENT_MODEL_TIMEOUT_SECS",
			minVal: 5,
			maxVal: 600,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.ModelTimeout != time.Duration(want)*time.Second {
					t.Errorf("ModelTimeout = %v, want %v", cfg.ModelTimeout, time.Duration(want)*time.Second)
				}
			},
		},
		{
			envKey: "AGENT_SHUTDOWN_TIMEOUT_SECS",
			minVal: 1,
			maxVal: 120,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.ShutdownTimeout != time.Duration(want)*time.Second {
					t.Errorf("ShutdownTimeout = %v, want %v", cfg.ShutdownTimeout, time.Duration(want)*time.Second)
				}
			},
		},
		{
			envKey: "AGENT_MAX_STEPS",
			minVal: 1,
			maxVal: 50,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.MaxSteps != want {
					t.Errorf("MaxSteps = %d, want %d", cfg.MaxSteps, want)
				}
			},
		},
		{
			envKey: "AGENT_COMPACT_SOFT_TOKENS",
			minVal: 0,
			maxVal: 10_000_000,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.CompactSoftTokens != want {
					t.Errorf("CompactSoftTokens = %d, want %d", cfg.CompactSoftTokens, want)
				}
			},
		},
		{
			envKey: "AGENT_COMPACT_HARD_TOKENS",
			minVal: 0,
			maxVal: 10_000_000,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.CompactHardTokens != want {
					t.Errorf("CompactHardTokens = %d, want %d", cfg.CompactHardTokens, want)
				}
			},
		},
		{
			envKey: "AGENT_COMPACT_KEEP_RECENT_TOKENS",
			minVal: 0,
			maxVal: 10_000_000,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.CompactKeepTokens != want {
					t.Errorf("CompactKeepTokens = %d, want %d", cfg.CompactKeepTokens, want)
				}
			},
		},
		{
			envKey: "AGENT_COMPACT_KEEP_RECENT_GROUPS",
			minVal: 0,
			maxVal: 100,
			checkFunc: func(t *testing.T, cfg Config, want int) {
				if cfg.CompactKeepGroups != want {
					t.Errorf("CompactKeepGroups = %d, want %d", cfg.CompactKeepGroups, want)
				}
			},
		},
	}

	for _, spec := range specs {
		wantErrMsg := fmt.Sprintf("%s must be an integer in [%d, %d]", spec.envKey, spec.minVal, spec.maxVal)

		for _, valid := range []int{spec.minVal, spec.maxVal} {
			name := fmt.Sprintf("%s/valid=%d", spec.envKey, valid)
			t.Run(name, func(t *testing.T) {
				setBaseEnv(t)
				for k, v := range spec.extraEnv {
					t.Setenv(k, v)
				}
				t.Setenv(spec.envKey, strconv.Itoa(valid))

				cfg, err := LoadFromEnv()
				if err != nil {
					t.Fatalf("LoadFromEnv() unexpected err = %v", err)
				}
				spec.checkFunc(t, cfg, valid)
			})
		}

		for _, invalid := range []struct {
			label string
			val   string
		}{
			{label: "below_min", val: strconv.Itoa(spec.minVal - 1)},
			{label: "above_max", val: strconv.Itoa(spec.maxVal + 1)},
			{label: "non_integer", val: "not-an-int"},
			{label: "float", val: "1.5"},
		} {
			name := fmt.Sprintf("%s/invalid=%s", spec.envKey, invalid.label)
			t.Run(name, func(t *testing.T) {
				setBaseEnv(t)
				for k, v := range spec.extraEnv {
					t.Setenv(k, v)
				}
				t.Setenv(spec.envKey, invalid.val)

				_, err := LoadFromEnv()
				if err == nil || err.Error() != wantErrMsg {
					t.Fatalf("LoadFromEnv() err = %v, want %q", err, wantErrMsg)
				}
			})
		}
	}
}

func TestLoadFromEnvLogLevel(t *testing.T) {
	for _, tc := range []struct {
		name string
		raw  string
		want slog.Level
	}{
		{name: "empty", raw: "", want: slog.LevelInfo},
		{name: "whitespace", raw: "   \t ", want: slog.LevelInfo},
		{name: "debug", raw: "debug", want: slog.LevelDebug},
		{name: "warn", raw: "warn", want: slog.LevelWarn},
		{name: "warning", raw: "warning", want: slog.LevelWarn},
		{name: "error", raw: "error", want: slog.LevelError},
		{name: "info", raw: "info", want: slog.LevelInfo},
		{name: "mixed case and whitespace", raw: " WARN ", want: slog.LevelWarn},
		{name: "unknown defaults to info", raw: "trace", want: slog.LevelInfo},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setBaseEnv(t)
			t.Setenv("AGENT_LOG_LEVEL", tc.raw)

			cfg, err := LoadFromEnv()
			if err != nil {
				t.Fatalf("LoadFromEnv() unexpected err = %v", err)
			}
			if cfg.LogLevel != tc.want {
				t.Errorf("LogLevel = %v, want %v", cfg.LogLevel, tc.want)
			}
		})
	}
}

func TestConfigStringRedactsToken(t *testing.T) {
	const secret = "super-secret-service-token-value-123456"
	cfg := Config{
		InternalURL:     "https://chat.example.com",
		ServiceToken:    secret,
		WorkerID:        "worker-01",
		LeaseTTL:        60 * time.Second,
		MaxConcurrency:  8,
		PollMin:         300 * time.Millisecond,
		PollMax:         3 * time.Second,
		ShutdownTimeout: 15 * time.Second,
	}

	got := cfg.String()
	for _, want := range []string{
		"internal_url=https://chat.example.com",
		"worker_id=worker-01",
		"token=[REDACTED]",
	} {
		if !strings.Contains(got, want) {
			t.Errorf("Config.String() = %q, missing %q", got, want)
		}
	}
	if strings.Contains(got, secret) {
		t.Errorf("Config.String() leaked ServiceToken in %q", got)
	}
}

func TestLoadFromEnvCompactCrossFieldValidation(t *testing.T) {
	for _, tc := range []struct {
		name    string
		soft    string
		hard    string
		keep    string
		wantErr string
	}{
		{
			name: "all zero auto-derive",
			soft: "0", hard: "0", keep: "0",
		},
		{
			name: "only soft set",
			soft: "5000", hard: "0", keep: "0",
		},
		{
			name: "only hard set",
			soft: "0", hard: "10000", keep: "0",
		},
		{
			name: "only keep set",
			soft: "0", hard: "0", keep: "2000",
		},
		{
			name: "keep <= soft <= hard",
			soft: "6000", hard: "10000", keep: "2000",
		},
		{
			name: "equal thresholds allowed",
			soft: "5000", hard: "5000", keep: "5000",
		},
		{
			name: "soft zero keep <= hard",
			soft: "0", hard: "8000", keep: "8000",
		},
		{
			name:    "soft > hard rejected",
			soft:    "9000",
			hard:    "8000",
			keep:    "0",
			wantErr: "AGENT_COMPACT_SOFT_TOKENS must not exceed AGENT_COMPACT_HARD_TOKENS",
		},
		{
			name:    "keep > soft rejected",
			soft:    "6000",
			hard:    "10000",
			keep:    "7000",
			wantErr: "AGENT_COMPACT_KEEP_RECENT_TOKENS must not exceed AGENT_COMPACT_SOFT_TOKENS",
		},
		{
			name:    "soft zero keep > hard rejected",
			soft:    "0",
			hard:    "8000",
			keep:    "9000",
			wantErr: "AGENT_COMPACT_KEEP_RECENT_TOKENS must not exceed AGENT_COMPACT_HARD_TOKENS",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setBaseEnv(t)
			t.Setenv("AGENT_COMPACT_SOFT_TOKENS", tc.soft)
			t.Setenv("AGENT_COMPACT_HARD_TOKENS", tc.hard)
			t.Setenv("AGENT_COMPACT_KEEP_RECENT_TOKENS", tc.keep)

			_, err := LoadFromEnv()
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
					t.Fatalf("LoadFromEnv() err = %v, want substring %q", err, tc.wantErr)
				}
				return
			}
			if err != nil {
				t.Fatalf("LoadFromEnv() unexpected err = %v", err)
			}
		})
	}
}
