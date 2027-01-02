// Package dajieguo connects Go programs to a local djg stdio process.
package dajieguo

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	// MaxLineBytes 是三客户端统一的单行 JSON 接收上限（8 MiB）。
	MaxLineBytes = 8 * 1024 * 1024
	// ClientProtocolVersion 是客户端协议主/次版本。
	ClientProtocolMajor = 1
	ClientProtocolMinor = 0

	defaultWaitTimeout       = 60 * time.Second
	defaultStartupTimeout    = 30 * time.Second
	defaultInitializeTimeout = 30 * time.Second
	pollInterval             = 200 * time.Millisecond
	retiredCap               = 1024
	stderrTailCap            = 64 * 1024
	maxSubBuffer             = 512
	maxSeenCommitted         = 16384
	u64MaxSeqString          = "18446744073709551615"
)

// SupportsProtocolVersion 与 djg_protocol::ProtocolVersion::supports 语义一致。
func SupportsProtocolVersion(hostMajor, hostMinor, reqMajor, reqMinor int) bool {
	return hostMajor == reqMajor && hostMinor >= reqMinor
}

type Options struct {
	Workspace  string
	Executable string
	Env        []string
	// Timeout 是普通 RPC 请求超时（默认 10s），不影响 initialize 就绪预算。
	Timeout time.Duration
	// StartupTimeout 是子进程启动预算（默认 30s）。
	StartupTimeout time.Duration
	// InitializeTimeout 是协议 initialize 就绪预算（默认 30s）。
	InitializeTimeout time.Duration
	WaitTimeout       time.Duration
	// CacheCapacity 是客户端本地缓存的终态运行数（默认 128），不影响服务端权威记录。
	CacheCapacity int
}

type Session struct {
	ID      string `json:"session_id"`
	Title   string `json:"title"`
	LastSeq string `json:"last_seq"`
}

type SessionPage struct {
	Sessions   []Session
	NextCursor string
}

type PageOptions struct {
	Limit  int
	Cursor string
}

type RunTarget struct {
	RootSessionID    string `json:"root_session_id"`
	RunID            string `json:"run_id"`
	ExpectedRevision string `json:"expected_revision"`
}

type StartRunOptions struct {
	IdempotencyKey string
	Timeout        time.Duration
}

type RunFinished struct {
	Event              string   `json:"event"`
	SessionID          string   `json:"session_id"`
	RunID              string   `json:"run_id"`
	Status             string   `json:"status"`
	FinishReason       string   `json:"finish_reason,omitempty"`
	Text               string   `json:"text,omitempty"`
	RequestCount       uint64   `json:"request_count,omitempty"`
	ModelReplyCount    *uint64  `json:"model_reply_count,omitempty"`
	ModelRequestCount  *uint64  `json:"model_request_count,omitempty"`
	RetryCount         *uint64  `json:"retry_count,omitempty"`
	FailedRequestCount *uint64  `json:"failed_request_count,omitempty"`
	InputTokens        uint64   `json:"input_tokens,omitempty"`
	OutputTokens       uint64   `json:"output_tokens,omitempty"`
	TotalTokens        uint64   `json:"total_tokens,omitempty"`
	Cost               float64  `json:"cost,omitempty"`
	Currency           string   `json:"currency,omitempty"`
	Restrictions       []string `json:"restrictions,omitempty"`
	Failure            string   `json:"failure,omitempty"`
}

type RunEvent struct {
	Event              string          `json:"event"`
	Category           string          `json:"category"`
	Kind               string          `json:"kind"`
	SubscriptionID     string          `json:"subscription_id,omitempty"`
	SessionID          string          `json:"session_id"`
	RunID              string          `json:"run_id,omitempty"`
	Seq                string          `json:"seq,omitempty"`
	Delta              string          `json:"delta,omitempty"`
	Chunk              string          `json:"chunk,omitempty"`
	Status             string          `json:"status,omitempty"`
	Text               string          `json:"text,omitempty"`
	CallID             string          `json:"call_id,omitempty"`
	Tool               string          `json:"tool,omitempty"`
	IsError            bool            `json:"is_error,omitempty"`
	RequestCount       uint64          `json:"request_count,omitempty"`
	ModelReplyCount    *uint64         `json:"model_reply_count,omitempty"`
	ModelRequestCount  *uint64         `json:"model_request_count,omitempty"`
	RetryCount         *uint64         `json:"retry_count,omitempty"`
	FailedRequestCount *uint64         `json:"failed_request_count,omitempty"`
	InputTokens        uint64          `json:"input_tokens,omitempty"`
	OutputTokens       uint64          `json:"output_tokens,omitempty"`
	TotalTokens        uint64          `json:"total_tokens,omitempty"`
	Cost               float64         `json:"cost,omitempty"`
	Currency           string          `json:"currency,omitempty"`
	FinishReason       string          `json:"finish_reason,omitempty"`
	Payload            json.RawMessage `json:"payload,omitempty"`
	AfterSeq           string          `json:"after_seq,omitempty"`
	FromSeq            string          `json:"from_seq,omitempty"`
	ToSeq              string          `json:"to_seq,omitempty"`
	Skipped            uint64          `json:"skipped,omitempty"`
	Reason             string          `json:"reason,omitempty"`
	InteractionID      string          `json:"interaction_id,omitempty"`
	RootSessionID      string          `json:"root_session_id,omitempty"`
	PolicyRevision     string          `json:"policy_revision,omitempty"`
}

// IsGap 报告该事件是否为显式事件流缺口通知（而非持久或瞬态会话事件）。
func (ev RunEvent) IsGap() bool { return ev.Event == "event_gap" || ev.Category == "gap" }

var (
	ErrTimeout       = errors.New("dajieguo: timeout")
	ErrDisconnected  = errors.New("dajieguo: disconnected")
	ErrProtocol      = errors.New("dajieguo: protocol error")
	ErrTaskFailed    = errors.New("dajieguo: task failed")
	ErrResultExpired = errors.New("dajieguo: result expired")
	ErrRunNotFound   = errors.New("dajieguo: run not found")
)

