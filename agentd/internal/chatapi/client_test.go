package chatapi

import (
	"context"
	"errors"
	"net/http"
	"net/http/httptest"
	"net/url"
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

func TestGetInputStatusLeaseMatches(t *testing.T) {
	const activeLease = "pat_lease_active_123456"
	const otherLease = "pat_lease_other_987654"

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{id}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		tok := r.Header.Get(LeaseTokenHeader)
		switch tok {
		case "":
			_, _ = w.Write([]byte(`{"input_id":"in-1","owner_id":"owner-1","seq":1,"source_kind":"message","status":"done","attempt":1,"history_version":2,"last_history_seq":2,"compacted_through_seq":0}`))
		case activeLease:
			_, _ = w.Write([]byte(`{"input_id":"in-1","owner_id":"owner-1","seq":1,"source_kind":"message","status":"done","attempt":1,"history_version":2,"last_history_seq":2,"compacted_through_seq":0,"lease_matches":true}`))
		default:
			_, _ = w.Write([]byte(`{"input_id":"in-1","owner_id":"owner-1","seq":1,"source_kind":"message","status":"done","attempt":1,"history_version":2,"last_history_seq":2,"compacted_through_seq":0,"lease_matches":false}`))
		}
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := NewClient(srv.URL, "svc-tok-1234", 5*time.Second, nil)

	omitted, err := client.GetInputStatus(t.Context(), "in-1", "")
	if err != nil {
		t.Fatalf("GetInputStatus without lease: %v", err)
	}
	if omitted.LeaseMatches != nil {
		t.Fatalf("expected nil LeaseMatches when lease token omitted, got %v", *omitted.LeaseMatches)
	}

	matched, err := client.GetInputStatus(t.Context(), "in-1", activeLease)
	if err != nil {
		t.Fatalf("GetInputStatus with active lease: %v", err)
	}
	if matched.LeaseMatches == nil || !*matched.LeaseMatches {
		t.Fatalf("expected LeaseMatches=true, got %v", matched.LeaseMatches)
	}

	mismatched, err := client.GetInputStatus(t.Context(), "in-1", otherLease)
	if err != nil {
		t.Fatalf("GetInputStatus with other lease: %v", err)
	}
	if mismatched.LeaseMatches == nil || *mismatched.LeaseMatches {
		t.Fatalf("expected LeaseMatches=false, got %v", mismatched.LeaseMatches)
	}
}

type stubRoundTripper func(*http.Request) (*http.Response, error)

func (f stubRoundTripper) RoundTrip(r *http.Request) (*http.Response, error) {
	return f(r)
}

func TestSanitizeTransportErrRedactsSecretsAndURLs(t *testing.T) {
	const (
		svcToken   = "svc-token-secret-xyz"
		leaseToken = "lease/token+secret=999"
	)

	t.Run("doJSON scrubs url.Error URL and inner Err", func(t *testing.T) {
		client := NewClient("http://internal.local:8080", svcToken, 5*time.Second, stubRoundTripper(func(*http.Request) (*http.Response, error) {
			return nil, &url.Error{
				Op:  "Post",
				URL: "https://svc:pw@internal.local:8080/internal/agent/inputs/in-1/finish?token=qtok&safe=1",
				Err: errors.New("dial tcp: Authorization: Bearer raw-bearer and " + svcToken + " and " + leaseToken + " at https://u:p@other.local?api_key=innerkey"),
			}
		}))

		_, err := client.Finish(t.Context(), "in-1", leaseToken, FinishReq{BaseHistoryVersion: 1})
		if err == nil {
			t.Fatal("expected error")
		}
		msg := err.Error()
		for _, forbidden := range []string{"svc:pw", "qtok", "raw-bearer", svcToken, leaseToken, "u:p", "innerkey"} {
			if strings.Contains(msg, forbidden) {
				t.Fatalf("error leaked %q: %s", forbidden, msg)
			}
		}
		for _, keep := range []string{"chatapi:", "https://[REDACTED]@internal.local:8080", "token=[REDACTED]", "safe=1", "Bearer [REDACTED]"} {
			if !strings.Contains(msg, keep) {
				t.Fatalf("error missing %q: %s", keep, msg)
			}
		}
		urlErr, ok := errors.AsType[*url.Error](err)
		if !ok {
			t.Fatalf("expected wrapped *url.Error, got %T", err)
		}
		if strings.Contains(urlErr.URL, "svc:pw") || strings.Contains(urlErr.Err.Error(), leaseToken) {
			t.Fatalf("wrapped *url.Error still leaked secrets: %+v", urlErr)
		}
	})

	t.Run("DownloadAttachment passes leaseToken and scrubs query-escaped tokens", func(t *testing.T) {
		client := NewClient("http://internal.local:8080", svcToken, 5*time.Second, stubRoundTripper(func(*http.Request) (*http.Response, error) {
			return nil, &url.Error{
				Op:  "Get",
				URL: "https://user:pass@internal.local/att?sig=secret-sig",
				Err: errors.New("upstream rejected lease=" + url.QueryEscape(leaseToken) + " bearer=" + "Bearer inline-tok"),
			}
		}))

		_, err := client.DownloadAttachment(t.Context(), "in-1", leaseToken, "att-1", 1024, true)
		if err == nil {
			t.Fatal("expected error")
		}
		msg := err.Error()
		for _, forbidden := range []string{"user:pass", "secret-sig", url.QueryEscape(leaseToken), "inline-tok"} {
			if strings.Contains(msg, forbidden) {
				t.Fatalf("download error leaked %q: %s", forbidden, msg)
			}
		}
	})

	t.Run("DeadlineExceeded wrapped in url.Error preserves errors.Is and scrubs URL", func(t *testing.T) {
		client := NewClient("http://internal.local:8080", svcToken, 5*time.Second, stubRoundTripper(func(*http.Request) (*http.Response, error) {
			return nil, &url.Error{
				Op:  "Get",
				URL: "https://user:pass@internal.local/status?token=secret-tok",
				Err: context.DeadlineExceeded,
			}
		}))

		_, err := client.GetInputStatus(t.Context(), "in-1", leaseToken)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected errors.Is(err, context.DeadlineExceeded), got %v", err)
		}
		if strings.Contains(err.Error(), "user:pass") || strings.Contains(err.Error(), "secret-tok") {
			t.Fatalf("deadline error leaked URL credentials: %s", err.Error())
		}
	})
}
