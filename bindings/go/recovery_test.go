package dajieguo

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func anyStrings(v any) []string {
	arr, ok := v.([]any)
	if !ok {
		return nil
	}
	out := make([]string, 0, len(arr))
	for _, item := range arr {
		if s, ok := item.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func anyMaps(v any) []map[string]any {
	arr, ok := v.([]any)
	if !ok {
		return nil
	}
	out := make([]map[string]any, 0, len(arr))
	for _, item := range arr {
		if m, ok := item.(map[string]any); ok {
			out = append(out, m)
		}
	}
	return out
}

func eventSeqs(events []RunEvent) []string {
	out := make([]string, 0, len(events))
	for _, ev := range events {
		out = append(out, ev.Seq)
	}
	return out
}

func equalStrings(a, b []string) bool {
	if len(a) != len(b) {
		return false
	}
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

func TestGoHandshakePhasesStderrFloodAndStress(t *testing.T) {
	dir, err := os.MkdirTemp("", "djg_hst_")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	launcher := fakeLauncher(t, dir)

	// 1. initialize 就绪超时：独立预算、阶段字段、等待时长、未退出状态与 stderr 尾部。
	t0 := time.Now()
	_, err = Connect(context.Background(), Options{
		Workspace: dir, Executable: launcher, Timeout: 2 * time.Second, InitializeTimeout: 1 * time.Second,
		Env: []string{"FAKE_MODE=init_hang"},
	})
	if err == nil {
		t.Fatal("expected initialize timeout")
	}
	var te *TimeoutError
	if !errors.As(err, &te) {
		t.Fatalf("expected TimeoutError, got %T: %v", err, err)
	}
	if te.Phase != "initialize" || te.ChildExited || !strings.Contains(te.Message, "phase=initialize") ||
		!strings.Contains(te.StderrTail, "marker-123") || time.Since(t0) > 8*time.Second || te.Budget != time.Second {
		t.Fatalf("bad initialize timeout info: %+v", te)
	}
	if !errors.Is(err, ErrTimeout) || !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("timeout must match ErrTimeout and DeadlineExceeded: %v", err)
	}

	// 精确预算值：slow_init_ok 固定睡 0.8s，0.25s 预算必触发；给 5s 预算则握手成功。
	_, err = Connect(context.Background(), Options{
		Workspace: dir, Executable: launcher, Timeout: 3 * time.Second, InitializeTimeout: 250 * time.Millisecond,
		Env: []string{"FAKE_MODE=slow_init_ok"},
	})
	if !errors.As(err, &te) || te.Phase != "initialize" || te.Budget != 250*time.Millisecond {
		t.Fatalf("expected 250ms initialize budget timeout, got %v (%+v)", err, te)
	}

	// 2. 普通请求超时：phase=request，连接不被误杀。
	cu, _ := connectFake(t, "unresponsive")
	for i := 0; i < 3; i++ {
		ctx, cancel := context.WithTimeout(context.Background(), 120*time.Millisecond)
		_, perr := cu.Ping(ctx)
		cancel()
		var pte *TimeoutError
		if !errors.As(perr, &pte) || pte.Phase != "request" || !strings.Contains(perr.Error(), "method=ping") {
			t.Fatalf("bad request timeout: %+v %v", pte, perr)
		}
	}

	// 3. 启动即退出：快速断开失败并带 stderr 尾部，而不是等到握手超时。
	t0 = time.Now()
	_, err = Connect(context.Background(), Options{
		Workspace: dir, Executable: launcher, Timeout: 3 * time.Second,
		Env: []string{"FAKE_MODE=init_exit"},
	})
	if err == nil || time.Since(t0) > 8*time.Second || !strings.Contains(err.Error(), "marker-456") {
		t.Fatalf("expected fast child exit with stderr tail, after %v got %v", time.Since(t0), err)
	}

	// 4. 握手前 stderr 洪峰（每进程 2 MiB）：多进程并发不堵管道。
	for round := 0; round < 4; round++ {
		var wg sync.WaitGroup
		errs := make(chan error, 4)
		for i := 0; i < 4; i++ {
			wg.Add(1)
			go func() {
				defer wg.Done()
				subDir, merr := os.MkdirTemp("", "djg_flood_")
				if merr != nil {
					errs <- merr
					return
				}
				defer os.RemoveAll(subDir)
				l := fakeLauncher(t, subDir)
				c, cerr := Connect(context.Background(), Options{
					Workspace: subDir, Executable: l, InitializeTimeout: 15 * time.Second,
					Env: []string{"FAKE_MODE=stderr_flood"},
				})
				if cerr != nil {
					errs <- cerr
					return
				}
				_, perr := c.Ping(context.Background())
				c.Close()
				errs <- perr
			}()
		}
		wg.Wait()
		close(errs)
		for e := range errs {
			if e != nil {
				t.Fatalf("stderr flood handshake failed: %v", e)
			}
		}
	}

	// 5. 真实 djg 子进程握手 30 次串行 + 24 个并发。
	bin := os.Getenv("DJG_BIN")
	if bin == "" {
		t.Skip("DJG_BIN not set, skipping real binary handshake stress")
	}
	ws := t.TempDir()
	home := filepath.Join(ws, "home")
	for i := 0; i < 30; i++ {
		c, cerr := Connect(context.Background(), Options{
			Workspace: ws, Executable: bin, Timeout: 5 * time.Second, InitializeTimeout: 25 * time.Second,
			Env: []string{"DAJIEGUO_HOME=" + home},
		})
		if cerr != nil {
			t.Fatalf("sequential real handshake %d failed: %v", i, cerr)
		}
		c.Close()
	}
	var wg sync.WaitGroup
	errCh := make(chan error, 24)
	for i := 0; i < 24; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			c, cerr := Connect(context.Background(), Options{
				Workspace: ws, Executable: bin, Timeout: 5 * time.Second, InitializeTimeout: 25 * time.Second,
				Env: []string{"DAJIEGUO_HOME=" + home},
			})
			if cerr != nil {
				errCh <- cerr
				return
			}
			c.Close()
			errCh <- nil
		}()
	}
	wg.Wait()
	close(errCh)
	for e := range errCh {
		if e != nil {
			t.Fatalf("parallel real handshake failed: %v", e)
		}
	}
}