type TimeoutError struct {
	Message     string
	Phase       string
	Method      string
	Waited      time.Duration
	Budget      time.Duration
	ChildExited bool
	StderrTail  string
}

func (e *TimeoutError) Error() string    { return e.Message }
func (e *TimeoutError) Category() string { return "timeout" }
func (e *TimeoutError) Is(target error) bool {
	return target == ErrTimeout || target == context.DeadlineExceeded
}

type DisconnectedError struct{ Message string }

func (e *DisconnectedError) Error() string    { return e.Message }
func (e *DisconnectedError) Category() string { return "disconnected" }
func (e *DisconnectedError) Is(target error) bool {
	return target == ErrDisconnected
}

type ProtocolError struct{ Message string }

func (e *ProtocolError) Error() string    { return e.Message }
func (e *ProtocolError) Category() string { return "protocol" }
func (e *ProtocolError) Is(target error) bool {
	return target == ErrProtocol
}

type RPCError struct {
	Code       int
	ClientCode string
	Message    string
	Data       map[string]any
}

func (e *RPCError) Error() string    { return e.Message }
func (e *RPCError) Category() string { return "rpc" }

type ResultExpiredError struct {
	Message string
	RPC     *RPCError
}

func (e *ResultExpiredError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	return "dajieguo: result expired"
}
func (e *ResultExpiredError) Category() string { return "result_expired" }
func (e *ResultExpiredError) Is(target error) bool {
	return target == ErrResultExpired
}
func (e *ResultExpiredError) Unwrap() error {
	if e.RPC != nil {
		return e.RPC
	}
	return nil
}

type RunNotFoundError struct {
	Message string
	RPC     *RPCError
}

func (e *RunNotFoundError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	return "dajieguo: run not found"
}
func (e *RunNotFoundError) Category() string { return "run_not_found" }
func (e *RunNotFoundError) Is(target error) bool {
	return target == ErrRunNotFound
}
func (e *RunNotFoundError) Unwrap() error {
	if e.RPC != nil {
		return e.RPC
	}
	return nil
}

type TaskFailedError struct {
	Message string
	Result  *RunFinished
	RPC     *RPCError
}

func (e *TaskFailedError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	return "dajieguo: task failed"
}
func (e *TaskFailedError) Category() string { return "task_failed" }
func (e *TaskFailedError) Is(target error) bool {
	return target == ErrTaskFailed
}
func (e *TaskFailedError) Unwrap() error {
	if e.RPC != nil {
		return e.RPC
	}
	return nil
}

type rpcErrBody struct {
	Code    int            `json:"code"`
	Message string         `json:"message"`
	Data    map[string]any `json:"data"`
}

func classifyRPCError(body *rpcErrBody) error {
	clientCode := ""
	if body.Data != nil {
		if s, ok := body.Data["client_code"].(string); ok {
			clientCode = s
		}
	}
	rpc := &RPCError{Code: body.Code, ClientCode: clientCode, Message: body.Message, Data: body.Data}
	switch clientCode {
	case "result_expired":
		return &ResultExpiredError{Message: body.Message, RPC: rpc}
	case "run_not_found":
		return &RunNotFoundError{Message: body.Message, RPC: rpc}
	case "task_failed":
		return &TaskFailedError{Message: body.Message, RPC: rpc}
	default:
		return rpc
	}
}

type frame struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      string          `json:"id"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params"`
	Result  json.RawMessage `json:"result"`
	Error   *rpcErrBody     `json:"error"`
}

type runKey struct{ session, run string }

type Client struct {
	cmd          *exec.Cmd
	stdin        io.WriteCloser
	timeout      time.Duration
	waitTimeout  time.Duration
	cacheCap     int
	capabilities []string
	processDone  chan struct{}
	writeSlot    chan struct{}
	closeOnce    sync.Once
	stderrTail   *tailBuffer
	stderrPipe   *os.File

	mu           sync.Mutex
	replaySubs   map[string]*replayCollector
	err          error
	nextID       uint64
	pending      map[string]chan frame
	retired      map[string]struct{}
	retiredOrder []string
	changed      chan struct{}
	finished     map[runKey]RunFinished
	completed    []runKey
	subs         map[string]*EventSubscription
	nextSubID    uint64
}

func resolveExecutable(exe string) string {
	if st, err := os.Stat(exe); err == nil && !st.IsDir() {
		return exe
	}
	if runtime.GOOS == "windows" && !strings.HasSuffix(strings.ToLower(exe), ".exe") {
		if st, err := os.Stat(exe + ".exe"); err == nil && !st.IsDir() {
			return exe + ".exe"
		}
	}
	if filepath.Base(exe) == exe {
		if found, err := exec.LookPath(exe); err == nil {
			return found
		}
	}
	return exe
}

type tailBuffer struct {
	mu   sync.Mutex
	data []byte
}

func (b *tailBuffer) add(p []byte) {
	if len(p) == 0 {
		return
	}
	b.mu.Lock()
	b.data = append(b.data, p...)
	if len(b.data) > stderrTailCap {
		b.data = append([]byte(nil), b.data[len(b.data)-stderrTailCap:]...)
	}
	b.mu.Unlock()
}

func (b *tailBuffer) tail() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	start := 0
	if len(b.data) > 2000 {
		start = len(b.data) - 2000
	}
	return string(b.data[start:])
}

func (c *Client) drainStderr(r *os.File) {
	buf := make([]byte, 16384)
	for {
		n, err := r.Read(buf)
		if n > 0 && c.stderrTail != nil {
			c.stderrTail.add(buf[:n])
		}
		if err != nil {
			return
		}
	}
}

func (c *Client) childExited() bool {
	select {
	case <-c.processDone:
		return true
	default:
		return false
	}
}

