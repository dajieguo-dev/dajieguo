package dajieguo

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"
)

const testPricingTOML = `
[[billing.prices]]
provider_id = "fixture"
model_id = "fixture"
currency = "USD"
input = 1000000
cache_read = 100000
cache_write = 1000000
output = 2000000
`

func fixturesPath(name string) string {
	return filepath.Join("..", "fixtures", name)
}

func readJSONFixture(t *testing.T, name string) map[string]any {
	t.Helper()
	raw, err := os.ReadFile(fixturesPath(name))
	if err != nil {
		t.Fatalf("read fixture %s: %v", name, err)
	}
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatalf("parse fixture %s: %v", name, err)
	}
	return m
}

func TestSharedProtocolAndVersionFixtures(t *testing.T) {
	samples := readJSONFixture(t, "sdk_protocol_samples.json")
	h := samples["historical"].(map[string]any)
	exp := samples["expect"].(map[string]any)
	summary := h["session_summary"].(map[string]any)
	if summary["session_id"] != exp["session_id"] || summary["title"] != exp["title"] || summary["last_seq"] != exp["last_seq"] {
		t.Fatalf("session summary mismatch: %v", summary)
	}
	fin := h["run_finished"].(map[string]any)
	if fin["status"] != exp["finished_status"] || fin["text"] != exp["finished_text"] {
		t.Fatalf("run_finished mismatch: %v", fin)
	}
	usage := h["run_finished_with_usage"].(map[string]any)
	if usage["request_count"].(float64) != exp["usage_request_count"].(float64) ||
		usage["total_tokens"].(float64) != exp["usage_total_tokens"].(float64) ||
		math.Abs(usage["cost"].(float64)-exp["usage_cost"].(float64)) > 1e-12 {
		t.Fatalf("usage sample mismatch: %v", usage)
	}
	idemParams := h["run_start_idempotent"].(map[string]any)["params"].(map[string]any)
	if _, ok := idemParams[exp["idempotency_wire_key"].(string)]; !ok {
		t.Fatalf("missing idempotency wire field: %v", idemParams)
	}

	versions := readJSONFixture(t, "sdk_version_cases.json")
	cv := versions["client_version"].(map[string]any)
	if int(cv["major"].(float64)) != ClientProtocolMajor || int(cv["minor"].(float64)) != ClientProtocolMinor {
		t.Fatalf("client version mismatch: %v", cv)
	}
	for _, raw := range versions["cases"].([]any) {
		c := raw.(map[string]any)
		host, req := c["host"].(map[string]any), c["required"].(map[string]any)
		got := SupportsProtocolVersion(int(host["major"].(float64)), int(host["minor"].(float64)), int(req["major"].(float64)), int(req["minor"].(float64)))
		if got != c["supported"].(bool) {
			t.Fatalf("version case mismatch: %v", c)
		}
	}

	errs := readJSONFixture(t, "sdk_error_cases.json")
	classes := map[string]int{}
	for name := range errs["local_classes"].(map[string]any) {
		classes[name] = 1
	}
	cats := map[string]string{
		"TimeoutError":       (&TimeoutError{}).Category(),
		"DisconnectedError":  (&DisconnectedError{}).Category(),
		"ProtocolError":      (&ProtocolError{}).Category(),
		"TaskFailedError":    (&TaskFailedError{}).Category(),
		"ResultExpiredError": (&ResultExpiredError{}).Category(),
	}
	for name, want := range errs["local_classes"].(map[string]any) {
		if cats[name] != want.(string) || classes[name] != 1 {
			t.Fatalf("category mismatch for %s", name)
		}
	}
}

func TestRPCErrorSentinels(t *testing.T) {
	// 验证 errors.Is / errors.As 链路（ResultExpiredError 包装 *RPCError）。
	rpc := &RPCError{Code: -32010, ClientCode: "result_expired", Message: "expired"}
	err := &ResultExpiredError{Message: rpc.Message, RPC: rpc}
	if !errors.Is(err, ErrResultExpired) {
		t.Fatal("errors.Is(ErrResultExpired) failed")
	}
	var target *RPCError
	if !errors.As(err, &target) || target.ClientCode != "result_expired" {
		t.Fatalf("errors.As(*RPCError) failed: %v", target)
	}
}