func connectContractGo(t *testing.T, mode string, extraEnv ...string) *Client {
	t.Helper()
	c, err := func() (*Client, error) {
		dir, err := os.MkdirTemp("", "djg_cfx_")
		if err != nil {
			return nil, err
		}
		t.Cleanup(func() { _ = os.RemoveAll(dir) })
		launcher := fakeLauncher(t, dir)
		fixtureAbs, err := filepath.Abs(fixturesPath("sdk_event_recovery_cases.json"))
		if err != nil {
			return nil, err
		}
		env := []string{
			"FAKE_MODE=" + mode,
			"FAKE_CONTRACT_FIXTURE=" + fixtureAbs,
		}
		env = append(env, extraEnv...)
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		return Connect(ctx, Options{
			Workspace: dir, Executable: launcher, Timeout: 5 * time.Second, InitializeTimeout: 5 * time.Second, Env: env,
		})
	}()
	if err != nil {
		t.Fatalf("connect contract fake %s: %v", mode, err)
	}
	t.Cleanup(func() { c.Close() })
	return c
}

func TestGoSharedEventRecoveryFixture(t *testing.T) {
	f := readJSONFixture(t, "sdk_event_recovery_cases.json")
	sid := f["session_id"].(string)
	c := connectContractGo(t, "contract")
	sub, err := c.SubscribeEvents(context.Background(), EventFilter{SessionID: sid})
	if err != nil {
		t.Fatal(err)
	}
	ctx5, cancel5 := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel5()
	var items []RunEvent
	for i := 0; i < 5; i++ {
		ev, err := sub.Next(ctx5)
		if err != nil {
			t.Fatalf("sub.Next: %v", err)
		}
		items = append(items, ev)
	}
	var committed []RunEvent
	var gaps []RunEvent
	for _, ev := range items {
		if ev.IsGap() {
			gaps = append(gaps, ev)
		} else {
			committed = append(committed, ev)
		}
	}
	expLive := f["expected_live"].(map[string]any)
	if !equalStrings(eventSeqs(committed), anyStrings(expLive["committed_seqs"])) {
		t.Fatalf("committed seqs got %v want %v", eventSeqs(committed), expLive["committed_seqs"])
	}
	if committed[0].Text != expLive["first_text"].(string) {
		t.Fatalf("dedup kept wrong duplicate payload: %+v", committed[0])
	}
	expGaps := anyMaps(expLive["gaps"])
	if len(gaps) != len(expGaps) {
		t.Fatalf("gaps count got %d want %d", len(gaps), len(expGaps))
	}
	for i, g := range gaps {
		if g.FromSeq != expGaps[i]["from_seq"] || g.ToSeq != expGaps[i]["to_seq"] ||
			g.Reason != expGaps[i]["reason"] || g.AfterSeq == "" {
			t.Fatalf("gap %d mismatch: %+v want %+v", i, g, expGaps[i])
		}
	}

	ct := f["cancel_target"].(map[string]any)
	target := RunTarget{
		RootSessionID: ct["root_session_id"].(string), RunID: ct["run_id"].(string),
		ExpectedRevision: ct["expected_revision"].(string),
	}
	if got, err := c.CancelRun(context.Background(), target); err != nil || got != f["cancel_result"] {
		t.Fatalf("cancel result got %q %v", got, err)
	}

	he := f["history_expect"].(map[string]any)
	pageLimit := int(he["page_limit"].(float64))
	page, err := c.ReadEventsPage(context.Background(), EventPageFilter{SessionID: sid, AfterSeq: "0", Limit: pageLimit})
	if err != nil {
		t.Fatal(err)
	}
	if !equalStrings(eventSeqs(page.Events), anyStrings(he["first_page_seqs"])) || page.NextAfterSeq != he["first_next_after_seq"] {
		t.Fatalf("bad first page: %+v", page)
	}
	page2, err := c.ReadEventsPage(context.Background(), EventPageFilter{SessionID: sid, Cursor: page.NextAfterSeq, Limit: pageLimit})
	if err != nil || len(page2.Events) == 0 || page2.Events[0].Seq != "4" {
		t.Fatalf("cursor page failed: %+v err=%v", page2, err)
	}
	all, err := c.ReadEvents(context.Background(), EventPageFilter{SessionID: sid, AfterSeq: "0", Limit: pageLimit})
	if err != nil || !equalStrings(eventSeqs(all), anyStrings(he["all_seqs"])) {
		t.Fatalf("auto pages mismatch got %v err=%v", eventSeqs(all), err)
	}
	tail, err := c.ReadEvents(context.Background(), EventPageFilter{
		SessionID: sid, AfterSeq: he["after_seq"].(string), Limit: 2,
	})
	if err != nil || !equalStrings(eventSeqs(tail), anyStrings(he["after_seqs"])) {
		t.Fatalf("after_seq backfill got %v err=%v", eventSeqs(tail), err)
	}
	filtered, err := c.ReadEvents(context.Background(), EventPageFilter{SessionID: sid, RunID: "run-b", Limit: 2})
	if err != nil || !equalStrings(eventSeqs(filtered), anyStrings(he["run_b_seqs"])) {
		t.Fatalf("run_id filtered backfill got %v err=%v", eventSeqs(filtered), err)
	}
	one, err := c.ReadEvents(context.Background(), EventPageFilter{SessionID: sid, Limit: pageLimit, MaxPages: 1})
	if err != nil || !equalStrings(eventSeqs(one), anyStrings(he["first_page_seqs"])) {
		t.Fatalf("max_pages=1 got %v err=%v", eventSeqs(one), err)
	}
	_ = sub.Close()

	// 断连后新连接按 run_id/session_id 查询权威终态。
	c1 := connectContractGo(t, "contract", "FAKE_EXIT_AFTER_LIVE=1")
	sub1, err := c1.SubscribeEvents(context.Background(), EventFilter{SessionID: sid})
	if err != nil {
		t.Fatal(err)
	}
	ctxD, cancelD := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancelD()
	for {
		if _, err := sub1.Next(ctxD); err != nil {
			break
		}
	}
	c2 := connectContractGo(t, "contract")
	for _, rawTerm := range f["terminals"].(map[string]any) {
		term := rawTerm.(map[string]any)
		got, err := c2.GetTerminal(context.Background(), sid, term["run_id"].(string))
		if err != nil {
			t.Fatal(err)
		}
		if term["status"] == "running" {
			if got != nil {
				t.Fatalf("running run must return nil terminal, got %+v", got)
			}
			continue
		}
		if got == nil || got.Status != term["status"] {
			t.Fatalf("terminal mismatch got %+v want %+v", got, term)
		}
	}
	if _, err := c2.GetTerminal(context.Background(), sid, "missing-run"); !errors.Is(err, ErrRunNotFound) {
		t.Fatalf("expected ErrRunNotFound, got %v", err)
	}
}