func (c *Client) timeoutError(phase, method string, waited, budget time.Duration) *TimeoutError {
	exited := c.childExited()
	tail := ""
	if c.stderrTail != nil {
		tail = c.stderrTail.tail()
	}
	label := "djg request timed out"
	if phase == "initialize" {
		label = "djg initialize handshake timed out"
	} else if phase == "startup" {
		label = "djg startup timed out"
	}
	methodPart := ""
	if method != "" {
		methodPart = " method=" + method
	}
	msg := fmt.Sprintf(
		"%s: phase=%s%s waited=%.3fs budget=%.3fs child_exited=%t stderr_tail=%q",
		label, phase, methodPart, waited.Seconds(), budget.Seconds(), exited, tail,
	)
	return &TimeoutError{
		Message: msg, Phase: phase, Method: method, Waited: waited, Budget: budget, ChildExited: exited, StderrTail: tail,
	}
}

func Connect(ctx context.Context, opts Options) (*Client, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if opts.Executable == "" {
		opts.Executable = "djg"
	}
	if opts.Timeout <= 0 {
		opts.Timeout = 10 * time.Second
	}
	if opts.StartupTimeout <= 0 {
		opts.StartupTimeout = defaultStartupTimeout
	}
	if opts.InitializeTimeout <= 0 {
		opts.InitializeTimeout = defaultInitializeTimeout
	}
	if opts.WaitTimeout <= 0 {
		opts.WaitTimeout = defaultWaitTimeout
	}
	if opts.CacheCapacity <= 0 {
		opts.CacheCapacity = 128
	}
	exe := resolveExecutable(opts.Executable)
	var cmd *exec.Cmd
	if runtime.GOOS == "windows" && (strings.HasSuffix(strings.ToLower(exe), ".cmd") || strings.HasSuffix(strings.ToLower(exe), ".bat")) {
		cmd = exec.Command("cmd.exe", "/d", "/c", exe, "serve", "--stdio")
	} else {
		cmd = exec.Command(exe, "serve", "--stdio")
	}
	cmd.Dir = opts.Workspace
	cmd.Env = append(os.Environ(), opts.Env...)
	rPipe, wPipe, err := os.Pipe()
	if err != nil {
		return nil, err
	}
	cmd.Stderr = wPipe
	stdin, err := cmd.StdinPipe()
	if err != nil {
		rPipe.Close()
		wPipe.Close()
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		rPipe.Close()
		wPipe.Close()
		stdin.Close()
		return nil, err
	}
	started := time.Now()
	startCh := make(chan error, 1)
	go func() { startCh <- cmd.Start() }()
	select {
	case err = <-startCh:
	case <-time.After(opts.StartupTimeout):
		go func() {
			<-startCh
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}()
		_ = stdin.Close()
		_ = stdout.Close()
		rPipe.Close()
		wPipe.Close()
		tail := ""
		return nil, &TimeoutError{
			Message: fmt.Sprintf(
				"djg startup timed out: phase=startup waited=%.3fs budget=%.3fs child_exited=false stderr_tail=%q",
				time.Since(started).Seconds(), opts.StartupTimeout.Seconds(), tail,
			),
			Phase: "startup", Waited: time.Since(started), Budget: opts.StartupTimeout, StderrTail: tail,
		}
	}
	if err != nil {
		rPipe.Close()
		wPipe.Close()
		stdin.Close()
		stdout.Close()
		return nil, err
	}
	_ = wPipe.Close()
	c := &Client{
		cmd: cmd, stdin: stdin, timeout: opts.Timeout, waitTimeout: opts.WaitTimeout, cacheCap: opts.CacheCapacity,
		processDone: make(chan struct{}), writeSlot: make(chan struct{}, 1), stderrPipe: rPipe,
		pending: make(map[string]chan frame), retired: make(map[string]struct{}), changed: make(chan struct{}),
		finished: make(map[runKey]RunFinished), subs: make(map[string]*EventSubscription),
		replaySubs: make(map[string]*replayCollector), stderrTail: &tailBuffer{},
	}
	go c.drainStderr(rPipe)
	go c.read(stdout)
	var info struct {
		Type            string `json:"type"`
		ProtocolVersion struct {
			Major int `json:"major"`
			Minor int `json:"minor"`
		} `json:"protocol_version"`
		Capabilities []string `json:"capabilities"`
	}
	err = c.request(ctx, "initialize", map[string]any{
		"protocol_version": map[string]int{"major": ClientProtocolMajor, "minor": ClientProtocolMinor}, "client_name": "dajieguo-go",
	}, &info, opts.InitializeTimeout)
	if err != nil || info.Type != "initialized" || !SupportsProtocolVersion(info.ProtocolVersion.Major, info.ProtocolVersion.Minor, ClientProtocolMajor, ClientProtocolMinor) {
		var to *TimeoutError
		if errors.As(err, &to) {
			msg := to.Message
			c.Close()
			to.Message = msg
			to.StderrTail = tailString(c)
			return nil, to
		}
		c.Close()
		if err != nil {
			return nil, err
		}
		return nil, &ProtocolError{Message: "unsupported djg client protocol"}
	}
	c.capabilitiesSet(info.Capabilities)
	return c, nil
}

func tailString(c *Client) string {
	if c.stderrTail == nil {
		return ""
	}
	return c.stderrTail.tail()
}

func (c *Client) capabilitiesSet(caps []string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.capabilities = append([]string(nil), caps...)
}

func (c *Client) Capabilities() []string {
	c.mu.Lock()
	defer c.mu.Unlock()
	return append([]string(nil), c.capabilities...)
}

func (c *Client) Ping(ctx context.Context) (bool, error) {
	var result struct {
		Pong bool `json:"pong"`
	}
	err := c.request(ctx, "ping", nil, &result, 0)
	return result.Pong, err
}

func (c *Client) CreateSession(ctx context.Context, workspace string) (Session, error) {
	var session Session
	err := c.request(ctx, "session/create", map[string]string{"workspace": workspace}, &session, 0)
	return session, err
}