func pythonBin(t *testing.T) string {
	t.Helper()
	if p := os.Getenv("PYTHON"); p != "" {
		return p
	}
	candidates := []string{"python3", "python"}
	if runtime.GOOS == "windows" {
		candidates = []string{"python", "python3"}
	}
	for _, c := range candidates {
		if p, err := exec.LookPath(c); err == nil {
			return p
		}
	}
	t.Fatal("python executable not found for fake server tests")
	return ""
}

func fakeLauncher(t *testing.T, dir string) string {
	t.Helper()
	raw, err := os.ReadFile(fixturesPath("fake_stdio_server.py"))
	if err != nil {
		t.Fatal(err)
	}
	script := filepath.Join(dir, "fake_stdio_server.py")
	if err := os.WriteFile(script, raw, 0600); err != nil {
		t.Fatal(err)
	}
	py := pythonBin(t)
	if runtime.GOOS == "windows" {
		p := filepath.Join(dir, "fake-djg.cmd")
		content := fmt.Sprintf("@echo off\r\n\"%s\" \"%s\" %%*\r\n", py, script)
		if err := os.WriteFile(p, []byte(content), 0600); err != nil {
			t.Fatal(err)
		}
		return p
	}
	p := filepath.Join(dir, "fake-djg")
	content := fmt.Sprintf("#!/bin/sh\nexec \"%s\" \"%s\" \"$@\"\n", py, script)
	if err := os.WriteFile(p, []byte(content), 0700); err != nil {
		t.Fatal(err)
	}
	return p
}

func connectFake(t *testing.T, mode string, extraEnv ...string) (*Client, string) {
	t.Helper()
	dir, err := os.MkdirTemp("", "djg_fake_")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	launcher := fakeLauncher(t, dir)
	env := append([]string{"FAKE_MODE=" + mode}, extraEnv...)
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	c, err := Connect(ctx, Options{
		Workspace: dir, Executable: launcher, Timeout: 3 * time.Second, WaitTimeout: 3 * time.Second, Env: env,
	})
	if err != nil {
		t.Fatalf("connect fake %s: %v", mode, err)
	}
	t.Cleanup(func() { c.Close() })
	return c, dir
}

func TestSharedErrorMappingViaFakeChild(t *testing.T) {
	fixture := readJSONFixture(t, "sdk_error_cases.json")
	for _, raw := range fixture["cases"].([]any) {
		c := raw.(map[string]any)
		errObj := c["error"].(map[string]any)
		rawErr, _ := json.Marshal(errObj)
		client, _ := connectFake(t, "error_rpc", "FAKE_ERROR_JSON="+string(rawErr))
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		_, err := client.Ping(ctx)
		cancel()
		if err == nil {
			t.Fatalf("expected error for case %v", c["name"])
		}
		wantClass := c["expected_class"].(string)
		var matched bool
		switch wantClass {
		case "ResultExpiredError":
			var e *ResultExpiredError
			matched = errors.As(err, &e) && e.Category() == c["expected_category"]
			matched = matched && errors.Is(err, ErrResultExpired)
		case "RunNotFoundError":
			var e *RunNotFoundError
			matched = errors.As(err, &e) && e.Category() == c["expected_category"] && errors.Is(err, ErrRunNotFound)
		case "TaskFailedError":
			var e *TaskFailedError
			matched = errors.As(err, &e) && e.Category() == c["expected_category"] && errors.Is(err, ErrTaskFailed)
		case "RpcError":
			var re *ResultExpiredError
			var nf *RunNotFoundError
			var tf *TaskFailedError
			var rpc *RPCError
			matched = errors.As(err, &rpc) && rpc.Category() == "rpc" && !errors.As(err, &re) && !errors.As(err, &nf) && !errors.As(err, &tf)
		}
		if !matched {
			t.Fatalf("class/category mismatch for %s: %T %v", c["name"], err, err)
		}
		var rpc *RPCError
		if !errors.As(err, &rpc) || rpc.Code != int(c["rpc_code"].(float64)) {
			t.Fatalf("rpc code mismatch for %s: %v", c["name"], err)
		}
		if cc, ok := c["client_code"].(string); ok && rpc.ClientCode != cc {
			t.Fatalf("client_code mismatch: got %s want %s", rpc.ClientCode, cc)
		}
		if detail, ok := c["data_detail"].(string); ok && rpc.Data["detail"] != detail {
			t.Fatalf("data.detail mismatch: %v", rpc.Data)
		}
		client.Close()
	}
}

