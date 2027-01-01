package main

import (
	"context"
	"fmt"
	"log/slog"
	"os"
	"os/signal"
	"syscall"

	"github.com/xie-fan/agent/ai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
	"github.com/xie-fan/chat/agentd/internal/config"
	"github.com/xie-fan/chat/agentd/internal/models"
	"github.com/xie-fan/chat/agentd/internal/runner"
)

func main() {
	cfg, err := config.LoadFromEnv()
	if err != nil {
		fmt.Fprintf(os.Stderr, "chat-agentd config error: %v\n", err)
		os.Exit(2)
	}

	logger := slog.New(slog.NewTextHandler(os.Stderr, &slog.HandlerOptions{Level: cfg.LogLevel}))
	logger.Info("chat-agentd starting", "config", cfg.String())

	client := chatapi.NewClient(cfg.InternalURL, cfg.ServiceToken, cfg.HTTPTimeout, nil)
	factory := models.NewFactory(models.FactoryOptions{
		Timeout: cfg.ModelTimeout,
		Retry: ai.RetryConfig{
			MaxAttempts: cfg.ModelRetryAttempts,
		},
	})

	svc := runner.New(cfg, client, factory, runner.Options{Logger: logger})

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	if err := svc.Run(ctx); err != nil {
		logger.Error("chat-agentd exited with error", "err", models.RedactSecrets(err.Error(), cfg.ServiceToken))
		os.Exit(1)
	}
	logger.Info("chat-agentd stopped cleanly")
}
