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
	"slices"
	"strconv"
	"sync"
	"time"
)

type Options struct {
	Workspace  string
	Executable string
	Env        []string
	Timeout    time.Duration
}

type Session struct {
	ID      string `json:"session_id"`
	Title   string `json:"title"`
	LastSeq string `json:"last_seq"`
}

type RunTarget struct {
	RootSessionID    string `json:"root_session_id"`
	RunID            string `json:"run_id"`
	ExpectedRevision string `json:"expected_revision"`
}

type RunFinished struct {
	Event        string `json:"event"`
	SessionID    string `json:"session_id"`
	RunID        string `json:"run_id"`
	Status       string `json:"status"`
	FinishReason string `json:"finish_reason,omitempty"`
	Text         string `json:"text,omitempty"`
}

type RPCError struct {
	Code       int
	ClientCode string
	Message    string
}

func (e *RPCError) Error() string { return e.Message }

type frame struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      string          `json:"id"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params"`
	Result  json.RawMessage `json:"result"`
	Error   *struct {
		Code    int    `json:"code"`
		Message string `json:"message"`
		Data    struct {
			ClientCode string `json:"client_code"`
		} `json:"data"`
	} `json:"error"`
}

type runKey struct{ session, run string }

type Client struct {
	cmd          *exec.Cmd
	stdin        io.WriteCloser
	timeout      time.Duration
	capabilities []string
	processDone  chan struct{}
	writeSlot    chan struct{}
	closeOnce    sync.Once

	mu        sync.Mutex
	err       error
	nextID    uint64
	pending   map[string]chan frame
	changed   chan struct{}
	finished  map[runKey]RunFinished
	completed []runKey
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
	cmd := exec.Command(opts.Executable, "serve", "--stdio")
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
		cmd: cmd, stdin: stdin, timeout: opts.Timeout,
		processDone: make(chan struct{}), writeSlot: make(chan struct{}, 1),
		pending: make(map[string]chan frame), changed: make(chan struct{}),
		finished: make(map[runKey]RunFinished),
	}
	go c.read(stdout)
	var info struct {
		Type            string `json:"type"`
		ProtocolVersion struct {
			Major int `json:"major"`
		} `json:"protocol_version"`
		Capabilities []string `json:"capabilities"`
	}
	err = c.request(ctx, "initialize", map[string]any{
		"protocol_version": map[string]int{"major": 1, "minor": 0}, "client_name": "dajieguo-go",
	}, &info)
	if err != nil || info.Type != "initialized" || info.ProtocolVersion.Major != 1 {
		c.kill()
		if err != nil {
			return nil, err
		}
		return nil, errors.New("unsupported djg client protocol")
	}
	c.capabilities = info.Capabilities
	return c, nil
}

func (c *Client) Capabilities() []string { return append([]string(nil), c.capabilities...) }

func (c *Client) Ping(ctx context.Context) (bool, error) {
	var result struct {
		Pong bool `json:"pong"`
	}
	err := c.request(ctx, "ping", nil, &result)
	return result.Pong, err
}

func (c *Client) CreateSession(ctx context.Context, workspace string) (Session, error) {
	var session Session
	err := c.request(ctx, "session/create", map[string]string{"workspace": workspace}, &session)
	return session, err
}

func (c *Client) ListSessions(ctx context.Context) ([]Session, error) {
	var result struct {
		Sessions []Session `json:"sessions"`
	}
	err := c.request(ctx, "session/list", nil, &result)
	return result.Sessions, err
}

func (c *Client) ResumeSession(ctx context.Context, sessionID string) (Session, error) {
	var session Session
	err := c.request(ctx, "session/resume", map[string]string{"session_id": sessionID}, &session)
	return session, err
}

func (c *Client) StartRun(ctx context.Context, sessionID, text string) (RunTarget, error) {
	var result struct {
		Target RunTarget `json:"target"`
	}
	err := c.request(ctx, "run/start", map[string]string{"session_id": sessionID, "text": text}, &result)
	return result.Target, err
}

func (c *Client) CancelRun(ctx context.Context, target RunTarget) (string, error) {
	var result struct {
		Result string `json:"result"`
	}
	err := c.request(ctx, "run/cancel", map[string]RunTarget{"target": target}, &result)
	return result.Result, err
}

