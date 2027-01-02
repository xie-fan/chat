package chatapi

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/http"
	"net/http/httptrace"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync/atomic"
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

type stubTimeoutNetErr struct {
	msg string
}

func (e stubTimeoutNetErr) Error() string   { return e.msg }
func (e stubTimeoutNetErr) Timeout() bool   { return true }
func (e stubTimeoutNetErr) Temporary() bool { return true }

func TestClientArtifactFetchTimeoutSeparationAndSlowResponse(t *testing.T) {
	const (
		svcToken   = "service-token-artifact-timeout-test-123456"
		leaseToken = "pat_lease_artifact_timeout_999"
	)

	// 1. Default and explicit timeout alignment: httpClient preserves cfg.HTTPTimeout (default 30s),
	//    while artifactHTTPClient uses max(timeout, 75s).
	defaultClient := NewClient("http://127.0.0.1:8080", svcToken, 0, nil)
	if defaultClient.httpClient.Timeout != 30*time.Second {
		t.Fatalf("default httpClient.Timeout = %v, want 30s", defaultClient.httpClient.Timeout)
	}
	if defaultClient.artifactHTTPClient.Timeout != defaultArtifactFetchTimeout {
		t.Fatalf("default artifactHTTPClient.Timeout = %v, want %v", defaultClient.artifactHTTPClient.Timeout, defaultArtifactFetchTimeout)
	}

	standardClient := NewClient("http://127.0.0.1:8080", svcToken, 5*time.Second, nil)
	if standardClient.httpClient.Timeout != 5*time.Second {
		t.Fatalf("httpClient.Timeout = %v, want 5s", standardClient.httpClient.Timeout)
	}
	if standardClient.artifactHTTPClient.Timeout != 75*time.Second {
		t.Fatalf("artifactHTTPClient.Timeout = %v, want 75s", standardClient.artifactHTTPClient.Timeout)
	}

	largeClient := NewClient("http://127.0.0.1:8080", svcToken, 90*time.Second, nil)
	if largeClient.httpClient.Timeout != 90*time.Second || largeClient.artifactHTTPClient.Timeout != 90*time.Second {
		t.Fatalf("timeouts = (%v, %v), want (90s, 90s)", largeClient.httpClient.Timeout, largeClient.artifactHTTPClient.Timeout)
	}

	standardClient.SetArtifactFetchTimeout(0)
	if standardClient.artifactHTTPClient.Timeout != defaultArtifactFetchTimeout {
		t.Fatalf("SetArtifactFetchTimeout(0) = %v, want %v", standardClient.artifactHTTPClient.Timeout, defaultArtifactFetchTimeout)
	}
	var nilClient *Client
	nilClient.SetArtifactFetchTimeout(10 * time.Millisecond)

	// 2. Slow response exceeding normal httpTimeout (40ms) fails on normal endpoints,
	//    while FetchTaskArtifact succeeds via artifactHTTPClient (250ms) and still rejects redirects.
	evilTarget := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer evilTarget.Close()

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{id}", func(w http.ResponseWriter, r *http.Request) {
		select {
		case <-time.After(110 * time.Millisecond):
		case <-r.Context().Done():
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"input_id":"in-1","owner_id":"owner-1","seq":1,"source_kind":"message","status":"running","attempt":1,"history_version":1,"last_history_seq":1,"compacted_through_seq":0}`))
	})
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/{tid}/artifacts/fetch", func(w http.ResponseWriter, r *http.Request) {
		if r.PathValue("tid") == "redirect-task" {
			http.Redirect(w, r, evilTarget.URL+"/steal", http.StatusTemporaryRedirect)
			return
		}
		select {
		case <-time.After(110 * time.Millisecond):
		case <-r.Context().Done():
			return
		}
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(HostArtifactUploadResp{
			ArtifactID:   "art-1",
			AttachmentID: "att-1",
			TaskID:       r.PathValue("tid"),
			FileName:     "build.log",
			MIME:         "text/plain",
			Size:         128,
			Source:       "on_demand",
		})
	})

	srv := httptest.NewServer(mux)
	defer srv.Close()

	client := NewClient(srv.URL, svcToken, 40*time.Millisecond, nil)
	client.SetArtifactFetchTimeout(300 * time.Millisecond)

	if _, err := client.GetInputStatus(t.Context(), "in-1", leaseToken); !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("GetInputStatus should time out at 40ms, got %v", err)
	}

	resp, err := client.FetchTaskArtifact(t.Context(), "in-1", leaseToken, "task-1", FetchTaskArtifactReq{
		Path:           "/work/build.log",
		ClientUploadID: "upload-1",
	})
	if err != nil {
		t.Fatalf("FetchTaskArtifact failed despite 300ms artifact timeout: %v", err)
	}
	if resp.ArtifactID != "art-1" || resp.AttachmentID != "att-1" {
		t.Fatalf("unexpected artifact response: %+v", resp)
	}

	if _, err := client.FetchTaskArtifact(t.Context(), "in-1", leaseToken, "redirect-task", FetchTaskArtifactReq{
		Path: "/work/build.log",
	}); !errors.Is(err, ErrRedirectRejected) {
		t.Fatalf("FetchTaskArtifact must reject redirects, got %v", err)
	}
}

func TestFetchTaskArtifactTimeoutErrorTraceableAndSanitized(t *testing.T) {
	const (
		svcToken   = "svc-token-artifact-secret-999"
		leaseToken = "pat_lease_artifact_secret_888"
		taskID     = "11111111-1111-1111-1111-111111111111"
	)

	t.Run("real HTTP client timeout preserves traceability without leaking base URL or tokens", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			select {
			case <-time.After(200 * time.Millisecond):
			case <-r.Context().Done():
			}
		}))
		defer srv.Close()

		parsedSrv, err := url.Parse(srv.URL)
		if err != nil {
			t.Fatalf("url.Parse: %v", err)
		}

		client := NewClient(srv.URL, svcToken, 5*time.Second, nil)
		client.SetArtifactFetchTimeout(35 * time.Millisecond)

		_, err = client.FetchTaskArtifact(t.Context(), "in-1", leaseToken, taskID, FetchTaskArtifactReq{
			Path:           "/work/slow.zip",
			ClientUploadID: "upload-slow-1",
		})
		if err == nil {
			t.Fatal("expected timeout error")
		}
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected errors.Is(err, context.DeadlineExceeded), got %v", err)
		}
		netErr, ok := errors.AsType[net.Error](err)
		if !ok || !netErr.Timeout() {
			t.Fatalf("expected net.Error with Timeout()=true, got %T (%v)", err, err)
		}
		msg := err.Error()
		if !strings.Contains(msg, "artifact fetch timeout") || !strings.Contains(msg, taskID) {
			t.Fatalf("timeout error missing traceable context: %s", msg)
		}
		for _, forbidden := range []string{srv.URL, parsedSrv.Host, svcToken, leaseToken} {
			if strings.Contains(msg, forbidden) {
				t.Fatalf("timeout error leaked %q: %s", forbidden, msg)
			}
		}
	})

	t.Run("net.Error timeout without DeadlineExceeded stays traceable and scrubbed", func(t *testing.T) {
		client := NewClient("https://internal.example:8443", svcToken, 5*time.Second, stubRoundTripper(func(*http.Request) (*http.Response, error) {
			return nil, &url.Error{
				Op:  "Post",
				URL: "https://svc:pw@internal.example:8443/internal/agent/inputs/in-1/tasks/" + taskID + "/artifacts/fetch?token=qsecret",
				Err: stubTimeoutNetErr{msg: "i/o timeout with Bearer raw-tok and " + svcToken + " and " + leaseToken},
			}
		}))

		_, err := client.FetchTaskArtifact(t.Context(), "in-1", leaseToken, taskID, FetchTaskArtifactReq{Path: "/work/a.bin"})
		if err == nil {
			t.Fatal("expected timeout error")
		}
		netErr, ok := errors.AsType[net.Error](err)
		if !ok || !netErr.Timeout() {
			t.Fatalf("expected net.Error with Timeout()=true, got %T (%v)", err, err)
		}
		if errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("non-deadline net.Error should not falsely match context.DeadlineExceeded: %v", err)
		}
		msg := err.Error()
		if !strings.Contains(msg, "artifact fetch timeout") || !strings.Contains(msg, taskID) {
			t.Fatalf("timeout error missing traceable context: %s", msg)
		}
		for _, forbidden := range []string{"internal.example:8443", "svc:pw", "qsecret", "raw-tok", svcToken, leaseToken} {
			if strings.Contains(msg, forbidden) {
				t.Fatalf("timeout error leaked %q: %s", forbidden, msg)
			}
		}
	})
}

func TestClientSharedTransportPoolAndKeepAliveBodyDrain(t *testing.T) {
	client := NewClient("http://127.0.0.1:8080", "svc-token-pool-test-123456", 5*time.Second, nil)
	tr, ok := client.httpClient.Transport.(*http.Transport)
	if !ok || tr == nil {
		t.Fatalf("expected cloned *http.Transport, got %T", client.httpClient.Transport)
	}
	if client.artifactHTTPClient.Transport != client.httpClient.Transport {
		t.Fatal("expected httpClient and artifactHTTPClient to share the same transport")
	}
	if tr.MaxIdleConns != 128 || tr.MaxIdleConnsPerHost != 32 || tr.IdleConnTimeout != 90*time.Second {
		t.Fatalf("unexpected pool settings: MaxIdleConns=%d MaxIdleConnsPerHost=%d IdleConnTimeout=%v",
			tr.MaxIdleConns, tr.MaxIdleConnsPerHost, tr.IdleConnTimeout)
	}

	mux := http.NewServeMux()
	mux.HandleFunc("GET /internal/agent/inputs/{id}", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		// Trailing whitespace beyond the JSON object tests post-Decode body drain for keep-alive reuse.
		_, _ = w.Write([]byte(`{"input_id":"in-1","owner_id":"owner-1","seq":1,"source_kind":"message","status":"running","attempt":1,"history_version":1,"last_history_seq":1,"compacted_through_seq":0}` + "\n   \n"))
	})
	mux.HandleFunc("POST /internal/agent/inputs/{id}/tasks/{tid}/artifacts/fetch", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusBadRequest)
		_, _ = w.Write([]byte(`{"code":"invalid_path","error":"bad path"}` + strings.Repeat(" ", 128)))
	})
	srv := httptest.NewServer(mux)
	defer srv.Close()

	pooled := NewClient(srv.URL, "svc-token-pool-test-123456", 5*time.Second, nil)
	var newConns atomic.Int32
	trace := &httptrace.ClientTrace{
		GotConn: func(info httptrace.GotConnInfo) {
			if !info.Reused {
				newConns.Add(1)
			}
		},
	}
	ctx := httptrace.WithClientTrace(t.Context(), trace)

	for range 3 {
		if _, err := pooled.GetInputStatus(ctx, "in-1", "lease-1"); err != nil {
			t.Fatalf("GetInputStatus: %v", err)
		}
	}
	// Error path and subsequent artifact call should also reuse the pooled connection.
	if _, err := pooled.FetchTaskArtifact(ctx, "in-1", "lease-1", "task-1", FetchTaskArtifactReq{Path: "/bad"}); err == nil {
		t.Fatal("expected 400 error")
	}
	if _, err := pooled.GetInputStatus(ctx, "in-1", "lease-1"); err != nil {
		t.Fatalf("GetInputStatus after error: %v", err)
	}
	if got := newConns.Load(); got != 1 {
		t.Fatalf("expected 1 TCP connection reused across 5 calls, got %d new connections", got)
	}
}

func TestParseContentDispositionFilenameRFC5987(t *testing.T) {
	for _, tc := range []struct {
		name   string
		header string
		want   string
	}{
		{
			name:   "preserves literal plus in RFC 5987",
			header: `attachment; filename="fallback.txt"; filename*=UTF-8''a+b.txt`,
			want:   "a+b.txt",
		},
		{
			name:   "preserves percent-encoded plus and spaces",
			header: `attachment; filename="fallback.txt"; filename*=UTF-8''c%2B%2B%20notes+v1.txt`,
			want:   "c++ notes+v1.txt",
		},
		{
			name:   "non-ASCII Turkish I-dot before case-insensitive FILENAME*",
			header: `attachment; filename="İ.txt"; FILENAME*=utf-8'zh-CN'%E6%B5%8B%E8%AF%95+1.txt`,
			want:   "测试+1.txt",
		},
		{
			name:   "direct RFC 5987 with plus",
			header: `attachment; filename*=UTF-8''a+b.txt`,
			want:   "a+b.txt",
		},
		{
			name:   "plain filename",
			header: `attachment; filename="report.pdf"`,
			want:   "report.pdf",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := parseContentDispositionFilename(tc.header); got != tc.want {
				t.Errorf("parseContentDispositionFilename(%q) = %q, want %q", tc.header, got, tc.want)
			}
		})
	}
}