func TestTimeoutRetryReusesSameIdempotencyKeyOverWire(t *testing.T) {
	logPath := filepath.Join(t.TempDir(), "starts.log")
	c, _ := connectFake(t, "dedup_slow", "FAKE_LOG="+logPath)
	ctx := context.Background()
	_, err := c.StartRunWithOptions(ctx, "s-1", "hello", StartRunOptions{IdempotencyKey: "key-A", Timeout: 60 * time.Millisecond})
	if !errors.Is(err, ErrTimeout) || !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("expected timeout on slow start, got %v", err)
	}
	time.Sleep(450 * time.Millisecond)
	first, err := c.StartRunWithOptions(ctx, "s-1", "hello", StartRunOptions{IdempotencyKey: "key-A", Timeout: 3 * time.Second})
	if err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	results := make([]RunTarget, 4)
	for i := 0; i < 4; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			r, err := c.StartRunWithOptions(ctx, "s-1", "hello", StartRunOptions{IdempotencyKey: "key-A", Timeout: 3 * time.Second})
			if err != nil {
				t.Errorf("concurrent retry: %v", err)
				return
			}
			results[i] = r
		}(i)
	}
	wg.Wait()
	for _, r := range results {
		if r.RunID != first.RunID {
			t.Fatalf("run_id mismatch: %v vs %v", r.RunID, first.RunID)
		}
	}
	time.Sleep(200 * time.Millisecond)
	raw, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	if len(lines) < 2 {
		t.Fatalf("expected both timed-out request and retry on server, got %d", len(lines))
	}
	var last struct {
		Key       string `json:"idempotency_key"`
		RunID     string `json:"run_id"`
		ExecCount int    `json:"exec_count"`
	}
	for _, line := range lines {
		var rec struct {
			Key       string `json:"idempotency_key"`
			RunID     string `json:"run_id"`
			ExecCount int    `json:"exec_count"`
		}
		if err := json.Unmarshal([]byte(line), &rec); err != nil {
			t.Fatal(err)
		}
		if rec.Key != "key-A" || rec.RunID != first.RunID {
			t.Fatalf("unexpected record: %s", line)
		}
		last.Key, last.RunID, last.ExecCount = rec.Key, rec.RunID, rec.ExecCount
	}
	if last.ExecCount != 1 {
		t.Fatalf("expected exec_count=1, got %d", last.ExecCount)
	}
	c.Close()
}

