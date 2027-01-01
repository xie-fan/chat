package chatapi

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
)

func TestClientAuthHeadersAndRejectsRedirects(t *testing.T) {
	const (
		svcToken   = "service-token-must-never-leak-to-redirect-012345"
		leaseToken = "pat_lease_secret_0123456789"
	)

	var redirectedHit bool
	evilTarget := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		redirectedHit = true
		w.WriteHeader(http.StatusOK)
	}))
	defer evilTarget.Close()

	mux := http.NewServeMux()
	mux.HandleFunc("POST /internal/agent/claim", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+svcToken {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		http.Redirect(w, r, evilTarget.URL+"/steal", http.StatusTemporaryRedirect)
	})
	mux.HandleFunc("POST /internal/agent/inputs/{id}/renew", func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get(LeaseTokenHeader) != leaseToken {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = w.Write([]byte(`{"error":"lease token has been superseded","code":"lease_superseded"}`))
	})
	mux.HandleFunc("GET /internal/agent/inputs/{id}/attachments/{att}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "text/plain; charset=utf-8")
		w.Header().Set("Content-Disposition", "attachment; filename*=UTF-8''%E6%B5%8B%E8%AF%95%20log.txt")
		_, _ = w.Write([]byte("0123456789"))
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := NewClient(srv.URL, svcToken, 5*time.Second, nil)

	if _, err := client.Claim(t.Context(), ClaimReq{WorkerID: "w1"}); !errors.Is(err, ErrRedirectRejected) {
		t.Fatalf("expected ErrRedirectRejected, got %v", err)
	}
	if redirectedHit {
		t.Fatal("redirect target was contacted; credentials could leak")
	}

	_, err := client.Renew(t.Context(), "in-1", leaseToken, 60)
	if !IsLeaseLostError(err) {
		t.Fatalf("expected lease-lost error, got %v", err)
	}

	dl, err := client.DownloadAttachment(t.Context(), "in-1", leaseToken, "att-1", 6, false)
	if err != nil {
		t.Fatalf("download failed: %v", err)
	}
	if dl.FileName != "测试 log.txt" || string(dl.Data) != "0123456"[:6] || !dl.Truncated {
		t.Fatalf("unexpected download result: %+v", dl)
	}

	if _, err := client.DownloadAttachment(t.Context(), "in-1", leaseToken, "att-1", 6, true); !errors.Is(err, ErrAttachmentTooLarge) {
		t.Fatalf("expected ErrAttachmentTooLarge, got %v", err)
	}

	// Verify String() methods redact secrets.
	if strings.Contains((LeaseView{Token: leaseToken}).String(), leaseToken) {
		t.Fatal("LeaseView.String leaked token")
	}
	if strings.Contains((ResolvedModelConfig{APIKey: "sk-secret-999"}).String(), "sk-secret-999") {
		t.Fatal("ResolvedModelConfig.String leaked api key")
	}
}