func (c *Client) ListSessions(ctx context.Context, page ...PageOptions) ([]Session, error) {
	p, err := c.ListSessionsPage(ctx, firstPage(page))
	if err != nil {
		return nil, err
	}
	return p.Sessions, nil
}

func firstPage(page []PageOptions) PageOptions {
	if len(page) > 0 {
		return page[0]
	}
	return PageOptions{}
}

func (c *Client) ListSessionsPage(ctx context.Context, page PageOptions) (SessionPage, error) {
	var params map[string]any
	if page.Limit > 0 {
		params = map[string]any{"limit": page.Limit}
	}
	if page.Cursor != "" {
		if params == nil {
			params = map[string]any{}
		}
		params["cursor"] = page.Cursor
	}
	var result struct {
		Sessions   []Session `json:"sessions"`
		NextCursor string    `json:"next_cursor"`
	}
	err := c.request(ctx, "session/list", params, &result, 0)
	return SessionPage{Sessions: result.Sessions, NextCursor: result.NextCursor}, err
}

// IterSessions 逐页拉取会话并通过回调返回；回调返回 false 时停止遍历。
func (c *Client) IterSessions(ctx context.Context, pageSize int, fn func(Session) bool) error {
	if pageSize <= 0 {
		pageSize = 100
	}
	cursor := ""
	for {
		page, err := c.ListSessionsPage(ctx, PageOptions{Limit: pageSize, Cursor: cursor})
		if err != nil {
			return err
		}
		for _, s := range page.Sessions {
			if !fn(s) {
				return nil
			}
		}
		if page.NextCursor == "" {
			return nil
		}
		cursor = page.NextCursor
	}
}

func (c *Client) ResumeSession(ctx context.Context, sessionID string) (Session, error) {
	var session Session
	err := c.request(ctx, "session/resume", map[string]string{"session_id": sessionID}, &session, 0)
	return session, err
}

func (c *Client) StartRun(ctx context.Context, sessionID, text string) (RunTarget, error) {
	return c.StartRunWithOptions(ctx, sessionID, text, StartRunOptions{})
}

func (c *Client) StartRunWithOptions(ctx context.Context, sessionID, text string, opts StartRunOptions) (RunTarget, error) {
	params := map[string]any{"session_id": sessionID, "text": text}
	if opts.IdempotencyKey != "" {
		params["idempotency_key"] = opts.IdempotencyKey
	}
	var result struct {
		Target RunTarget `json:"target"`
	}
	err := c.request(ctx, "run/start", params, &result, opts.Timeout)
	return result.Target, err
}

func (c *Client) CancelRun(ctx context.Context, target RunTarget) (string, error) {
	var result struct {
		Result string `json:"result"`
	}
	err := c.request(ctx, "run/cancel", map[string]RunTarget{"target": target}, &result, 0)
	return result.Result, err
}

// RunStatus 调用 run/status 查询权威运行状态或终态结果。
func (c *Client) RunStatus(ctx context.Context, target RunTarget) (RunFinished, error) {
	method := "run/status"
	if !c.hasCapability("run/status") {
		method = "run/result"
	}
	var result RunFinished
	err := c.request(ctx, method, map[string]any{
		"session_id": target.RootSessionID, "run_id": target.RunID,
	}, &result, 0)
	return result, err
}

func (c *Client) RunResult(ctx context.Context, target RunTarget) (RunFinished, error) {
	var result RunFinished
	err := c.request(ctx, "run/result", map[string]any{
		"session_id": target.RootSessionID, "run_id": target.RunID,
	}, &result, 0)
	return result, err
}

func (c *Client) hasCapability(method string) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	return slices.Contains(c.capabilities, method)
}

func (c *Client) WaitRun(ctx context.Context, target RunTarget) (RunFinished, error) {
	return c.waitRun(ctx, target, false)
}

// WaitRunStrict 与 WaitRun 相同，但终态 status 为 failed 时返回 *TaskFailedError。
func (c *Client) WaitRunStrict(ctx context.Context, target RunTarget) (RunFinished, error) {
	return c.waitRun(ctx, target, true)
}

func (c *Client) waitRun(ctx context.Context, target RunTarget, strict bool) (RunFinished, error) {
	ctx, cancel := context.WithTimeout(ctx, c.waitTimeout)
	defer cancel()
	key := runKey{target.RootSessionID, target.RunID}
	hasQuery := c.hasCapability("run/status") || c.hasCapability("run/result")
	for {
		c.mu.Lock()
		result, found := c.finished[key]
		err, changed := c.err, c.changed
		c.mu.Unlock()
		if found {
			if strict && result.Status == "failed" {
				r := result
				return result, &TaskFailedError{Message: "djg run failed: " + target.RunID, Result: &r}
			}
			return result, nil
		}
		if err != nil {
			return RunFinished{}, err
		}
		if ctx.Err() != nil {
			return RunFinished{}, waitCtxError(ctx)
		}
		if hasQuery {
			st, err := c.RunStatus(ctx, target)
			if err != nil {
				if errors.Is(err, ErrResultExpired) || errors.Is(err, ErrRunNotFound) || errors.Is(err, ErrTaskFailed) || errors.Is(err, ErrDisconnected) {
					return RunFinished{}, err
				}
				if errors.Is(err, ErrTimeout) {
					if ctx.Err() != nil {
						return RunFinished{}, waitCtxError(ctx)
					}
					return RunFinished{}, err
				}
				return RunFinished{}, err
			}
			if st.Status != "running" {
				c.cacheResult(st)
				if strict && st.Status == "failed" {
					r := st
					return st, &TaskFailedError{Message: "djg run failed: " + target.RunID, Result: &r}
				}
				return st, nil
			}
		}
		timer := time.NewTimer(pollInterval)
		select {
		case <-changed:
			timer.Stop()
		case <-timer.C:
		case <-ctx.Done():
			timer.Stop()
			return RunFinished{}, waitCtxError(ctx)
		}
	}
}

