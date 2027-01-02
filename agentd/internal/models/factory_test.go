package models

import (
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync/atomic"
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

func TestFactorySharedTransportPoolAndClose(t *testing.T) {
	var newConns atomic.Int32
	mux := http.NewServeMux()
	mux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"id":"c1","model":"gpt-4o","choices":[{"message":{"role":"assistant","content":"chat-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}`)
	})
	mux.HandleFunc("POST /v1/responses", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"id":"r1","model":"gpt-5","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"resp-ok"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}`)
	})
	mux.HandleFunc("POST /v1/audio/transcriptions", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		fmt.Fprint(w, `{"text":"stt-ok","language":"en"}`)
	})
	mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost && strings.Contains(r.URL.Path, "gemini-2.5-flash:generateContent") {
			w.Header().Set("Content-Type", "application/json")
			fmt.Fprint(w, `{"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"gemini-ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}`)
			return
		}
		http.NotFound(w, r)
	})

	srv := httptest.NewUnstartedServer(mux)
	srv.Config.ConnState = func(_ net.Conn, state http.ConnState) {
		if state == http.StateNew {
			newConns.Add(1)
		}
	}
	srv.Start()
	defer srv.Close()

	factory := NewFactory(FactoryOptions{
		Timeout: 5 * time.Second,
		Retry:   ai.RetryConfig{MaxAttempts: 1},
	})
	defer factory.Close()

	if factory.ownedTransport == nil {
		t.Fatal("expected NewFactory to create shared ownedTransport when Transport option is nil")
	}
	if factory.ownedTransport.MaxIdleConns != 128 ||
		factory.ownedTransport.MaxIdleConnsPerHost != 32 ||
		factory.ownedTransport.IdleConnTimeout != 90*time.Second ||
		factory.ownedTransport.ResponseHeaderTimeout != 5*time.Second {
		t.Fatalf("unexpected shared transport pool settings: %+v", factory.ownedTransport)
	}

	chatModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID: "c", Protocol: chatapi.ProtocolOpenAIChat, ModelID: "gpt-4o", ModelKind: chatapi.ModelKindLLM,
		BaseURL: srv.URL + "/v1", APIKey: "sk-test",
	})
	if err != nil {
		t.Fatalf("BuildLLM chat: %v", err)
	}
	respModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID: "r", Protocol: chatapi.ProtocolOpenAIResponses, ModelID: "gpt-5", ModelKind: chatapi.ModelKindLLM,
		BaseURL: srv.URL + "/v1", APIKey: "sk-test",
	})
	if err != nil {
		t.Fatalf("BuildLLM responses: %v", err)
	}
	gemModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
		ID: "g", Protocol: chatapi.ProtocolGemini, ModelID: "gemini-2.5-flash", ModelKind: chatapi.ModelKindLLM,
		BaseURL: srv.URL, APIKey: "AIza-test",
	})
	if err != nil {
		t.Fatalf("BuildLLM gemini: %v", err)
	}
	sttModel, err := factory.BuildSTT(t.Context(), chatapi.ResolvedModelConfig{
		ID: "s", Protocol: chatapi.ProtocolOpenAISTT, ModelID: "whisper-1", ModelKind: chatapi.ModelKindSTT,
		BaseURL: srv.URL + "/v1", APIKey: "sk-test",
	})
	if err != nil {
		t.Fatalf("BuildSTT: %v", err)
	}

	req := &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}
	if _, err := chatModel.Generate(t.Context(), req); err != nil {
		t.Fatalf("chat generate: %v", err)
	}
	if _, err := respModel.Generate(t.Context(), req); err != nil {
		t.Fatalf("responses generate: %v", err)
	}
	if _, err := gemModel.Generate(t.Context(), req); err != nil {
		t.Fatalf("gemini generate: %v", err)
	}
	if _, err := sttModel.Transcribe(t.Context(), &ai.TranscribeRequest{Audio: []byte("ogg"), MIMEType: "audio/ogg"}); err != nil {
		t.Fatalf("stt transcribe: %v", err)
	}

	if got := newConns.Load(); got != 1 {
		t.Fatalf("expected all 4 built models to reuse 1 pooled TCP connection, got %d new connections", got)
	}

	// Closing the factory closes idle pooled connections so subsequent requests dial fresh.
	factory.Close()
	if _, err := chatModel.Generate(t.Context(), req); err != nil {
		t.Fatalf("chat generate after Close: %v", err)
	}
	if got := newConns.Load(); got < 2 {
		t.Fatalf("expected new TCP connection after Factory.Close(), got %d", got)
	}
}

