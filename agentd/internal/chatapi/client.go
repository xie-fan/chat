package chatapi

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"mime"
	"net"
	"net/http"
	"net/url"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"time"
)

const (
	maxErrorBodyBytes           = 64 << 10
	maxResponseDrainBytes       = 4096
	defaultContextLimit         = 5000
	defaultHTTPTimeout          = 30 * time.Second
	defaultArtifactFetchTimeout = 75 * time.Second
	defaultMaxIdleConns         = 128
	defaultMaxIdleConnsPerHost  = 32
	defaultIdleConnTimeout      = 90 * time.Second
)

var (
	// ErrRedirectRejected is returned when the internal server responds with any redirect.
	ErrRedirectRejected = errors.New("chatapi: redirect rejected to protect service credentials")
	// ErrAttachmentTooLarge is returned when an attachment exceeds the configured byte cap.
	ErrAttachmentTooLarge = errors.New("chatapi: attachment exceeds size limit")

	urlUserinfoRegexp       = regexp.MustCompile(`([a-zA-Z][a-zA-Z0-9+.-]*://)([^\s/?#@"'<>]+)(@)`)
	urlSensitiveQueryRegexp = regexp.MustCompile(`(?i)([?&])(key|api_key|apikey|token|access_token|secret|auth|sig|signature|x-goog-api-key|x-api-key)=(?:\[REDACTED\]|[^\s&#"'\}\],\)]+)`)
	bearerTokenRegexp       = regexp.MustCompile(`(?i)\bBearer[ \t]+(?:\[REDACTED\]|[^\s"'\}\],\)]+)`)
)

// APIError represents an HTTP error returned by the Rust internal personal-agent API.
type APIError struct {
	StatusCode int
	Code       string
	Message    string
}

func (e *APIError) Error() string {
	if e == nil {
		return "<nil>"
	}
	if e.Code != "" {
		return fmt.Sprintf("chatapi error (status=%d, code=%s): %s", e.StatusCode, e.Code, e.Message)
	}
	return fmt.Sprintf("chatapi error (status=%d): %s", e.StatusCode, e.Message)
}

// IsLeaseLost reports whether this error indicates the current input lease is no longer valid.
func (e *APIError) IsLeaseLost() bool {
	if e == nil || e.StatusCode != http.StatusConflict {
		return false
	}
	switch e.Code {
	case "lease_superseded",
		"lease_expired",
		"lease_stale_instance",
		"lease_stale_epoch",
		"lease_not_active",
		"agent_disabled",
		"history_version_conflict",
		"already_finished":
		return true
	default:
		return false
	}
}

// IsTransient reports whether the error is retryable (e.g. 5xx or 503 maintenance mode).
func (e *APIError) IsTransient() bool {
	if e == nil {
		return false
	}
	return e.StatusCode == http.StatusTooManyRequests || e.StatusCode >= http.StatusInternalServerError
}

// IsLeaseLostError checks whether err wraps a lease-invalidating APIError.
func IsLeaseLostError(err error) bool {
	if apiErr, ok := errors.AsType[*APIError](err); ok {
		return apiErr.IsLeaseLost()
	}
	return false
}

// IsNotFoundError checks whether err wraps a 404 APIError.
func IsNotFoundError(err error) bool {
	if apiErr, ok := errors.AsType[*APIError](err); ok {
		return apiErr.StatusCode == http.StatusNotFound
	}
	return false
}

// Client talks to Rust's /internal/agent/* endpoints over the internal network.
type Client struct {
	baseURL            string
	serviceToken       string
	httpClient         *http.Client
	artifactHTTPClient *http.Client
}