func waitCtxError(ctx context.Context) error {
	if errors.Is(ctx.Err(), context.DeadlineExceeded) {
		return &TimeoutError{Message: "waiting for djg run timed out"}
	}
	return ctx.Err()
}

func (c *Client) cacheResult(result RunFinished) {
	c.mu.Lock()
	defer c.mu.Unlock()
	key := runKey{result.SessionID, result.RunID}
	if _, ok := c.finished[key]; !ok {
		c.completed = append(c.completed, key)
	}
	c.finished[key] = result
	for len(c.completed) > c.cacheCap {
		delete(c.finished, c.completed[0])
		c.completed = c.completed[1:]
	}
	close(c.changed)
	c.changed = make(chan struct{})
}

func (c *Client) Close() {
	c.closeOnce.Do(func() {
		ctx, cancel := context.WithTimeout(context.Background(), minDuration(c.timeout, 3*time.Second))
		_ = c.request(ctx, "shutdown", nil, nil, c.timeout)
		cancel()

		timer := time.NewTimer(minDuration(c.timeout, 3*time.Second))
		select {
		case <-c.processDone:
			timer.Stop()
			_ = c.stdin.Close()
			if c.stderrPipe != nil {
				_ = c.stderrPipe.Close()
			}
			return
		case <-timer.C:
		}
		_ = c.stdin.Close()
		c.kill()
		if c.stderrPipe != nil {
			_ = c.stderrPipe.Close()
		}
	})
}

func (c *Client) kill() {
	_ = c.cmd.Process.Kill()
	select {
	case <-c.processDone:
	case <-time.After(5 * time.Second):
		c.mu.Lock()
		if c.err == nil {
			c.err = &DisconnectedError{Message: "djg process terminated"}
		}
		c.mu.Unlock()
	}
}

func (c *Client) request(ctx context.Context, method string, params, result any, timeout time.Duration) error {
	if timeout <= 0 {
		timeout = c.timeout
	}
	phase := "request"
	if method == "initialize" {
		phase = "initialize"
	}
	started := time.Now()
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	if err := ctx.Err(); err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return c.timeoutError(phase, method, time.Since(started), timeout)
		}
		return err
	}
	if method != "initialize" && method != "shutdown" && !c.hasCapability(method) {
		return &RPCError{Code: -32601, ClientCode: "not_supported", Message: "djg does not advertise " + method}
	}
	c.mu.Lock()
	if c.err != nil {
		err := c.err
		c.mu.Unlock()
		return err
	}
	c.nextID++
	id := strconv.FormatUint(c.nextID, 10)
	reply := make(chan frame, 1)
	c.pending[id] = reply
	c.mu.Unlock()
	defer func() {
		c.mu.Lock()
		delete(c.pending, id)
		c.mu.Unlock()
	}()
	req := map[string]any{"jsonrpc": "2.0", "id": id, "method": method}
	if params != nil {
		req["params"] = params
	}
	data, err := json.Marshal(req)
	if err != nil {
		return err
	}
	if len(data) > 1024*1024 {
		return &ProtocolError{Message: "djg request exceeds 1 MiB"}
	}
	if err := c.write(ctx, append(data, '\n')); err != nil {
		if errors.Is(ctx.Err(), context.DeadlineExceeded) {
			return c.timeoutError(phase, method, time.Since(started), timeout)
		}
		c.mu.Lock()
		if c.err != nil {
			err = c.err
		}
		c.mu.Unlock()
		return err
	}

	select {
	case response, open := <-reply:
		if !open {
			c.mu.Lock()
			err := c.err
			c.mu.Unlock()
			if err != nil {
				return err
			}
			return &DisconnectedError{Message: "djg closed"}
		}
		if r := response.Error; r != nil {
			return classifyRPCError(r)
		}
		if result != nil {
			if err := json.Unmarshal(response.Result, result); err != nil {
				return &ProtocolError{Message: "invalid djg result: " + err.Error()}
			}
		}
		return nil
	case <-ctx.Done():
		c.retireID(id)
		if errors.Is(ctx.Err(), context.DeadlineExceeded) {
			return c.timeoutError(phase, method, time.Since(started), timeout)
		}
		return ctx.Err()
	}
}

func (c *Client) retireID(id string) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if _, ok := c.retired[id]; ok {
		return
	}
	c.retired[id] = struct{}{}
	c.retiredOrder = append(c.retiredOrder, id)
	if len(c.retiredOrder) > retiredCap {
		delete(c.retired, c.retiredOrder[0])
		c.retiredOrder = c.retiredOrder[1:]
	}
}

func (c *Client) write(ctx context.Context, data []byte) error {
	select {
	case c.writeSlot <- struct{}{}:
	case <-ctx.Done():
		return ctx.Err()
	}
	defer func() { <-c.writeSlot }()
	if err := ctx.Err(); err != nil {
		return err
	}
	if pipe, ok := c.stdin.(*os.File); ok {
		if deadline, has := ctx.Deadline(); has {
			_ = pipe.SetWriteDeadline(deadline)
		}
	}
	written, err := c.stdin.Write(data)
	if written != len(data) || err != nil {
		// 半帧留在 stdin 会破坏下一条请求。关闭该连接并返回写入错误。
		_ = c.cmd.Process.Kill()
		if err == nil {
			err = io.ErrShortWrite
		}
	}
	return err
}