func (c *Client) WaitRun(ctx context.Context, target RunTarget) (RunFinished, error) {
	for {
		c.mu.Lock()
		result, found := c.finished[runKey{target.RootSessionID, target.RunID}]
		err, changed := c.err, c.changed
		c.mu.Unlock()
		if found {
			return result, nil
		}
		if err != nil {
			return RunFinished{}, err
		}
		select {
		case <-changed:
		case <-ctx.Done():
			return RunFinished{}, ctx.Err()
		}
	}
}

func (c *Client) Close() {
	c.closeOnce.Do(func() {
		if c.request(context.Background(), "shutdown", nil, nil) == nil {
			timer := time.NewTimer(c.timeout)
			defer timer.Stop()
			select {
			case <-c.processDone:
				return
			case <-timer.C:
			}
		}
		c.kill()
	})
}

func (c *Client) kill() {
	c.cmd.Process.Kill()
	<-c.processDone
}

func (c *Client) request(ctx context.Context, method string, params, result any) error {
	ctx, cancel := context.WithTimeout(ctx, c.timeout)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return err
	}
	if method != "initialize" && method != "shutdown" && !slices.Contains(c.capabilities, method) {
		return &RPCError{-32601, "not_supported", "djg does not advertise " + method}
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
		return errors.New("djg request exceeds 1 MiB")
	}
	if err := c.write(ctx, append(data, '\n')); err != nil {
		return err
	}

	select {
	case response, open := <-reply:
		if !open {
			c.mu.Lock()
			defer c.mu.Unlock()
			return c.err
		}
		if r := response.Error; r != nil {
			return &RPCError{r.Code, r.Data.ClientCode, r.Message}
		}
		if result != nil {
			return json.Unmarshal(response.Result, result)
		}
		return nil
	case <-ctx.Done():
		return ctx.Err()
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
		deadline, _ := ctx.Deadline()
		_ = pipe.SetWriteDeadline(deadline)
	}
	written, err := c.stdin.Write(data)
	if written != len(data) {
		// 半帧留在 stdin 会破坏下一条请求。关闭该连接并返回写入错误。
		_ = c.cmd.Process.Kill()
		if err == nil {
			err = io.ErrShortWrite
		}
	}
	return err
}

func (c *Client) read(stdout io.ReadCloser) {
	scanner := bufio.NewScanner(stdout)
	scanner.Buffer(make([]byte, 64*1024), 8*1024*1024)
	failure := errors.New("djg closed its stdout")
	for scanner.Scan() {
		line := scanner.Bytes()
		if len(bytes.TrimSpace(line)) == 0 {
			continue
		}
		if err := c.receive(line); err != nil {
			failure = fmt.Errorf("invalid djg JSON-RPC response: %w", err)
			c.cmd.Process.Kill()
			break
		}
	}
	if err := scanner.Err(); err != nil {
		failure = fmt.Errorf("reading djg stdout: %w", err)
		c.cmd.Process.Kill()
	}
	c.mu.Lock()
	c.err = failure
	close(c.changed)
	for _, reply := range c.pending {
		close(reply)
	}
	c.mu.Unlock()
	stdout.Close()
	c.cmd.Wait()
	close(c.processDone)
}

func (c *Client) receive(line []byte) error {
	var msg frame
	if err := json.Unmarshal(line, &msg); err != nil {
		return err
	}
	if msg.JSONRPC != "2.0" {
		return errors.New("invalid JSON-RPC envelope")
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	switch {
	case msg.Method == "run/finished":
		var result RunFinished
		if err := json.Unmarshal(msg.Params, &result); err != nil {
			return err
		}
		if result.RunID == "" {
			return nil
		}
		key := runKey{result.SessionID, result.RunID}
		if _, found := c.finished[key]; !found {
			c.completed = append(c.completed, key)
		}
		c.finished[key] = result
		if len(c.completed) > 128 {
			delete(c.finished, c.completed[0])
			c.completed = c.completed[1:]
		}
		close(c.changed)
		c.changed = make(chan struct{})
	case msg.ID != "":
		if reply := c.pending[msg.ID]; reply != nil {
			select {
			case reply <- msg:
			default:
			}
		}
	}
	return nil
}