func TestGoBurstOverflowReportsGapsWithoutSilentSkip(t *testing.T) {
	f := readJSONFixture(t, "sdk_event_recovery_cases.json")
	sid := f["session_id"].(string)
	burst := f["burst"].(map[string]any)
	count := int(burst["count"].(float64))
	smallBuf := int(burst["max_buffer"].(float64))

	for _, bufSize := range []int{0, smallBuf} {
		c := connectContractGo(t, "contract_burst")
		sub, err := c.SubscribeEvents(context.Background(), EventFilter{SessionID: sid, BufferSize: bufSize})
		if err != nil {
			t.Fatal(err)
		}
		ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		var ordered []RunEvent
		for {
			ev, err := sub.Next(ctx)
			if err != nil {
				cancel()
				t.Fatalf("burst sub.Next ended early: %v", err)
			}
			ordered = append(ordered, ev)
			committedCount, skipped := 0, uint64(0)
			for _, item := range ordered {
				if item.IsGap() {
					skipped += item.Skipped
				} else {
					committedCount++
				}
			}
			if committedCount+int(skipped) >= count {
				break
			}
		}
		cancel()

		committedCount, skipped := 0, uint64(0)
		gapCount := 0
		for _, item := range ordered {
			if item.IsGap() {
				skipped += item.Skipped
				gapCount++
			} else {
				committedCount++
			}
		}
		if committedCount+int(skipped) != count || gapCount == 0 {
			t.Fatalf("overflow accounting mismatch committed=%d skipped=%d count=%d gaps=%d",
				committedCount, skipped, count, gapCount)
		}
		type interval struct{ lo, hi uint64 }
		var ranges []interval
		seenSeq := map[uint64]bool{}
		lastOut := uint64(0)
		for _, item := range ordered {
			if item.IsGap() {
				if item.AfterSeq == "" {
					t.Fatalf("gap missing after_seq: %+v", item)
				}
				if lo, ok := parseWireSeq(item.FromSeq); ok {
					hi, _ := parseWireSeq(item.ToSeq)
					ranges = append(ranges, interval{lo: lo, hi: hi})
				}
				continue
			}
			seq, _ := parseWireSeq(item.Seq)
			if seenSeq[seq] {
				t.Fatalf("duplicate committed seq delivered: %d", seq)
			}
			seenSeq[seq] = true
			for missing := lastOut + 1; missing < seq; missing++ {
				covered := false
				for _, r := range ranges {
					if r.lo <= missing && missing <= r.hi {
						covered = true
						break
					}
				}
				if !covered {
					t.Fatalf("silent gap before seq %d (missing %d, buffer=%d)", seq, missing, bufSize)
				}
			}
			if seq > lastOut {
				lastOut = seq
			}
		}
		_ = sub.Close()
	}
}