func TestProtocolLimitsAndResourceLifecycle(t *testing.T) {
	// 未知响应 id → ProtocolError，并发 Close 安全幂等
	c, _ := connectFake(t, "unknown_id")
	if _, err := c.Ping(context.Background()); !errors.Is(err, ErrProtocol) {
		t.Fatalf("unknown id: got %v", err)
	}
	var wg sync.WaitGroup
	for i := 0; i < 10; i++ {
		wg.Add(1)
		go func() { defer wg.Done(); c.Close() }()
	}
	wg.Wait()
	c.Close()

	// 超时后退休 id 忽略迟到响应
	c2, _ := connectFake(t, "late_response")
	ctx150, cancel150 := context.WithTimeout(context.Background(), 150*time.Millisecond)
	_, err := c2.Ping(ctx150)
	cancel150()
	if !errors.Is(err, ErrTimeout) {
		t.Fatalf("expected timeout, got %v", err)
	}
	c2.mu.Lock()
	pendingLen := len(c2.pending)
	c2.mu.Unlock()
	if pendingLen != 0 {
		t.Fatalf("pending table not cleaned: %d", pendingLen)
	}
	if ok, err := c2.Ping(context.Background()); err != nil || !ok {
		t.Fatalf("healthy ping after timeout failed: %v", err)
	}
	time.Sleep(600 * time.Millisecond)
	if ok, err := c2.Ping(context.Background()); err != nil || !ok {
		t.Fatalf("late response poisoned connection: %v", err)
	}
	c2.Close()

	// 8 MiB 内大帧通过，超大帧 ProtocolError；UTF-8 跨 chunk 正常；非法 JSON ProtocolError
	c3, _ := connectFake(t, "oversized")
	if ok, err := c3.Ping(context.Background()); err != nil || !ok {
		t.Fatalf("near-8MiB valid line failed: %v", err)
	}
	if _, err := c3.Ping(context.Background()); !errors.Is(err, ErrProtocol) {
		t.Fatalf("oversized line: got %v", err)
	}
	c3.Close()

	c4, _ := connectFake(t, "utf8_split")
	if ok, err := c4.Ping(context.Background()); err != nil || !ok {
		t.Fatalf("utf8 split failed: %v", err)
	}
	c4.Close()

	c5, _ := connectFake(t, "invalid_json")
	if _, err := c5.Ping(context.Background()); !errors.Is(err, ErrProtocol) {
		t.Fatalf("invalid json: got %v", err)
	}
	c5.Close()

	// 半帧 EOF → DisconnectedError（opts.Timeout 为 3s，若误走超时会得到 TimeoutError）
	c6, _ := connectFake(t, "half_frame")
	if _, err := c6.Ping(context.Background()); !errors.Is(err, ErrDisconnected) {
		t.Fatalf("half frame EOF: got %v", err)
	}
	c6.Close()

	// SIGKILL 异常退出 → 挂起请求立即 DisconnectedError 而不是 10s 超时
	c7, _ := connectFake(t, "crash")
	t0 := time.Now()
	if _, err := c7.Ping(context.Background()); !errors.Is(err, ErrDisconnected) {
		t.Fatalf("crash ping: got %v", err)
	}
	if time.Since(t0) > 2*time.Second {
		t.Fatalf("crash took too long: %v", time.Since(t0))
	}
	var wg7 sync.WaitGroup
	for i := 0; i < 10; i++ {
		wg7.Add(1)
		go func() { defer wg7.Done(); c7.Close() }()
	}
	wg7.Wait()

	// 无响应子进程：请求超时清理挂起表，并发 Close 后挂起请求立即返回错误
	c8, _ := connectFake(t, "unresponsive")
	for i := 0; i < 3; i++ {
		ctx, cancel := context.WithTimeout(context.Background(), 120*time.Millisecond)
		_, err := c8.Ping(ctx)
		cancel()
		if !errors.Is(err, ErrTimeout) {
			t.Fatalf("unresponsive ping: got %v", err)
		}
		c8.mu.Lock()
		n := len(c8.pending)
		c8.mu.Unlock()
		if n != 0 {
			t.Fatalf("pending leaked: %d", n)
		}
	}
	doneCh := make(chan error, 5)
	for i := 0; i < 5; i++ {
		go func() {
			_, err := c8.Ping(context.Background())
			doneCh <- err
		}()
	}
	time.Sleep(50 * time.Millisecond)
	var wg8 sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg8.Add(1)
		go func() { defer wg8.Done(); c8.Close() }()
	}
	wg8.Wait()
	for i := 0; i < 5; i++ {
		select {
		case err := <-doneCh:
			if err == nil {
				t.Fatal("inflight request unexpectedly succeeded")
			}
		case <-time.After(2 * time.Second):
			t.Fatal("inflight request hung after Close")
		}
	}
}

func TestMissingExecutable(t *testing.T) {
	root := t.TempDir()
	if _, err := Connect(context.Background(), Options{Workspace: root, Executable: filepath.Join(root, "missing")}); err == nil {
		t.Fatal("missing executable started")
	}
}

