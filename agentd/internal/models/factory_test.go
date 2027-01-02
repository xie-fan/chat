package models

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/xie-fan/agent/ai"

	"github.com/xie-fan/chat/agentd/internal/chatapi"
)

func TestFactoryBuildsProvidersAndBlocksCrossOriginRedirect(t *testing.T) {
	const secretKey = "sk-provider-secret-do-not-leak"

	var externalHit bool
	externalSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		externalHit = true
		w.WriteHeader(http.StatusOK)
	}))
	defer externalSrv.Close()

	mux := http.NewServeMux()
	mux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("X-Safe") != "ok" {
			t.Errorf("missing safe custom header")
		}
		if r.Header.Get("Authorization") != "Bearer "+secretKey {
			t.Errorf("unexpected auth header: %q", r.Header.Get("Authorization"))
		}
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"id":"c1","model":"gpt-4o","choices":[{"message":{"role":"assistant","content":"chat-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}`)
	})
	mux.HandleFunc("POST /v1/responses", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"id":"r1","model":"gpt-5","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"resp-ok"}]}],"usage":{"input_tokens":6,"output_tokens":3,"total_tokens":9}}`)
	})
	mux.HandleFunc("POST /v1/audio/transcriptions", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"text":"voice ok","language":"zh"}`)
	})
	mux.HandleFunc("POST /redirect/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		http.Redirect(w, r, externalSrv.URL+"/steal", http.StatusTemporaryRedirect)
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && strings.Contains(r.URL.Path, "gemini-2.5-flash:generateContent") {
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprint(w, `{"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"gemini-ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2,"totalTokenCount":6}}`)
			return
		}
		t.Errorf("unexpected mock request: %s %s", r.Method, r.URL.String())
		http.NotFound(w, r)
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	factory := NewFactory(FactoryOptions{
		Timeout: 5 * time.Second,
		Retry:   ai.RetryConfig{MaxAttempts: 1},
	})

	// 1. OpenAI Chat + header sanitization (Authorization inside extra_config.headers must be ignored).
	chatModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID:          "m-chat",
		Protocol:    chatapi.ProtocolOpenAIChat,
		ModelID:     "gpt-4o",
		ModelKind:   chatapi.ModelKindLLM,
		BaseURL:     srv.URL + "/v1",
		APIKey:      secretKey,
		ExtraConfig: json.RawMessage(`{"headers":{"X-Safe":"ok","Authorization":"Bearer evil"}}`),
	})
	if err != nil {
		t.Fatalf("BuildLLM chat: %v", err)
	}
	res, err := chatModel.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}})
	if err != nil || res.Message.Text() != "chat-ok" {
		t.Fatalf("chat generate = %+v, %v", res, err)
	}

	// 2. OpenAI Responses.
	respModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID:        "m-resp",
		Protocol:  chatapi.ProtocolOpenAIResponses,
		ModelID:   "gpt-5",
		ModelKind: chatapi.ModelKindLLM,
		BaseURL:   srv.URL + "/v1",
		APIKey:    secretKey,
	})
	if err != nil {
		t.Fatalf("BuildLLM responses: %v", err)
	}
	res, err = respModel.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}})
	if err != nil || res.Message.Text() != "resp-ok" {
		t.Fatalf("responses generate = %+v, %v", res, err)
	}

	// 3. Gemini LLM.
	gemModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID:        "m-gem",
		Protocol:  chatapi.ProtocolGemini,
		ModelID:   "gemini-2.5-flash",
		ModelKind: chatapi.ModelKindLLM,
		BaseURL:   srv.URL,
		APIKey:    "AIza-test-key",
	})
	if err != nil {
		t.Fatalf("BuildLLM gemini: %v", err)
	}
	res, err = gemModel.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}})
	if err != nil || res.Message.Text() != "gemini-ok" {
		t.Fatalf("gemini generate = %+v, %v", res, err)
	}

	// 4. OpenAI STT.
	sttModel, err := factory.BuildSTT(t.Context(), chatapi.ResolvedModelConfig{
		ID:        "m-stt",
		Protocol:  chatapi.ProtocolOpenAISTT,
		ModelID:   "whisper-1",
		ModelKind: chatapi.ModelKindSTT,
		BaseURL:   srv.URL + "/v1",
		APIKey:    secretKey,
	})
	if err != nil {
		t.Fatalf("BuildSTT: %v", err)
	}
	tr, err := sttModel.Transcribe(t.Context(), &ai.TranscribeRequest{Audio: []byte("ogg"), MIMEType: "audio/ogg"})
	if err != nil || tr.Text != "voice ok" {
		t.Fatalf("stt transcribe = %+v, %v", tr, err)
	}

	// 5. Cross-origin redirect must be rejected without contacting external host.
	redirModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID:        "m-redir",
		Protocol:  chatapi.ProtocolOpenAIChat,
		ModelID:   "gpt-4o",
		ModelKind: chatapi.ModelKindLLM,
		BaseURL:   srv.URL + "/redirect",
		APIKey:    secretKey,
	})
	if err != nil {
		t.Fatalf("BuildLLM redirect: %v", err)
	}
	if _, err := redirModel.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}); err == nil {
		t.Fatal("expected cross-origin redirect error")
	}
	if externalHit {
		t.Fatal("cross-origin redirect target was reached")
	}

	// 6. Fingerprint & secret redaction.
	cfgA := chatapi.ResolvedModelConfig{ID: "1", Protocol: chatapi.ProtocolOpenAIChat, ModelID: "a", APIKey: secretKey}
	cfgB := cfgA
	cfgB.ModelID = "b"
	fpA, fpB := ConfigFingerprint(&cfgA), ConfigFingerprint(&cfgB)
	if fpA == fpB || strings.Contains(fpA, secretKey) {
		t.Fatalf("unexpected fingerprints: %s vs %s", fpA, fpB)
	}
	if got := RedactSecrets("failed with "+secretKey, secretKey); strings.Contains(got, secretKey) {
		t.Fatalf("RedactSecrets leaked key: %s", got)
	}
}

func TestRedactSecretsComprehensive(t *testing.T) {
	const (
		rawSecret     = "sk/abc+123=xyz 99"
		shortSecret   = "abc"
		prefixSecret  = "tok-1234"
		longerSecret  = "tok-12345678"
		bearerSecret  = "bearer-secret-999"
		queryTokenVal = "AIzaSySecretValue"
	)

	in := fmt.Sprintf(
		`raw=%s q=%s p=%s short=%s long=%s url=https://alice:s3cr3t@api.example.com/v1?X-Goog-Api-Key=%s&foo=bar&Token=abc#frag safe=https://api.example.com/u/@me?email=a@b.com&monkey=123 json={"Authorization":"Bearer %s","ok":true} paren=(bearer %s)`,
		rawSecret,
		url.QueryEscape(rawSecret),
		url.PathEscape(rawSecret),
		shortSecret,
		longerSecret,
		queryTokenVal,
		bearerSecret,
		"tok-paren",
	)

	got := RedactSecrets(in, rawSecret, shortSecret, prefixSecret, longerSecret)

	for _, forbidden := range []string{
		rawSecret,
		url.QueryEscape(rawSecret),
		url.PathEscape(rawSecret),
		longerSecret,
		prefixSecret,
		"alice:s3cr3t",
		"s3cr3t",
		queryTokenVal,
		"Token=abc",
		bearerSecret,
		"tok-paren",
	} {
		if strings.Contains(got, forbidden) {
			t.Fatalf("RedactSecrets leaked %q in %q", forbidden, got)
		}
	}

	for _, mustKeep := range []string{
		"short=" + shortSecret, // len < 4 must not be redacted
		"long=[REDACTED]",      // longest-first avoids "[REDACTED]5678"
		"https://[REDACTED]@api.example.com/v1",
		"X-Goog-Api-Key=[REDACTED]&foo=bar&Token=[REDACTED]#frag",
		"https://api.example.com/u/@me?email=a@b.com&monkey=123",
		`"Authorization":"Bearer [REDACTED]","ok":true`,
		"paren=(Bearer [REDACTED])",
	} {
		if !strings.Contains(got, mustKeep) {
			t.Fatalf("RedactSecrets missing expected substring %q in %q", mustKeep, got)
		}
	}

	// Idempotent across repeated calls.
	if second := RedactSecrets(got, rawSecret, prefixSecret, longerSecret); second != got {
		t.Fatalf("RedactSecrets not idempotent:\nfirst:  %s\nsecond: %s", got, second)
	}
}