// NewClient creates an internal API client that rejects all HTTP redirects so
// service and lease tokens are never leaked to another origin.
func NewClient(baseURL, serviceToken string, timeout time.Duration, transport http.RoundTripper) *Client {
	if timeout <= 0 {
		timeout = defaultHTTPTimeout
	}
	if transport == nil {
		if dt, ok := http.DefaultTransport.(*http.Transport); ok && dt != nil {
			cloned := dt.Clone()
			cloned.MaxIdleConns = defaultMaxIdleConns
			cloned.MaxIdleConnsPerHost = defaultMaxIdleConnsPerHost
			cloned.IdleConnTimeout = defaultIdleConnTimeout
			transport = cloned
		} else {
			transport = &http.Transport{
				Proxy:                 http.ProxyFromEnvironment,
				MaxIdleConns:          defaultMaxIdleConns,
				MaxIdleConnsPerHost:   defaultMaxIdleConnsPerHost,
				IdleConnTimeout:       defaultIdleConnTimeout,
				TLSHandshakeTimeout:   10 * time.Second,
				ExpectContinueTimeout: 1 * time.Second,
			}
		}
	}
	checkRedirect := func(*http.Request, []*http.Request) error {
		return ErrRedirectRejected
	}
	hc := &http.Client{
		Timeout:       timeout,
		Transport:     transport,
		CheckRedirect: checkRedirect,
	}
	artifactHC := &http.Client{
		Timeout:       max(timeout, defaultArtifactFetchTimeout),
		Transport:     transport,
		CheckRedirect: checkRedirect,
	}
	return &Client{
		baseURL:            strings.TrimRight(strings.TrimSpace(baseURL), "/"),
		serviceToken:       strings.TrimSpace(serviceToken),
		httpClient:         hc,
		artifactHTTPClient: artifactHC,
	}
}

// SetArtifactFetchTimeout overrides the HTTP timeout used by FetchTaskArtifact.
// Intended for deterministic tests; if d <= 0, defaultArtifactFetchTimeout is used.
func (c *Client) SetArtifactFetchTimeout(d time.Duration) {
	if c == nil {
		return
	}
	if d <= 0 {
		d = defaultArtifactFetchTimeout
	}
	base := c.artifactHTTPClient
	if base == nil {
		base = c.httpClient
	}
	var transport http.RoundTripper
	checkRedirect := func(*http.Request, []*http.Request) error {
		return ErrRedirectRejected
	}
	if base != nil {
		transport = base.Transport
		if base.CheckRedirect != nil {
			checkRedirect = base.CheckRedirect
		}
	}
	c.artifactHTTPClient = &http.Client{
		Timeout:       d,
		Transport:     transport,
		CheckRedirect: checkRedirect,
	}
}

// Claim calls POST /internal/agent/claim.
func (c *Client) Claim(ctx context.Context, req ClaimReq) (ClaimResp, error) {
	var resp ClaimResp
	err := c.doJSON(ctx, http.MethodPost, "/internal/agent/claim", "", req, &resp)
	return resp, err
}

// GetInputStatus calls GET /internal/agent/inputs/{input_id}.
// When leaseToken is non-empty, it sends x-agent-lease-token so the server evaluates lease_matches.
func (c *Client) GetInputStatus(ctx context.Context, inputID, leaseToken string) (InputStatusResp, error) {
	var resp InputStatusResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID)
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// Renew calls POST /internal/agent/inputs/{input_id}/renew.
func (c *Client) Renew(ctx context.Context, inputID, leaseToken string, ttlSecs uint64) (RenewResp, error) {
	var resp RenewResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/renew"
	err := c.doJSON(ctx, http.MethodPost, path, leaseToken, RenewReq{LeaseTTLSecs: ttlSecs}, &resp)
	return resp, err
}