func TestRealSubprocess(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	if bin == "" {
		t.Skip("set DJG_BIN to the djg executable")
	}
	bin, err := filepath.Abs(bin)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	root := t.TempDir()
	home := filepath.Join(root, "data")
	config := os.Getenv("DJG_TEST_CONFIG")
	expectedStatus := "failed"
	if config != "" {
		expectedStatus = "done"
		if err := os.Mkdir(home, 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(home, "config.toml"), []byte(config), 0600); err != nil {
			t.Fatal(err)
		}
	}
	c, err := Connect(ctx, Options{Workspace: root, Executable: bin, Env: []string{"DAJIEGUO_HOME=" + home}})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	if pong, err := c.Ping(ctx); err != nil || !pong {
		t.Fatalf("ping: %t %v", pong, err)
	}
	if sessions, err := c.ListSessions(ctx); err != nil || len(sessions) != 0 {
		t.Fatalf("initial sessions: %v %v", sessions, err)
	}
	_, err = c.CreateSession(ctx, "..")
	var rpc *RPCError
	if !errors.As(err, &rpc) || rpc.ClientCode != "unauthorized" {
		t.Fatalf("workspace denial: %v", err)
	}

	var targets []RunTarget
	for i := 0; i < 2; i++ {
		s, err := c.CreateSession(ctx, ".")
		if err != nil {
			t.Fatal(err)
		}
		resumed, err := c.ResumeSession(ctx, s.ID)
		if err != nil || s.ID != resumed.ID || resumed.LastSeq == "" {
			t.Fatalf("resumed session: %v %v", resumed, err)
		}
		target, err := c.StartRun(ctx, s.ID, "offline")
		if err != nil || target.ExpectedRevision == "" {
			t.Fatalf("start: %v %v", target, err)
		}
		targets = append(targets, target)
	}
	if sessions, err := c.ListSessions(ctx); err != nil || len(sessions) != 2 {
		t.Fatalf("sessions after creation: %v %v", sessions, err)
	}
	for _, target := range targets {
		finished, err := c.WaitRun(ctx, target)
		if err != nil || finished.RunID != target.RunID || finished.SessionID != target.RootSessionID || finished.Status != expectedStatus {
			t.Fatalf("terminal for %v: %v %v", target, finished, err)
		}
		if config != "" && finished.Text != "loopback reply" {
			t.Fatalf("unexpected completion: %v", finished)
		}
		if config != "" && (finished.RequestCount != 1 || finished.InputTokens != 12 || finished.OutputTokens != 3 || finished.TotalTokens != 15) {
			t.Fatalf("D09 usage mismatch: %+v", finished)
		}
		if config == "" {
			if _, err := c.WaitRunStrict(ctx, target); !errors.Is(err, ErrTaskFailed) {
				t.Fatalf("WaitRunStrict expected ErrTaskFailed, got %v", err)
			}
		}
		if control, err := c.CancelRun(ctx, target); err != nil || control != "already_done" {
			t.Fatalf("cancel: %q %v", control, err)
		}
		if again, err := c.WaitRun(ctx, target); err != nil || !reflect.DeepEqual(again, finished) {
			t.Fatalf("repeated wait: %v %v", again, err)
		}
	}
	if config != "" {
		session, err := c.CreateSession(ctx, ".")
		if err != nil {
			t.Fatal(err)
		}
		target, err := c.StartRun(ctx, session.ID, "hold")
		if err != nil {
			t.Fatal(err)
		}
		waitCtx, stopWaiting := context.WithTimeout(ctx, 10*time.Millisecond)
		_, waitErr := c.WaitRun(waitCtx, target)
		stopWaiting()
		if !errors.Is(waitErr, context.DeadlineExceeded) || !errors.Is(waitErr, ErrTimeout) {
			t.Fatalf("wait timeout: %v", waitErr)
		}
		if control, err := c.CancelRun(ctx, target); err != nil || control != "accepted" {
			t.Fatalf("cancel active run: %q %v", control, err)
		}
		if result, err := c.WaitRun(ctx, target); err != nil || result.Status != "interrupted" {
			t.Fatalf("interrupted run: %v %v", result, err)
		}
	}
	c.Close()
	if _, err := c.Ping(ctx); err == nil {
		t.Fatal("request after closure succeeded")
	}
}

func modelBaseURL(t *testing.T, config string) string {
	t.Helper()
	idx := strings.Index(config, "base_url = \"")
	if idx < 0 {
		t.Fatal("base_url not found in config")
	}
	rest := config[idx+len("base_url = \""):]
	end := strings.Index(rest, "\"")
	return rest[:end]
}