func (c *Client) read(stdout io.ReadCloser) {
	reader := bufio.NewReaderSize(stdout, 64*1024)
	failure := error(&DisconnectedError{Message: "djg closed its stdout"})
	for {
		line, err := readWireLine(reader, MaxLineBytes)
		if err != nil {
			if errors.Is(err, io.EOF) {
				failure = &DisconnectedError{Message: "djg closed its stdout"}
			} else if errors.Is(err, io.ErrUnexpectedEOF) {
				failure = &DisconnectedError{Message: "djg stdout closed with partial frame"}
			} else {
				failure = err
			}
			break
		}
		if rerr := c.receive(line); rerr != nil {
			failure = rerr
			_ = c.cmd.Process.Kill()
			break
		}
	}
	if de, ok := failure.(*DisconnectedError); ok {
		// stdout EOF 后稍等 stderr 读线程排空尾部，便于定位崩溃/启动失败原因。
		time.Sleep(50 * time.Millisecond)
		failure = &DisconnectedError{Message: fmt.Sprintf("%s (stderr_tail=%q)", de.Message, tailString(c))}
	}
	c.mu.Lock()
	if c.err == nil {
		c.err = failure
	}
	close(c.changed)
	for _, reply := range c.pending {
		close(reply)
	}
	c.mu.Unlock()
	_ = stdout.Close()
	// 协议错误退出读循环时主动终止对端，避免 Wait 因对端仍在等 stdin 而卡住。
	_ = c.cmd.Process.Kill()
	_ = c.cmd.Wait()
	if c.stderrPipe != nil {
		// 给 stderr 读取 goroutine 一点排空窗口；关闭文件保证遗留子进程持写端时也不会卡住。
		time.Sleep(10 * time.Millisecond)
		_ = c.stderrPipe.Close()
	}
	c.mu.Lock()
	subs := make([]*EventSubscription, 0, len(c.subs))
	for _, sub := range c.subs {
		subs = append(subs, sub)
	}
	c.subs = make(map[string]*EventSubscription)
	c.mu.Unlock()
	for _, sub := range subs {
		sub.finish(failure)
	}
	close(c.processDone)
}

// readWireLine 按字节累计读取一行（剥离 \n / \r\n）；EOF 时若有未换行残片返回 ErrUnexpectedEOF。
func readWireLine(reader *bufio.Reader, maxBytes int) ([]byte, error) {
	var buf []byte
	for {
		frag, err := reader.ReadSlice('\n')
		if len(buf)+len(frag) > maxBytes+2 {
			return nil, &ProtocolError{Message: "djg response exceeds 8 MiB line limit"}
		}
		buf = append(buf, frag...)
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if errors.Is(err, io.EOF) {
			if len(buf) == 0 {
				return nil, io.EOF
			}
			return buf, io.ErrUnexpectedEOF
		}
		if err != nil {
			return buf, err
		}
		buf = bytes.TrimSuffix(buf, []byte{'\n'})
		buf = bytes.TrimSuffix(buf, []byte{'\r'})
		return buf, nil
	}
}

func (c *Client) receive(line []byte) error {
	if len(bytes.TrimSpace(line)) == 0 {
		return nil
	}
	var msg frame
	if err := json.Unmarshal(line, &msg); err != nil {
		return &ProtocolError{Message: "invalid JSON from djg: " + err.Error()}
	}
	if msg.JSONRPC != "2.0" {
		return &ProtocolError{Message: "invalid JSON-RPC envelope"}
	}
	switch {
	case msg.Method == "run/finished":
		var result RunFinished
		if err := json.Unmarshal(msg.Params, &result); err != nil {
			return &ProtocolError{Message: "invalid run/finished params: " + err.Error()}
		}
		if result.RunID == "" || result.Status == "running" {
			return nil
		}
		c.cacheResult(result)
	case msg.Method == "session/event":
		var ev RunEvent
		if err := json.Unmarshal(msg.Params, &ev); err != nil {
			return &ProtocolError{Message: "invalid session/event params: " + err.Error()}
		}
		c.deliverEvent(ev)
	case msg.Method == "event/gap":
		var gap RunEvent
		if err := json.Unmarshal(msg.Params, &gap); err != nil {
			return &ProtocolError{Message: "invalid event/gap params: " + err.Error()}
		}
		gap.Event = "event_gap"
		gap.Kind = "event_gap"
		gap.Category = "gap"
		c.deliverGap(gap)
	case msg.Method == "" && msg.ID != "":
		c.mu.Lock()
		reply := c.pending[msg.ID]
		_, retired := c.retired[msg.ID]
		c.mu.Unlock()
		if reply == nil {
			if retired {
				return nil
			}
			return &ProtocolError{Message: "unknown response id: " + msg.ID}
		}
		select {
		case reply <- msg:
		default:
		}
	}
	return nil
}

func (c *Client) collectReplay(ev RunEvent) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	col, ok := c.replaySubs[ev.SubscriptionID]
	if !ok || ev.SubscriptionID == "" {
		return false
	}
	col.events = append(col.events, ev)
	return true
}

func (c *Client) deliverGap(gap RunEvent) {
	c.mu.Lock()
	subs := make([]*EventSubscription, 0, len(c.subs))
	for _, sub := range c.subs {
		if gap.SubscriptionID != "" && sub.subID != gap.SubscriptionID {
			continue
		}
		if gap.SessionID != "" && sub.sessionID != gap.SessionID && sub.sessionID != "*" {
			continue
		}
		subs = append(subs, sub)
	}
	c.mu.Unlock()
	for _, sub := range subs {
		sub.deliverGap(gap)
	}
}

func (c *Client) deliverEvent(ev RunEvent) {
	if ev.SubscriptionID != "" && c.collectReplay(ev) {
		return
	}
	c.mu.Lock()
	subs := make([]*EventSubscription, 0, len(c.subs))
	for key, sub := range c.subs {
		if key == ev.SubscriptionID && ev.SubscriptionID != "" {
			subs = append(subs, sub)
			break
		}
	}
	if len(subs) == 0 {
		for _, sub := range c.subs {
			if (sub.sessionID == ev.SessionID || sub.sessionID == "*") && (sub.runID == "" || sub.runID == ev.RunID) {
				subs = append(subs, sub)
			}
		}
	}
	c.mu.Unlock()
	for _, sub := range subs {
		sub.deliver(ev)
	}
}

type EventFilter struct {
	SessionID   string
	RunID       string
	AfterSeq    string
	ReplayLimit int
	BufferSize  int
}