// GetContext calls GET /internal/agent/inputs/{input_id}/context.
func (c *Client) GetContext(ctx context.Context, inputID, leaseToken string, afterSeq int64, fromCheckpoint bool, limit int) (ContextResp, error) {
	q := url.Values{}
	if afterSeq > 0 {
		q.Set("after_seq", strconv.FormatInt(afterSeq, 10))
	}
	if fromCheckpoint {
		q.Set("from_checkpoint", "true")
	}
	if limit > 0 {
		q.Set("limit", strconv.Itoa(limit))
	}
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/context"
	if encoded := q.Encode(); encoded != "" {
		path += "?" + encoded
	}
	var resp ContextResp
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// LoadFullContext paginates GET /context to retrieve the full lossless history archive and latest checkpoint.
func (c *Client) LoadFullContext(ctx context.Context, inputID, leaseToken string) (ContextResp, error) {
	first, err := c.GetContext(ctx, inputID, leaseToken, 0, false, defaultContextLimit)
	if err != nil {
		return ContextResp{}, err
	}
	if len(first.Records) < defaultContextLimit {
		return first, nil
	}
	afterSeq := first.Records[len(first.Records)-1].Seq
	for afterSeq < first.LastHistorySeq {
		page, err := c.GetContext(ctx, inputID, leaseToken, afterSeq, false, defaultContextLimit)
		if err != nil {
			return ContextResp{}, err
		}
		if len(page.Records) == 0 {
			break
		}
		first.Records = append(first.Records, page.Records...)
		nextSeq := page.Records[len(page.Records)-1].Seq
		if nextSeq <= afterSeq || len(page.Records) < defaultContextLimit {
			break
		}
		afterSeq = nextSeq
	}
	return first, nil
}

// SearchMessages calls GET /internal/agent/inputs/{input_id}/messages/search.
func (c *Client) SearchMessages(ctx context.Context, inputID, leaseToken string, params SearchMessagesParams) (InternalMessagesPage, error) {
	q := url.Values{}
	if s := strings.TrimSpace(params.Query); s != "" {
		q.Set("q", s)
	}
	if s := strings.TrimSpace(params.ConversationID); s != "" {
		q.Set("conversation_id", s)
	}
	if s := strings.TrimSpace(params.SenderID); s != "" {
		q.Set("sender_id", s)
	}
	if s := strings.TrimSpace(params.Kind); s != "" {
		q.Set("kind", s)
	}
	if s := strings.TrimSpace(params.From); s != "" {
		q.Set("from", s)
	}
	if s := strings.TrimSpace(params.To); s != "" {
		q.Set("to", s)
	}
	if s := strings.TrimSpace(params.Before); s != "" {
		q.Set("before", s)
	}
	if s := strings.TrimSpace(params.BeforeID); s != "" {
		q.Set("before_id", s)
	}
	if params.Limit > 0 {
		q.Set("limit", strconv.Itoa(params.Limit))
	}
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/messages/search"
	if encoded := q.Encode(); encoded != "" {
		path += "?" + encoded
	}
	var resp InternalMessagesPage
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// GetMessage calls GET /internal/agent/inputs/{input_id}/messages/{message_id}.
func (c *Client) GetMessage(ctx context.Context, inputID, leaseToken, messageID string, includeRecord bool) (InternalMessageView, error) {
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/messages/" + url.PathEscape(messageID)
	if includeRecord {
		path += "?include_record=1"
	}
	var resp InternalMessageView
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// SaveTranscript calls PUT /internal/agent/inputs/{input_id}/messages/{message_id}/transcript.
func (c *Client) SaveTranscript(ctx context.Context, inputID, leaseToken, messageID string, req SaveTranscriptReq) (TranscriptView, error) {
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/messages/" + url.PathEscape(messageID) + "/transcript"
	var resp TranscriptView
	err := c.doJSON(ctx, http.MethodPut, path, leaseToken, req, &resp)
	return resp, err
}

// DownloadAttachment calls GET /internal/agent/inputs/{input_id}/attachments/{attachment_id}
// with a hard byte limit. If rejectOversize is true, attachments larger than maxBytes return ErrAttachmentTooLarge.
func (c *Client) DownloadAttachment(ctx context.Context, inputID, leaseToken, attachmentID string, maxBytes int64, rejectOversize bool) (DownloadedAttachment, error) {
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/attachments/" + url.PathEscape(attachmentID)
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, c.baseURL+path, nil)
	if err != nil {
		return DownloadedAttachment{}, c.sanitizeTransportErr("create download request", err, leaseToken)
	}
	c.applyAuth(req, leaseToken)

	resp, err := c.httpClient.Do(req)
	if err != nil {
		return DownloadedAttachment{}, c.sanitizeTransportErr("download attachment", err, leaseToken)
	}
	defer resp.Body.Close()

	if resp.StatusCode >= http.StatusBadRequest {
		return DownloadedAttachment{}, parseAPIError(resp)
	}

	if maxBytes <= 0 {
		maxBytes = 10 << 20
	}
	if rejectOversize && resp.ContentLength > maxBytes {
		return DownloadedAttachment{}, fmt.Errorf("%w: content length %d exceeds limit %d", ErrAttachmentTooLarge, resp.ContentLength, maxBytes)
	}

	data, err := io.ReadAll(io.LimitReader(resp.Body, maxBytes+1))
	if err != nil {
		return DownloadedAttachment{}, c.sanitizeTransportErr("read attachment body", err, leaseToken)
	}
	truncated := false
	if int64(len(data)) > maxBytes {
		if rejectOversize {
			return DownloadedAttachment{}, fmt.Errorf("%w: size exceeds limit %d", ErrAttachmentTooLarge, maxBytes)
		}
		data = data[:maxBytes]
		truncated = true
	}

	return DownloadedAttachment{
		Data:        data,
		ContentType: strings.TrimSpace(resp.Header.Get("Content-Type")),
		FileName:    parseContentDispositionFilename(resp.Header.Get("Content-Disposition")),
		Truncated:   truncated,
	}, nil
}

// Finish calls POST /internal/agent/inputs/{input_id}/finish.
func (c *Client) Finish(ctx context.Context, inputID, leaseToken string, req FinishReq) (FinishResp, error) {
	if req.HistoryAppend == nil {
		req.HistoryAppend = []HistoryRecordIn{}
	}
	var resp FinishResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/finish"
	err := c.doJSON(ctx, http.MethodPost, path, leaseToken, req, &resp)
	return resp, err
}

// Fail calls POST /internal/agent/inputs/{input_id}/fail.
func (c *Client) Fail(ctx context.Context, inputID, leaseToken string, req FailReq) (FailResp, error) {
	var resp FailResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/fail"
	err := c.doJSON(ctx, http.MethodPost, path, leaseToken, req, &resp)
	return resp, err
}

// ListHosts calls GET /internal/agent/inputs/{input_id}/hosts.
func (c *Client) ListHosts(ctx context.Context, inputID, leaseToken string, refresh bool) ([]PersonalAgentHostView, error) {
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/hosts"
	if refresh {
		path += "?refresh=1"
	}
	var resp []PersonalAgentHostView
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// OperateTask calls POST /internal/agent/inputs/{input_id}/tasks/operate.
func (c *Client) OperateTask(ctx context.Context, inputID, leaseToken string, req OperateTaskReq) (OperateTaskResp, error) {
	var resp OperateTaskResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/tasks/operate"
	err := c.doJSON(ctx, http.MethodPost, path, leaseToken, req, &resp)
	return resp, err
}

// ReconcileTaskOperation calls POST /internal/agent/inputs/{input_id}/tasks/reconcile
// for a single verifiable offline_reconnect operation bound to the active device_event turn.
func (c *Client) ReconcileTaskOperation(ctx context.Context, inputID, leaseToken string, req ReconcileOperationReq) (OperateTaskResp, error) {
	var resp OperateTaskResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/tasks/reconcile"
	err := c.doJSON(ctx, http.MethodPost, path, leaseToken, req, &resp)
	return resp, err
}

// ListTasks calls GET /internal/agent/inputs/{input_id}/tasks.
func (c *Client) ListTasks(ctx context.Context, inputID, leaseToken string, params ListTasksParams) (InternalTasksListResp, error) {
	q := url.Values{}
	if s := strings.TrimSpace(params.Status); s != "" {
		q.Set("status", s)
	}
	if s := strings.TrimSpace(params.HostID); s != "" {
		q.Set("host_id", s)
	}
	if s := strings.TrimSpace(params.MessageID); s != "" {
		q.Set("message_id", s)
	}
	if params.CurrentInputOnly {
		q.Set("current_input_only", "1")
	}
	if params.Limit > 0 {
		q.Set("limit", strconv.Itoa(params.Limit))
	}
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/tasks"
	if encoded := q.Encode(); encoded != "" {
		path += "?" + encoded
	}
	var resp InternalTasksListResp
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// GetTask calls GET /internal/agent/inputs/{input_id}/tasks/{task_id}.
func (c *Client) GetTask(ctx context.Context, inputID, leaseToken, taskID string) (TaskView, error) {
	var resp TaskView
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/tasks/" + url.PathEscape(taskID)
	err := c.doJSON(ctx, http.MethodGet, path, leaseToken, nil, &resp)
	return resp, err
}

// FetchTaskArtifact calls POST /internal/agent/inputs/{input_id}/tasks/{task_id}/artifacts/fetch
// to request an authorized host to upload a verified local artifact file for the bound task.
func (c *Client) FetchTaskArtifact(ctx context.Context, inputID, leaseToken, taskID string, req FetchTaskArtifactReq) (HostArtifactUploadResp, error) {
	var resp HostArtifactUploadResp
	path := "/internal/agent/inputs/" + url.PathEscape(inputID) + "/tasks/" + url.PathEscape(taskID) + "/artifacts/fetch"
	hc := c.artifactHTTPClient
	if hc == nil {
		hc = c.httpClient
	}
	err := c.doJSONWithClient(ctx, hc, http.MethodPost, path, leaseToken, req, &resp)
	if err != nil {
		return resp, c.sanitizeArtifactErr(err, taskID, hc, leaseToken)
	}
	return resp, nil
}

func (c *Client) doJSON(ctx context.Context, method, path, leaseToken string, body any, out any) error {
	return c.doJSONWithClient(ctx, c.httpClient, method, path, leaseToken, body, out)
}

func (c *Client) doJSONWithClient(ctx context.Context, hc *http.Client, method, path, leaseToken string, body any, out any) error {
	if hc == nil {
		hc = c.httpClient
	}
	var reader io.Reader
	if body != nil {
		raw, err := json.Marshal(body)
		if err != nil {
			return fmt.Errorf("chatapi: marshal %s %s: %w", method, path, err)
		}
		reader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, c.baseURL+path, reader)
	if err != nil {
		return c.sanitizeTransportErr("create "+method+" "+path, err, leaseToken)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	req.Header.Set("Accept", "application/json")
	c.applyAuth(req, leaseToken)

	resp, err := hc.Do(req)
	if err != nil {
		return c.sanitizeTransportErr(method+" "+path, err, leaseToken)
	}
	defer resp.Body.Close()

	if resp.StatusCode >= http.StatusBadRequest {
		return parseAPIError(resp)
	}
	if out != nil {
		if err := json.NewDecoder(resp.Body).Decode(out); err != nil {
			_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, maxResponseDrainBytes))
			return fmt.Errorf("chatapi: decode %s %s (status=%d): %w", method, path, resp.StatusCode, err)
		}
	}
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, maxResponseDrainBytes))
	return nil
}

func (c *Client) applyAuth(req *http.Request, leaseToken string) {
	if c.serviceToken != "" {
		req.Header.Set("Authorization", "Bearer "+c.serviceToken)
	}
	if leaseToken != "" {
		req.Header.Set(LeaseTokenHeader, leaseToken)
	}
}

type sanitizedInnerErr struct {
	msg       string
	timeout   bool
	temporary bool
	deadline  bool
}

func (e sanitizedInnerErr) Error() string   { return e.msg }
func (e sanitizedInnerErr) Timeout() bool   { return e.timeout }
func (e sanitizedInnerErr) Temporary() bool { return e.temporary || e.timeout }
func (e sanitizedInnerErr) Unwrap() error {
	if e.deadline {
		return context.DeadlineExceeded
	}
	return nil
}

func isTimeoutError(err error) bool {
	if errors.Is(err, context.DeadlineExceeded) {
		return true
	}
	if netErr, ok := errors.AsType[net.Error](err); ok && netErr.Timeout() {
		return true
	}
	return false
}

func (c *Client) sanitizeArtifactErr(err error, taskID string, hc *http.Client, extraTokens ...string) error {
	if _, ok := errors.AsType[*APIError](err); ok {
		return err
	}
	if errors.Is(err, ErrRedirectRejected) {
		return fmt.Errorf("chatapi: artifact fetch (task_id=%s): %w", taskID, ErrRedirectRejected)
	}
	if errors.Is(err, context.Canceled) {
		return fmt.Errorf("chatapi: artifact fetch canceled (task_id=%s): %w", taskID, context.Canceled)
	}
	if isTimeoutError(err) {
		var detail string
		if urlErr, ok := errors.AsType[*url.Error](err); ok && urlErr.Err != nil {
			detail = c.scrubBaseURLAndSecrets(urlErr.Err.Error(), extraTokens...)
		} else {
			detail = c.scrubBaseURLAndSecrets(err.Error(), extraTokens...)
		}
		if detail == "" {
			detail = context.DeadlineExceeded.Error()
		}
		var clientTimeout time.Duration
		if hc != nil {
			clientTimeout = hc.Timeout
		}
		var msg string
		if clientTimeout > 0 {
			msg = fmt.Sprintf("chatapi: artifact fetch timeout (task_id=%s, timeout=%s): %s", taskID, clientTimeout, detail)
		} else {
			msg = fmt.Sprintf("chatapi: artifact fetch timeout (task_id=%s): %s", taskID, detail)
		}
		return sanitizedInnerErr{
			msg:      msg,
			timeout:  true,
			deadline: errors.Is(err, context.DeadlineExceeded),
		}
	}
	return errors.New("chatapi: artifact fetch (task_id=" + taskID + "): " + c.scrubBaseURLAndSecrets(err.Error(), extraTokens...))
}

func (c *Client) scrubBaseURLAndSecrets(text string, extraTokens ...string) string {
	out := c.scrubSecrets(text, extraTokens...)
	if out == "" || c.baseURL == "" {
		return out
	}
	out = strings.ReplaceAll(out, c.baseURL, "")
	if parsed, err := url.Parse(c.baseURL); err == nil && parsed.Host != "" {
		if parsed.Scheme != "" {
			out = strings.ReplaceAll(out, parsed.Scheme+"://[REDACTED]@"+parsed.Host, "")
			out = strings.ReplaceAll(out, parsed.Scheme+"://"+parsed.Host, "")
		}
		out = strings.ReplaceAll(out, parsed.Host, "[REDACTED_HOST]")
	}
	return out
}

func (c *Client) sanitizeTransportErr(op string, err error, extraTokens ...string) error {
	if errors.Is(err, ErrRedirectRejected) {
		return fmt.Errorf("chatapi: %s: %w", op, ErrRedirectRejected)
	}
	if errors.Is(err, context.Canceled) {
		if err == context.Canceled {
			return err
		}
		if urlErr, ok := errors.AsType[*url.Error](err); ok {
			return fmt.Errorf("chatapi: %s: %w", op, &url.Error{
				Op:  c.scrubSecrets(urlErr.Op, extraTokens...),
				URL: c.scrubSecrets(urlErr.URL, extraTokens...),
				Err: context.Canceled,
			})
		}
		return fmt.Errorf("chatapi: %s (%s): %w", op, c.scrubSecrets(err.Error(), extraTokens...), context.Canceled)
	}
	if errors.Is(err, context.DeadlineExceeded) {
		if urlErr, ok := errors.AsType[*url.Error](err); ok {
			cleanInnerMsg := context.DeadlineExceeded.Error()
			if urlErr.Err != nil {
				if msg := c.scrubSecrets(urlErr.Err.Error(), extraTokens...); msg != "" {
					cleanInnerMsg = msg
				}
			}
			return fmt.Errorf("chatapi: %s: %w", op, &url.Error{
				Op:  c.scrubSecrets(urlErr.Op, extraTokens...),
				URL: c.scrubSecrets(urlErr.URL, extraTokens...),
				Err: sanitizedInnerErr{msg: cleanInnerMsg, timeout: true, deadline: true},
			})
		}
		if err == context.DeadlineExceeded {
			return fmt.Errorf("chatapi: %s: %w", op, sanitizedInnerErr{
				msg:      context.DeadlineExceeded.Error(),
				timeout:  true,
				deadline: true,
			})
		}
		return fmt.Errorf("chatapi: %s: %w", op, sanitizedInnerErr{
			msg:      c.scrubSecrets(err.Error(), extraTokens...),
			timeout:  true,
			deadline: true,
		})
	}
	if urlErr, ok := errors.AsType[*url.Error](err); ok {
		cleanInnerMsg := ""
		if urlErr.Err != nil {
			cleanInnerMsg = c.scrubSecrets(urlErr.Err.Error(), extraTokens...)
		}
		cleanURLErr := &url.Error{
			Op:  c.scrubSecrets(urlErr.Op, extraTokens...),
			URL: c.scrubSecrets(urlErr.URL, extraTokens...),
			Err: sanitizedInnerErr{msg: cleanInnerMsg, timeout: urlErr.Timeout()},
		}
		return fmt.Errorf("chatapi: %s: %w", op, cleanURLErr)
	}
	if netErr, ok := errors.AsType[net.Error](err); ok && netErr.Timeout() {
		return fmt.Errorf("chatapi: %s: %w", op, sanitizedInnerErr{
			msg:     c.scrubSecrets(err.Error(), extraTokens...),
			timeout: true,
		})
	}
	return errors.New("chatapi: " + op + ": " + c.scrubSecrets(err.Error(), extraTokens...))
}

func (c *Client) scrubSecrets(text string, extraTokens ...string) string {
	if text == "" {
		return ""
	}
	out := urlUserinfoRegexp.ReplaceAllString(text, "${1}[REDACTED]${3}")
	out = urlSensitiveQueryRegexp.ReplaceAllString(out, "${1}${2}=[REDACTED]")
	out = bearerTokenRegexp.ReplaceAllString(out, "Bearer [REDACTED]")

	seen := make(map[string]struct{}, (len(extraTokens)+1)*3)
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
	addRawSecret := func(raw string) {
		s := strings.TrimSpace(raw)
		if len(s) < 4 {
			return
		}
		addNeedle(s)
		addNeedle(url.QueryEscape(s))
		addNeedle(url.PathEscape(s))
	}
	addRawSecret(c.serviceToken)
	for _, tok := range extraTokens {
		addRawSecret(tok)
	}
	slices.SortFunc(needles, func(a, b string) int {
		if d := cmp.Compare(len(b), len(a)); d != 0 {
			return d
		}
		return cmp.Compare(a, b)
	})
	for _, s := range needles {
		out = strings.ReplaceAll(out, s, "[REDACTED]")
	}
	return out
}

func parseAPIError(resp *http.Response) error {
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, maxErrorBodyBytes))
	_, _ = io.Copy(io.Discard, io.LimitReader(resp.Body, maxResponseDrainBytes))
	var payload struct {
		Error string `json:"error"`
		Code  string `json:"code"`
	}
	apiErr := &APIError{
		StatusCode: resp.StatusCode,
	}
	if json.Unmarshal(raw, &payload) == nil && (payload.Error != "" || payload.Code != "") {
		apiErr.Code = strings.TrimSpace(payload.Code)
		apiErr.Message = strings.TrimSpace(payload.Error)
	}
	if apiErr.Message == "" {
		apiErr.Message = strings.TrimSpace(string(raw))
	}
	if apiErr.Message == "" {
		apiErr.Message = http.StatusText(resp.StatusCode)
	}
	return apiErr
}

func parseContentDispositionFilename(headerVal string) string {
	if strings.TrimSpace(headerVal) == "" {
		return ""
	}
	_, params, err := mime.ParseMediaType(headerVal)
	if err == nil {
		if name := strings.TrimSpace(params["filename"]); name != "" {
			return name
		}
	}
	// Fallback for RFC 5987 filename*=charset'lang'value if mime.ParseMediaType did not decode it.
	for part := range strings.SplitSeq(headerVal, ";") {
		key, val, ok := strings.Cut(part, "=")
		if !ok {
			continue
		}
		if !strings.EqualFold(strings.TrimSpace(key), "filename*") {
			continue
		}
		val = strings.Trim(strings.TrimSpace(val), `"`)
		if _, rest, ok := strings.Cut(val, "'"); ok {
			if _, encoded, ok := strings.Cut(rest, "'"); ok {
				if decoded, err := url.PathUnescape(encoded); err == nil {
					if name := strings.TrimSpace(decoded); name != "" {
						return name
					}
				}
			}
		}
	}
	return ""
}