func modelCount(t *testing.T, config, marker string) int {
	t.Helper()
	u := strings.TrimSuffix(modelBaseURL(t, config), "/v1") + "/__count?marker=" + url.QueryEscape(marker)
	hc := &http.Client{Timeout: 5 * time.Second}
	resp, err := hc.Get(u)
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	var body struct {
		Count int `json:"count"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&body); err != nil {
		t.Fatal(err)
	}
	return body.Count
}

func TestCrossEvictionAndServerExpiry(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	if bin == "" {
		t.Skip("set DJG_BIN")
	}
	root := t.TempDir()
	home := filepath.Join(root, "data")
	if err := os.Mkdir(home, 0700); err != nil {
		t.Fatal(err)
	}
	config := os.Getenv("DJG_TEST_CONFIG")
	if err := os.WriteFile(filepath.Join(home, "config.toml"), []byte(config), 0600); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	c, err := Connect(ctx, Options{
		Workspace: root, Executable: bin, Env: []string{"DAJIEGUO_HOME=" + home}, CacheCapacity: 8, WaitTimeout: 15 * time.Second,
	})
	if err != nil {
		t.Fatal(err)
	}
	sess, _ := c.CreateSession(ctx, ".")
	var targets []RunTarget
	wantStatus := "failed"
	for i := 0; i < 135; i++ {
		target, err := c.StartRun(ctx, sess.ID, fmt.Sprintf("echo:go-%d", i))
		if err != nil {
			t.Fatal(err)
		}
		res, err := c.WaitRun(ctx, target)
		if err != nil {
			t.Fatal(err)
		}
		if config != "" {
			wantStatus = "done"
			wantText := fmt.Sprintf("go-%d", i)
			if res.Status != wantStatus || res.Text != wantText {
				t.Fatalf("run %d got %+v", i, res)
			}
		}
		targets = append(targets, target)
	}
	for _, idx := range []int{0, 1, 63, 127, 134} {
		got, err := c.WaitRun(ctx, targets[idx])
		if err != nil || got.RunID != targets[idx].RunID || got.Status != wantStatus {
			t.Fatalf("cross-eviction wait idx %d: %+v %v", idx, got, err)
		}
		if config != "" && got.Text != fmt.Sprintf("go-%d", idx) {
			t.Fatalf("cross-eviction wrong text: %+v", got)
		}
	}
	if _, err := c.RunStatus(ctx, RunTarget{RootSessionID: sess.ID, RunID: "no-such-run"}); !errors.Is(err, ErrRunNotFound) {
		t.Fatalf("expected RunNotFoundError from RunStatus, got %v", err)
	}
	t0 := time.Now()
	if _, err := c.WaitRun(ctx, RunTarget{RootSessionID: sess.ID, RunID: "no-such-run", ExpectedRevision: "1"}); !errors.Is(err, ErrRunNotFound) {
		t.Fatalf("expected RunNotFoundError from WaitRun, got %v", err)
	}
	if time.Since(t0) > 3*time.Second {
		t.Fatal("wait on nonexistent run took too long")
	}
	c.Close()

	// 服务端容量 16 时淘汰最旧结果。
	home2 := filepath.Join(root, "data2")
	if err := os.Mkdir(home2, 0700); err != nil {
		t.Fatal(err)
	}
	_ = os.WriteFile(filepath.Join(home2, "config.toml"), []byte(config), 0600)
	small, err := Connect(ctx, Options{
		Workspace: root, Executable: bin,
		Env: []string{"DAJIEGUO_HOME=" + home2, "DJG_SERVE_RESULT_CAPACITY=16"}, CacheCapacity: 8,
	})
	if err != nil {
		t.Fatal(err)
	}
	defer small.Close()
	s2, _ := small.CreateSession(ctx, ".")
	var first, last RunTarget
	for i := 0; i < 24; i++ {
		tr, err := small.StartRun(ctx, s2.ID, "echo:cap")
		if err != nil {
			t.Fatal(err)
		}
		if _, err := small.WaitRun(ctx, tr); err != nil {
			t.Fatal(err)
		}
		if i == 0 {
			first = tr
		}
		last = tr
	}
	if _, err := small.WaitRun(ctx, first); !errors.Is(err, ErrResultExpired) {
		t.Fatalf("expected ErrResultExpired, got %v", err)
	}
	if _, err := small.WaitRun(ctx, last); err != nil {
		t.Fatalf("last run should still be cached: %v", err)
	}
}

func TestIdempotencyModelOnceAndPagination(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	config := os.Getenv("DJG_TEST_CONFIG")
	if bin == "" || config == "" {
		t.Skip("requires DJG_BIN and loopback model config")
	}
	root := t.TempDir()
	home := filepath.Join(root, "data")
	_ = os.Mkdir(home, 0700)
	_ = os.WriteFile(filepath.Join(home, "config.toml"), []byte(config), 0600)
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	c, err := Connect(ctx, Options{Workspace: root, Executable: bin, Env: []string{"DAJIEGUO_HOME=" + home}})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	sess, _ := c.CreateSession(ctx, ".")
	token := fmt.Sprintf("tok-%d", time.Now().UnixNano())
	prompt := "echo:once-" + token
	key := "idem-" + token

	// 并发相同 key 启动返回同一 run_id，模型只执行一次。
	const n = 8
	var wg sync.WaitGroup
	runs := make([]RunTarget, n)
	errs := make([]error, n)
	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			runs[i], errs[i] = c.StartRunWithOptions(ctx, sess.ID, prompt, StartRunOptions{IdempotencyKey: key})
		}(i)
	}
	wg.Wait()
	for i := 0; i < n; i++ {
		if errs[i] != nil || runs[i].RunID != runs[0].RunID {
			t.Fatalf("concurrent idempotent start mismatch: %v", errs[i])
		}
	}
	// 顺序重发同样去重。
	again, err := c.StartRunWithOptions(ctx, sess.ID, prompt, StartRunOptions{IdempotencyKey: key})
	if err != nil || again.RunID != runs[0].RunID {
		t.Fatalf("sequential idempotent start mismatch: %v", err)
	}
	res, err := c.WaitRun(ctx, runs[0])
	if err != nil || res.Text != "once-"+token {
		t.Fatalf("wait idempotent run: %+v %v", res, err)
	}
	time.Sleep(150 * time.Millisecond)
	if got := modelCount(t, config, token); got != 1 {
		t.Fatalf("model executed %d times, expected 1", got)
	}
	if _, err := c.StartRunWithOptions(ctx, sess.ID, "other text", StartRunOptions{IdempotencyKey: key}); err == nil {
		t.Fatal("expected invalid_request on mismatched idempotency params")
	} else {
		var rpc *RPCError
		if !errors.As(err, &rpc) || rpc.ClientCode != "invalid_request" {
			t.Fatalf("expected invalid_request RPCError, got %v", err)
		}
	}

	for i := 0; i < 10; i++ {
		_, _ = c.CreateSession(ctx, ".")
	}
	all, err := c.ListSessions(ctx)
	if err != nil || len(all) != 11 {
		t.Fatalf("ListSessions all: %d %v", len(all), err)
	}
	var seen []string
	cursor := ""
	for {
		page, err := c.ListSessionsPage(ctx, PageOptions{Limit: 3, Cursor: cursor})
		if err != nil {
			t.Fatal(err)
		}
		for _, s := range page.Sessions {
			seen = append(seen, s.ID)
		}
		if page.NextCursor == "" {
			break
		}
		cursor = page.NextCursor
	}
	if len(seen) != 11 {
		t.Fatalf("paged count: %d", len(seen))
	}
	uniq := map[string]bool{}
	for _, id := range seen {
		uniq[id] = true
	}
	if len(uniq) != 11 {
		t.Fatalf("duplicate in pages: %v", uniq)
	}
	iterCount := 0
	if err := c.IterSessions(ctx, 4, func(Session) bool { iterCount++; return true }); err != nil || iterCount != 11 {
		t.Fatalf("IterSessions count %d err %v", iterCount, err)
	}
}

func TestStreamingAndCost(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	config := os.Getenv("DJG_TEST_CONFIG")
	if bin == "" || config == "" {
		t.Skip("requires DJG_BIN and loopback model config")
	}
	root := t.TempDir()
	home := filepath.Join(root, "data")
	_ = os.Mkdir(home, 0700)
	_ = os.WriteFile(filepath.Join(home, "config.toml"), []byte(config+testPricingTOML), 0600)
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	c, err := Connect(ctx, Options{Workspace: root, Executable: bin, Env: []string{"DAJIEGUO_HOME=" + home}})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	sid := (mustSession(t, ctx, c, ".")).ID
	sub, err := c.SubscribeEvents(ctx, EventFilter{SessionID: sid})
	if err != nil {
		t.Fatal(err)
	}
	wantText := "中文 Go 流式增量"
	target, err := c.StartRun(ctx, sid, "echo:"+wantText)
	if err != nil {
		t.Fatal(err)
	}
	var deltas strings.Builder
	var sawResult bool
	deadline := time.Now().Add(10 * time.Second)
	for time.Now().Before(deadline) && !sawResult {
		evCtx, cancelNext := context.WithTimeout(ctx, 5*time.Second)
		ev, err := sub.Next(evCtx)
		cancelNext()
		if err != nil {
			t.Fatalf("sub.Next: %v", err)
		}
		if ev.Category == "delta" {
			deltas.WriteString(ev.Delta)
		}
		if ev.Category == "result" && ev.RunID == target.RunID {
			sawResult = true
			if ev.RequestCount != 1 || ev.InputTokens != 12 || ev.OutputTokens != 3 || ev.TotalTokens != 15 {
				t.Fatalf("result event usage fields: %+v", ev)
			}
		}
	}
	if deltas.String() != wantText || !sawResult {
		t.Fatalf("streaming deltas got %q want %q (result=%v)", deltas.String(), wantText, sawResult)
	}
	fin, err := c.WaitRun(ctx, target)
	if err != nil || math.Abs(fin.Cost-0.000018) > 1e-9 || fin.Currency != "USD" || fin.TotalTokens != 15 {
		t.Fatalf("D09 cost/usage mismatch: %+v err=%v", fin, err)
	}
	_ = sub.Close()
	_ = sub.Close()

	// 按 session 过滤不会收到其他会话事件。
	sidB := (mustSession(t, ctx, c, ".")).ID
	subB, err := c.SubscribeEvents(ctx, EventFilter{SessionID: sidB})
	if err != nil {
		t.Fatal(err)
	}
	defer subB.Close()
	_, _ = c.StartRun(ctx, sid, "echo:other-session")
	tB, _ := c.StartRun(ctx, sidB, "echo:for-b")
	for {
		ev, err := subB.Next(ctx)
		if err != nil {
			t.Fatal(err)
		}
		if ev.SessionID != sidB {
			t.Fatalf("received other session event: %+v", ev)
		}
		if ev.Category == "result" && ev.RunID == tB.RunID {
			break
		}
	}
}

func mustSession(t *testing.T, ctx context.Context, c *Client, ws string) Session {
	t.Helper()
	s, err := c.CreateSession(ctx, ws)
	if err != nil {
		t.Fatal(err)
	}
	return s
}

func TestQ07ChineseSpaceAndWindowsPathStrings(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	if bin == "" {
		t.Skip("DJG_BIN not set")
	}
	absBin, _ := filepath.Abs(bin)
	base := t.TempDir()
	ws := filepath.Join(base, "工作 区 with space")
	if err := os.MkdirAll(filepath.Join(ws, "子 目录"), 0700); err != nil {
		t.Fatal(err)
	}
	binDir := filepath.Join(base, "bin 目录")
	_ = os.Mkdir(binDir, 0700)
	exeName := "djg"
	if runtime.GOOS == "windows" {
		exeName = "djg.exe"
	}
	copied := filepath.Join(binDir, exeName)
	if err := os.Link(absBin, copied); err != nil {
		raw, rerr := os.ReadFile(absBin)
		if rerr != nil {
			t.Fatal(rerr)
		}
		if werr := os.WriteFile(copied, raw, 0755); werr != nil {
			t.Fatal(werr)
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	c, err := Connect(ctx, Options{
		Workspace: ws, Executable: copied, Env: []string{"DAJIEGUO_HOME=" + filepath.Join(base, "data home")},
	})
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	s1 := mustSession(t, ctx, c, ".")
	s2 := mustSession(t, ctx, c, "子 目录")
	if s1.ID == s2.ID {
		t.Fatal("expected distinct sessions")
	}
	if _, err := c.CreateSession(ctx, "C:\\Users\\张三\\space dir"); err == nil {
		t.Fatal("expected workspace rejection for Windows path string")
	} else {
		var rpc *RPCError
		if !errors.As(err, &rpc) {
			t.Fatalf("expected RPCError, got %T", err)
		}
	}
	if ok, err := c.Ping(ctx); err != nil || !ok {
		t.Fatalf("ping after path strings failed: %v", err)
	}
}
