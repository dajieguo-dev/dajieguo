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

	defaultWaitTimeout = 60 * time.Second
	pollInterval       = 200 * time.Millisecond
	retiredCap         = 1024
)

// SupportsProtocolVersion 与 djg_protocol::ProtocolVersion::supports 语义一致。
func SupportsProtocolVersion(hostMajor, hostMinor, reqMajor, reqMinor int) bool {
	return hostMajor == reqMajor && hostMinor >= reqMinor
}

type Options struct {
	Workspace   string
	Executable  string
	Env         []string
	Timeout     time.Duration
	WaitTimeout time.Duration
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
}

var (
	ErrTimeout       = errors.New("dajieguo: timeout")
	ErrDisconnected  = errors.New("dajieguo: disconnected")
	ErrProtocol      = errors.New("dajieguo: protocol error")
	ErrTaskFailed    = errors.New("dajieguo: task failed")
	ErrResultExpired = errors.New("dajieguo: result expired")
	ErrRunNotFound   = errors.New("dajieguo: run not found")
)

type TimeoutError struct{ Message string }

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

	mu           sync.Mutex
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
	cmd.Stderr = os.Stderr
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		stdin.Close()
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		stdin.Close()
		stdout.Close()
		return nil, err
	}
	c := &Client{
		cmd: cmd, stdin: stdin, timeout: opts.Timeout, waitTimeout: opts.WaitTimeout, cacheCap: opts.CacheCapacity,
		processDone: make(chan struct{}), writeSlot: make(chan struct{}, 1),
		pending: make(map[string]chan frame), retired: make(map[string]struct{}), changed: make(chan struct{}),
		finished: make(map[runKey]RunFinished), subs: make(map[string]*EventSubscription),
	}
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
	}, &info, 0)
	if err != nil || info.Type != "initialized" || !SupportsProtocolVersion(info.ProtocolVersion.Major, info.ProtocolVersion.Minor, ClientProtocolMajor, ClientProtocolMinor) {
		c.Close()
		if err != nil {
			return nil, err
		}
		return nil, &ProtocolError{Message: "unsupported djg client protocol"}
	}
	c.capabilitiesSet(info.Capabilities)
	return c, nil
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
			return
		case <-timer.C:
		}
		_ = c.stdin.Close()
		c.kill()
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
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	if err := ctx.Err(); err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return &TimeoutError{Message: "djg request timed out: " + method}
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
			return &TimeoutError{Message: "djg request timed out: " + method}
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
			return &TimeoutError{Message: "djg request timed out: " + method}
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

func (c *Client) deliverEvent(ev RunEvent) {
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
	SessionID string
	RunID     string
}

// EventSubscription 以 channel 形式消费服务端推送的事件。
type EventSubscription struct {
	sessionID string
	runID     string
	events    chan RunEvent
	done      chan struct{}

	mu     sync.Mutex
	closed bool
	err    error
	client *Client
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

func (s *EventSubscription) deliver(ev RunEvent) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return
	}
	if len(s.events) == cap(s.events) {
		if ev.Category == "delta" || ev.Kind == "tool_progress" {
			return
		}
		select {
		case <-s.events:
		default:
		}
	}
	select {
	case s.events <- ev:
	default:
	}
}

func (s *EventSubscription) finish(err error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return
	}
	s.closed = true
	s.err = err
	close(s.events)
	close(s.done)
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
	sub := &EventSubscription{
		sessionID: filter.SessionID, runID: filter.RunID,
		events: make(chan RunEvent, 1024), done: make(chan struct{}), client: c,
	}
	c.mu.Lock()
	c.subs[subID] = sub
	c.mu.Unlock()
	params := map[string]any{"session_id": filter.SessionID, "subscription_id": subID}
	if filter.RunID != "" {
		params["run_id"] = filter.RunID
	}
	var result struct {
		SubscriptionID string `json:"subscription_id"`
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
	if result.SubscriptionID != "" && result.SubscriptionID != subID {
		c.mu.Lock()
		delete(c.subs, subID)
		c.subs[result.SubscriptionID] = sub
		c.mu.Unlock()
	}
	return sub, nil
}

func minDuration(a, b time.Duration) time.Duration {
	if a < b {
		return a
	}
	return b
}