func TestFactoryStreamingTimeoutAndHeaderTimeout(t *testing.T) {
	const shortTimeout = 120 * time.Millisecond

	t.Run("gemini_and_openai_stream_complete_past_factory_timeout", func(t *testing.T) {
		mux := http.NewServeMux()
		mux.HandleFunc("POST /v1/chat/completions", func(w http.ResponseWriter, r *http.Request) {
			w.Header().Set("Content-Type", "text/event-stream")
			w.WriteHeader(http.StatusOK)
			flusher, _ := w.(http.Flusher)
			chunks := []string{
				`data: {"id":"c1","model":"gpt-4o","choices":[{"delta":{"role":"assistant","content":"hello "}}]}` + "\n\n",
				`data: {"id":"c1","model":"gpt-4o","choices":[{"delta":{"content":"world"}}]}` + "\n\n",
				`data: {"id":"c1","model":"gpt-4o","choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":2,"total_tokens":4}}` + "\n\n",
				"data: [DONE]\n\n",
			}
			for i, chunk := range chunks {
				if i > 0 {
					time.Sleep(70 * time.Millisecond)
				}
				fmt.Fprint(w, chunk)
				if flusher != nil {
					flusher.Flush()
				}
			}
		})
		mux.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
			if r.Method == http.MethodPost && strings.Contains(r.URL.Path, "gemini-2.5-flash:streamGenerateContent") {
				w.Header().Set("Content-Type", "text/event-stream")
				w.WriteHeader(http.StatusOK)
				flusher, _ := w.(http.Flusher)
				chunks := []string{
					`data: {"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"gem-"}]}}]}` + "\n\n",
					`data: {"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"stream-"}]}}]}` + "\n\n",
					`data: {"modelVersion":"gemini-2.5-flash","candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3,"totalTokenCount":5}}` + "\n\n",
				}
				for i, chunk := range chunks {
					if i > 0 {
						time.Sleep(70 * time.Millisecond)
					}
					fmt.Fprint(w, chunk)
					if flusher != nil {
						flusher.Flush()
					}
				}
				return
			}
			http.NotFound(w, r)
		})

		srv := httptest.NewServer(mux)
		defer srv.Close()

		factory := NewFactory(FactoryOptions{
			Timeout: shortTimeout,
			Retry:   ai.RetryConfig{MaxAttempts: 1},
		})
		defer factory.Close()

		gemModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
			ID: "g", Protocol: chatapi.ProtocolGemini, ModelID: "gemini-2.5-flash", ModelKind: chatapi.ModelKindLLM,
			BaseURL: srv.URL, APIKey: "AIza-test",
		})
		if err != nil {
			t.Fatalf("BuildLLM gemini: %v", err)
		}
		gemStream, ok := gemModel.(ai.StreamingModel)
		if !ok {
			t.Fatal("expected gemini model to implement ai.StreamingModel")
		}
		start := time.Now()
		res, err := gemStream.GenerateStream(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}, nil)
		if err != nil {
			t.Fatalf("gemini GenerateStream failed past factory timeout: %v", err)
		}
		if res.Message.Text() != "gem-stream-ok" {
			t.Fatalf("unexpected gemini stream text: %q", res.Message.Text())
		}
		if elapsed := time.Since(start); elapsed < shortTimeout {
			t.Fatalf("expected gemini stream to run longer than factory timeout (%v), elapsed=%v", shortTimeout, elapsed)
		}

		oaiModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
			ID: "o", Protocol: chatapi.ProtocolOpenAIChat, ModelID: "gpt-4o", ModelKind: chatapi.ModelKindLLM,
			BaseURL: srv.URL + "/v1", APIKey: "sk-test",
		})
		if err != nil {
			t.Fatalf("BuildLLM openai: %v", err)
		}
		oaiStream, ok := oaiModel.(ai.StreamingModel)
		if !ok {
			t.Fatal("expected openai model to implement ai.StreamingModel")
		}
		res, err = oaiStream.GenerateStream(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}, nil)
		if err != nil {
			t.Fatalf("openai GenerateStream failed past factory timeout: %v", err)
		}
		if res.Message.Text() != "hello world" {
			t.Fatalf("unexpected openai stream text: %q", res.Message.Text())
		}
	})

	t.Run("stalled_response_headers_and_gemini_non_stream_fail_on_timeout", func(t *testing.T) {
		release := make(chan struct{})
		defer close(release)

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			select {
			case <-time.After(350 * time.Millisecond):
			case <-release:
				return
			case <-r.Context().Done():
				return
			}
			w.WriteHeader(http.StatusOK)
		}))
		defer srv.Close()

		factory := NewFactory(FactoryOptions{
			Timeout: shortTimeout,
			Retry:   ai.RetryConfig{MaxAttempts: 1},
		})
		defer factory.Close()

		gemModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
			ID: "g", Protocol: chatapi.ProtocolGemini, ModelID: "gemini-2.5-flash", ModelKind: chatapi.ModelKindLLM,
			BaseURL: srv.URL, APIKey: "AIza-test",
		})
		if err != nil {
			t.Fatalf("BuildLLM gemini: %v", err)
		}
		if _, err := gemModel.Generate(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}); err == nil {
			t.Fatal("expected stalled gemini non-stream Generate to fail on timeout")
		}
		if _, err := gemModel.(ai.StreamingModel).GenerateStream(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}, nil); err == nil {
			t.Fatal("expected stalled gemini GenerateStream headers to fail on ResponseHeaderTimeout")
		}

		oaiModel, _, err := factory.BuildLLM(t.Context(), chatapi.ResolvedModelConfig{
			ID: "o", Protocol: chatapi.ProtocolOpenAIChat, ModelID: "gpt-4o", ModelKind: chatapi.ModelKindLLM,
			BaseURL: srv.URL + "/v1", APIKey: "sk-test",
		})
		if err != nil {
			t.Fatalf("BuildLLM openai: %v", err)
		}
		if _, err := oaiModel.(ai.StreamingModel).GenerateStream(t.Context(), &ai.Request{Messages: []ai.Message{ai.UserText("hi")}}, nil); err == nil {
			t.Fatal("expected stalled openai GenerateStream headers to fail on ResponseHeaderTimeout")
		}
	})
}