// EventSubscription 以 channel 形式消费服务端推送的事件。
// 持久事件按 (session_id, seq) 去重；序号跳变、本地缓冲溢出或服务端 event/gap 都会产生 IsGap() 事件。
type EventSubscription struct {
	sessionID string
	runID     string
	subID     string
	maxBuffer int
	events    chan RunEvent
	done      chan struct{}
	wake      chan struct{}

	mu        sync.Mutex
	closed    bool
	err       error
	client    *Client
	queue     []RunEvent
	seen      map[runKey]struct{}
	seenOrder []runKey
	lastSeq   map[string]uint64
}

func (s *EventSubscription) Events() <-chan RunEvent { return s.events }

func (s *EventSubscription) Err() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.err
}

func (s *EventSubscription) Next(ctx context.Context) (RunEvent, error) {
	select {
	case ev, ok := <-s.events:
		if ok {
			return ev, nil
		}
		if err := s.Err(); err != nil {
			return RunEvent{}, err
		}
		return RunEvent{}, io.EOF
	case <-ctx.Done():
		return RunEvent{}, ctx.Err()
	}
}

func parseWireSeq(raw string) (uint64, bool) {
	if raw == "" {
		return 0, false
	}
	for i := 0; i < len(raw); i++ {
		if raw[i] < '0' || raw[i] > '9' {
			return 0, false
		}
	}
	v, err := strconv.ParseUint(raw, 10, 64)
	return v, err == nil
}

func (s *EventSubscription) signal() {
	select {
	case s.wake <- struct{}{}:
	default:
	}
}

func (s *EventSubscription) queueGapLocked(gap RunEvent, atFront bool) {
	for i := range s.queue {
		g := &s.queue[i]
		if !g.IsGap() || g.SessionID != gap.SessionID || g.Reason != gap.Reason {
			continue
		}
		if gap.FromSeq != "" {
			lo, _ := parseWireSeq(gap.FromSeq)
			if prev, ok := parseWireSeq(g.FromSeq); !ok || lo < prev {
				g.FromSeq = gap.FromSeq
			}
		}
		if gap.ToSeq != "" {
			hi, _ := parseWireSeq(gap.ToSeq)
			if prev, ok := parseWireSeq(g.ToSeq); !ok || hi > prev {
				g.ToSeq = gap.ToSeq
			}
		}
		if f, ok := parseWireSeq(g.FromSeq); ok {
			after := uint64(0)
			if f > 0 {
				after = f - 1
			}
			g.AfterSeq = strconv.FormatUint(after, 10)
		}
		g.Skipped += gap.Skipped
		if atFront && i != 0 {
			merged := *g
			s.queue = append(s.queue[:i], s.queue[i+1:]...)
			s.queue = append([]RunEvent{merged}, s.queue...)
		}
		return
	}
	if atFront {
		s.queue = append([]RunEvent{gap}, s.queue...)
	} else {
		s.queue = append(s.queue, gap)
	}
}

func makeGapEvent(sid, subID string, skipped uint64, reason, fromSeq, toSeq, afterSeq string) RunEvent {
	if reason == "" {
		reason = "server_gap"
	}
	return RunEvent{
		Event: "event_gap", Kind: "event_gap", Category: "gap",
		SessionID: sid, SubscriptionID: subID, Skipped: skipped, Reason: reason,
		FromSeq: fromSeq, ToSeq: toSeq, AfterSeq: afterSeq,
	}
}

func (s *EventSubscription) deliverGap(params RunEvent) {
	sid := params.SessionID
	if sid == "" {
		if s.sessionID != "*" {
			sid = s.sessionID
		}
	}
	gap := makeGapEvent(sid, s.subID, params.Skipped, params.Reason, params.FromSeq, params.ToSeq, params.AfterSeq)
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	if to, ok := parseWireSeq(gap.ToSeq); ok && sid != "" {
		if prev, exists := s.lastSeq[sid]; !exists || to > prev {
			s.lastSeq[sid] = to
		}
	}
	s.queueGapLocked(gap, false)
	s.mu.Unlock()
	s.signal()
}

func isTransientEv(ev RunEvent) bool { return ev.Category == "delta" || ev.Kind == "tool_progress" }

func (s *EventSubscription) nonGapCountLocked() int {
	n := 0
	for _, item := range s.queue {
		if !item.IsGap() {
			n++
		}
	}
	return n
}

func (s *EventSubscription) dropQueueAtLocked(index int) {
	removed := s.queue[index]
	s.queue = append(s.queue[:index], s.queue[index+1:]...)
	sid := removed.SessionID
	if sid == "" {
		sid = s.sessionID
	}
	if seq, ok := parseWireSeq(removed.Seq); ok {
		after := uint64(0)
		if seq > 0 {
			after = seq - 1
		}
		s.queueGapLocked(makeGapEvent(
			sid, s.subID, 1, "local_buffer_overflow",
			strconv.FormatUint(seq, 10), strconv.FormatUint(seq, 10), strconv.FormatUint(after, 10),
		), true)
	} else {
		s.queueGapLocked(makeGapEvent(sid, s.subID, 1, "local_buffer_overflow", "", "", ""), true)
	}
}

