package dajieguo

import (
	"context"
	"errors"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRealSubprocess(t *testing.T) {
	bin := os.Getenv("DJG_BIN")
	if bin == "" {
		t.Skip("set DJG_BIN to the djg executable")
	}
	bin, err := filepath.Abs(bin)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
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
		if control, err := c.CancelRun(ctx, target); err != nil || control != "already_done" {
			t.Fatalf("cancel: %q %v", control, err)
		}
		if again, err := c.WaitRun(ctx, target); err != nil || again != finished {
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
		if !errors.Is(waitErr, context.DeadlineExceeded) {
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

func TestMissingExecutable(t *testing.T) {
	root := t.TempDir()
	if _, err := Connect(context.Background(), Options{Workspace: root, Executable: filepath.Join(root, "missing")}); err == nil {
		t.Fatal("missing executable started")
	}
}