func (s *EventSubscription) deliver(ev RunEvent) {
	s.mu.Lock()
	if s.closed {
		s.mu.Unlock()
		return
	}
	if ev.IsGap() {
		s.mu.Unlock()
		s.deliverGap(ev)
		return
	}
	if seq, ok := parseWireSeq(ev.Seq); ok {
		sid := ev.SessionID
		if sid == "" {
			sid = s.sessionID
		}
		key := runKey{session: sid, run: strconv.FormatUint(seq, 10)}
		if _, dup := s.seen[key]; dup {
			s.mu.Unlock()
			return
		}
		s.seen[key] = struct{}{}
		s.seenOrder = append(s.seenOrder, key)
		if len(s.seenOrder) > maxSeenCommitted {
			old := s.seenOrder[0]
			s.seenOrder = s.seenOrder[1:]
			delete(s.seen, old)
		}
		if last, exists := s.lastSeq[sid]; exists && seq > last+1 {
			s.queueGapLocked(makeGapEvent(
				sid, s.subID, seq-last-1, "sequence_gap",
				strconv.FormatUint(last+1, 10), strconv.FormatUint(seq-1, 10), strconv.FormatUint(last, 10),
			), false)
			s.lastSeq[sid] = seq
		} else if !exists || seq > last {
			s.lastSeq[sid] = seq
		}
	} else if isTransientEv(ev) && s.nonGapCountLocked() >= s.maxBuffer {
		sid := ev.SessionID
		if sid == "" {
			sid = s.sessionID
		}
		s.queueGapLocked(makeGapEvent(sid, s.subID, 1, "transient_overflow", "", "", ""), false)
		s.mu.Unlock()
		s.signal()
		return
	}
	if s.nonGapCountLocked() >= s.maxBuffer {
		dropIdx := -1
		for i, item := range s.queue {
			if isTransientEv(item) {
				dropIdx = i
				break
			}
		}
		if dropIdx < 0 {
			for i, item := range s.queue {
				if !item.IsGap() {
					dropIdx = i
					break
				}
			}
		}
		if dropIdx >= 0 {
			s.dropQueueAtLocked(dropIdx)
		}
	}
	s.queue = append(s.queue, ev)
	s.mu.Unlock()
	s.signal()
}

func (s *EventSubscription) pump() {
	defer close(s.events)
	for {
		s.mu.Lock()
		var item RunEvent
		hasItem := false
		if len(s.queue) > 0 {
			item = s.queue[0]
			s.queue = s.queue[1:]
			hasItem = true
		}
		closed := s.closed
		s.mu.Unlock()
		if hasItem {
			select {
			case s.events <- item:
				continue
			case <-s.done:
				return
			}
		}
		if closed {
			return
		}
		select {
		case <-s.wake:
		case <-s.done:
			return
		}
	}
}

func (s *EventSubscription) finish(err error) {
	s.mu.Lock()
	if !s.closed {
		s.closed = true
		s.err = err
		close(s.done)
	}
	s.mu.Unlock()
	s.signal()
}

func (s *EventSubscription) Close() error {
	if s.client != nil {
		s.client.removeSub(s)
	}
	s.finish(nil)
	return nil
}

func (c *Client) removeSub(sub *EventSubscription) {
	c.mu.Lock()
	removedID := ""
	for key, v := range c.subs {
		if v == sub {
			delete(c.subs, key)
			if removedID == "" {
				removedID = key
			}
		}
	}
	c.mu.Unlock()
	if removedID != "" && c.hasError() == nil {
		ctx, cancel := context.WithTimeout(context.Background(), minDuration(c.timeout, 3*time.Second))
		_ = c.request(ctx, "event/unsubscribe", map[string]any{"subscription_id": removedID}, nil, 0)
		cancel()
	}
}

func (c *Client) hasError() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.err
}

func (c *Client) SubscribeEvents(ctx context.Context, filter EventFilter) (*EventSubscription, error) {
	if filter.SessionID == "" {
		return nil, &ProtocolError{Message: "session_id required for event subscription"}
	}
	subID := fmt.Sprintf("sub-%d-%d", os.Getpid(), atomic.AddUint64(&c.nextSubID, 1))
	bufSize := filter.BufferSize
	if bufSize <= 0 {
		bufSize = maxSubBuffer
	}
	sub := &EventSubscription{
		sessionID: filter.SessionID, runID: filter.RunID, subID: subID, maxBuffer: bufSize,
		events: make(chan RunEvent, bufSize), done: make(chan struct{}), wake: make(chan struct{}, 1), client: c,
		seen: make(map[runKey]struct{}), lastSeq: make(map[string]uint64),
	}
	go sub.pump()
	c.mu.Lock()
	c.subs[subID] = sub
	c.mu.Unlock()
	params := map[string]any{"session_id": filter.SessionID, "subscription_id": subID}
	if filter.RunID != "" {
		params["run_id"] = filter.RunID
	}
	if filter.AfterSeq != "" {
		seq, ok := parseWireSeq(filter.AfterSeq)
		if !ok {
			c.mu.Lock()
			delete(c.subs, subID)
			c.mu.Unlock()
			sub.finish(nil)
			return nil, &ProtocolError{Message: "invalid after_seq"}
		}
		params["after_seq"] = strconv.FormatUint(seq, 10)
		sub.mu.Lock()
		sub.lastSeq[filter.SessionID] = seq
		sub.mu.Unlock()
	}
	if filter.ReplayLimit > 0 {
		params["replay_limit"] = filter.ReplayLimit
	}
	var result struct {
		SubscriptionID string `json:"subscription_id"`
		WatermarkSeq   string `json:"watermark_seq"`
	}
	if err := c.request(ctx, "event/subscribe", params, &result, 0); err != nil {
		c.mu.Lock()
		if c.subs[subID] == sub {
			delete(c.subs, subID)
		}
		c.mu.Unlock()
		sub.finish(nil)
		return nil, err
	}
	c.mu.Lock()
	if result.SubscriptionID != "" && result.SubscriptionID != subID {
		delete(c.subs, subID)
		sub.subID = result.SubscriptionID
		c.subs[result.SubscriptionID] = sub
	}
	sub.mu.Lock()
	if filter.AfterSeq == "" && filter.SessionID != "*" {
		if _, exists := sub.lastSeq[filter.SessionID]; !exists {
			if wm, ok := parseWireSeq(result.WatermarkSeq); ok {
				sub.lastSeq[filter.SessionID] = wm
			}
		}
	}
	sub.mu.Unlock()
	c.mu.Unlock()
	return sub, nil
}

func minDuration(a, b time.Duration) time.Duration {
	if a < b {
		return a
	}
	return b
}
