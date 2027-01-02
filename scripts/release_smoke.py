#!/usr/bin/env python3
"""Q08 发布前功能冒烟：一次命令统一验收模型离线、存储清理、无人值守交付与 SDK stdio。

用法：
  python3 -B scripts/release_smoke.py
  python3 -B scripts/release_smoke.py --no-build          # 复用已编译产物快速复跑
  python3 -B scripts/release_smoke.py --keep              # 保留临时目录供调试
  python3 -B scripts/release_smoke.py --with-bindings-sdk # 追加完整 bindings/test_sdk.py 验收

所有子进程都在隔离的临时 DAJIEGUO_HOME 下运行，环境变量使用白名单并强制剔除密钥类变量；
未传 --keep 时 finally 清理全部临时目录，并清理 unattended-shipping 构建新生成的未跟踪 Cargo.lock。
"""

import argparse
import json
import os
import pathlib
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time


ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE_SUFFIX = ".exe" if os.name == "nt" else ""
CARGO_TIMEOUT = 1200

SECRET_ENV_MARKERS = ("API_KEY", "SECRET", "TOKEN", "PASSWORD", "PRIVATE_KEY", "ACCESS_KEY")


def target_dir():
    configured = os.environ.get("CARGO_TARGET_DIR")
    return pathlib.Path(configured).resolve() if configured else (ROOT / "target")


def clean_env(home_dir, fake_home):
    """只继承运行与编译必需的非密钥变量，并强制设置临时 DAJIEGUO_HOME 与 HOME。"""
    allow = {
        "PATH", "TMPDIR", "TMP", "TEMP", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
        "SYSTEMROOT", "COMSPEC", "WINDIR", "PATHEXT", "OS",
        "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO", "RUSTC", "RUSTFLAGS", "CARGO_TARGET_DIR",
        "RUSTC_WRAPPER", "CARGO_BUILD_RUSTFLAGS",
        "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET", "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH",
        "CC", "CXX", "CFLAGS", "CXXFLAGS", "AR", "PKG_CONFIG", "PKG_CONFIG_PATH", "LIBCLANG_PATH",
        "GOPATH", "GOCACHE", "GOMODCACHE", "GOPROXY",
    }
    real_home = pathlib.Path(os.environ.get("HOME") or str(pathlib.Path.home()))
    env = {}
    for key in allow:
        value = os.environ.get(key)
        if value:
            env[key] = value
    # 显式指向真实工具链缓存，允许把 HOME 隔离到临时目录。
    env.setdefault("CARGO_HOME", str(real_home / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(real_home / ".rustup"))
    env["HOME"] = str(fake_home)
    env["DAJIEGUO_HOME"] = str(home_dir)
    env["USERPROFILE"] = str(home_dir)
    assert not any(marker in key for key in env for marker in SECRET_ENV_MARKERS), f"secret env leaked: {list(env)}"
    return env


class StepFailure(Exception):
    def __init__(self, message, stdout="", stderr=""):
        super().__init__(message)
        self.stdout = stdout or ""
        self.stderr = stderr or ""


def tail(text, max_chars=6000, max_lines=60):
    lines = text.splitlines()[-max_lines:]
    out = "\n".join(lines)
    return out[-max_chars:]


def run_checked(cmd, env, cwd, timeout, marker=None, label="command"):
    try:
        proc = subprocess.run(
            [str(c) for c in cmd], cwd=str(cwd), env=env, capture_output=True, text=True, timeout=timeout
        )
    except subprocess.TimeoutExpired as exc:
        out = (exc.stdout or b"").decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = (exc.stderr or b"").decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        raise StepFailure(f"{label} timed out after {timeout}s", out, err) from exc
    if proc.returncode != 0:
        raise StepFailure(f"{label} exited with {proc.returncode}", proc.stdout, proc.stderr)
    if marker and marker not in proc.stdout:
        raise StepFailure(f"{label} missing success marker {marker!r}", proc.stdout, proc.stderr)
    return proc.stdout, proc.stderr


def step_build_djg_cli(ctx):
    if not ctx["no_build"]:
        run_checked(
            ["cargo", "build", "--locked", "-p", "djg-cli"],
            ctx["env"]("build-home-cli"), ROOT, CARGO_TIMEOUT, label="build djg-cli for fast smoke",
        )
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found after build: {binary}")
    return f"djg debug binary ready: {binary.name}"


def step_model_offline(ctx):
    if not ctx["no_build"]:
        run_checked(
            ["cargo", "build", "--locked", "-p", "djg-cli"],
            ctx["env"]("build-home-1"), ROOT, CARGO_TIMEOUT, label="build djg-cli",
        )
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found: {binary}")
    cwd = ctx["root"] / "demo-cwd"
    cwd.mkdir(parents=True, exist_ok=True)
    out1, _ = run_checked([binary, "demo"], ctx["env"]("home-demo"), cwd, 120, marker="3/3", label="djg demo")
    out2, _ = run_checked(
        [binary, "demo", "--auto"], ctx["env"]("home-demo-auto"), cwd, 120, marker="3/3", label="djg demo --auto"
    )
    return f"djg demo and demo --auto exited 0 with marker 3/3 ({len(out1.splitlines())}+{len(out2.splitlines())} output lines)"


def step_storage_cleanup(ctx):
    if not ctx["no_build"]:
        run_checked(
            ["cargo", "build", "--locked", "-p", "djg-plugins", "--example", "storage_smoke"],
            ctx["env"]("build-home-2"), ROOT, CARGO_TIMEOUT, label="build storage_smoke example",
        )
    binary = ctx["target"] / "debug" / "examples" / f"storage_smoke{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"storage_smoke binary not found: {binary}")
    out, _ = run_checked(
        [binary, "--dir", ctx["root"] / "storage-smoke-data"],
        ctx["env"]("home-storage"), ctx["root"], 180, marker="STORAGE_SMOKE PASS", label="storage_smoke",
    )
    pass_lines = [line for line in out.splitlines() if line.startswith("PASS ")]
    return f"storage_smoke passed: {len(pass_lines)} checks green, recovered files preserved, history non-empty"


def step_unattended(ctx):
    manifest_rel = "examples/unattended-shipping/Cargo.toml"
    env = ctx["env"]("home-unattended-build")
    # 复用主工作区 target，避免独立 workspace 重新编译整套依赖。
    env["CARGO_TARGET_DIR"] = str(ctx["target"])
    if not ctx["no_build"]:
        run_checked(
            ["cargo", "build", "--offline", "--manifest-path", manifest_rel],
            env, ROOT, CARGO_TIMEOUT, label="build unattended-shipping example",
        )
    binary = ctx["target"] / "debug" / f"unattended-shipping-example{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"unattended-shipping binary not found: {binary}", "", "")
    cwd = ctx["root"] / "unattended-cwd"
    cwd.mkdir(parents=True, exist_ok=True)
    run_checked([binary], ctx["env"]("home-unattended-run"), cwd, 300, marker="ALL T07/T09/T06 CHECKS PASSED", label="unattended-shipping")
    return "unattended-shipping binary exited 0 with marker ALL T07/T09/T06 CHECKS PASSED"


STDERR_RING_BYTES = 64 * 1024


class StdioSession:
    """按行 JSON-RPC stdio 客户端：按 id 路由并发响应、写锁防帧交错、有界 stderr 尾部与三阶段超时。"""

    def __init__(self, cmd, env, cwd, startup_timeout=30.0):
        started = time.monotonic()
        try:
            self.proc = subprocess.Popen(
                [str(c) for c in cmd], cwd=str(cwd), env=env,
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=65536,
            )
        except Exception as exc:
            raise StepFailure(
                f"stdio startup failed: phase=startup waited={time.monotonic() - started:.3f}s "
                f"budget={startup_timeout:.3f}s error={type(exc).__name__}: {exc}"
            ) from exc
        self.startup_timeout = startup_timeout
        self.lines = queue.Queue()
        self._pending = {}
        self._state_lock = threading.Lock()
        self._write_lock = threading.Lock()
        self._stderr_lock = threading.Lock()
        self._stderr_buf = bytearray()
        self._eof = False
        self.stdout_seen = []
        self.notifications = []
        self.closed = False
        self.reader_thread = threading.Thread(target=self._read_stdout, daemon=True)
        self.err_thread = threading.Thread(target=self._read_stderr, daemon=True)
        self.reader_thread.start()
        self.err_thread.start()

    def _read_stdout(self):
        try:
            for raw in self.proc.stdout:
                text = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                if not text:
                    continue
                try:
                    obj = json.loads(text)
                except json.JSONDecodeError:
                    obj = {"__stdio_failure__": f"stdout line is not valid JSON: {text[:200]!r}"}
                if isinstance(obj, dict) and "__stdio_failure__" not in obj and obj.get("jsonrpc") != "2.0":
                    obj = {"__stdio_failure__": f"unexpected JSON-RPC envelope: {text[:200]!r}"}
                target = None
                with self._state_lock:
                    self.stdout_seen.append(obj)
                    if isinstance(obj, dict) and "__stdio_failure__" not in obj and obj.get("id") in self._pending:
                        target = self._pending.get(obj.get("id"))
                    else:
                        self.notifications.append(obj)
                if target is not None:
                    target.put(obj)
                elif isinstance(obj, dict) and "__stdio_failure__" in obj:
                    with self._state_lock:
                        for q in list(self._pending.values()):
                            q.put(obj)
        except (OSError, ValueError):
            pass
        finally:
            with self._state_lock:
                self._eof = True
                pending = list(self._pending.values())
            for q in pending:
                q.put(None)
            self.lines.put(None)

    def _read_stderr(self):
        try:
            while True:
                chunk = self.proc.stderr.read(16384)
                if not chunk:
                    break
                with self._stderr_lock:
                    self._stderr_buf.extend(chunk)
                    if len(self._stderr_buf) > STDERR_RING_BYTES:
                        del self._stderr_buf[: len(self._stderr_buf) - STDERR_RING_BYTES]
        except (OSError, ValueError):
            pass

    def stderr_text(self):
        # 只读环形缓冲快照，绝不 join 仍在运行的读线程导致每次报错额外卡 5 秒。
        with self._stderr_lock:
            data = bytes(self._stderr_buf)
        return data.decode("utf-8", errors="replace")

    def _child_state(self):
        rc = self.proc.poll()
        return (rc is not None), (f"true(returncode={rc})" if rc is not None else "false")

    def _write_frame(self, data):
        with self._write_lock:
            view = memoryview(data)
            offset = 0
            while offset < len(view):
                written = self.proc.stdin.write(view[offset:])
                if written is None:
                    written = len(view) - offset
                if written <= 0:
                    raise BrokenPipeError("stdio stdin returned zero-byte write")
                offset += written
            self.proc.stdin.flush()

    def call(self, req_id, method, params, timeout=45.0, phase=None):
        phase = phase or ("initialize" if method == "initialize" else "request")
        started = time.monotonic()
        budget = float(timeout)
        frame = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            frame["params"] = params
        data = (json.dumps(frame, ensure_ascii=False) + "\n").encode("utf-8")
        q = queue.Queue(maxsize=8)
        with self._state_lock:
            self._pending[req_id] = q
        try:
            try:
                self._write_frame(data)
            except (BrokenPipeError, OSError) as exc:
                _, exited_text = self._child_state()
                raise StepFailure(
                    f"stdio broken pipe: phase={phase} method={method} waited={time.monotonic() - started:.3f}s "
                    f"child_exited={exited_text} stderr_tail={tail(self.stderr_text())[-2000:]!r} ({exc})",
                    stderr=self.stderr_text(),
                ) from exc
            while True:
                remaining = budget - (time.monotonic() - started)
                if remaining <= 0:
                    _, exited_text = self._child_state()
                    raise StepFailure(
                        f"stdio response timeout: phase={phase} method={method} id={req_id} "
                        f"waited={time.monotonic() - started:.3f}s budget={budget:.3f}s "
                        f"child_exited={exited_text} stderr_tail={tail(self.stderr_text())[-2000:]!r}",
                        stderr=self.stderr_text(),
                    )
                try:
                    obj = q.get(timeout=min(remaining, 5.0))
                except queue.Empty:
                    continue
                if obj is None:
                    _, exited_text = self._child_state()
                    raise StepFailure(
                        f"stdio EOF before response: phase={phase} method={method} id={req_id} "
                        f"waited={time.monotonic() - started:.3f}s child_exited={exited_text} "
                        f"stderr_tail={tail(self.stderr_text())[-2000:]!r}",
                        stderr=self.stderr_text(),
                    )
                if "__stdio_failure__" in obj:
                    raise StepFailure(f"{obj['__stdio_failure__']} (method={method})", stderr=self.stderr_text())
                if "error" in obj:
                    raise StepFailure(f"{method} returned JSON-RPC error: {obj['error']}", stderr=self.stderr_text())
                return obj.get("result")
        finally:
            with self._state_lock:
                if self._pending.get(req_id) is q:
                    self._pending.pop(req_id, None)

    def shutdown_and_wait(self, timeout=30):
        result = self.call(99, "shutdown", None, timeout=timeout)
        if not isinstance(result, dict) or result.get("ok") is not True:
            raise StepFailure(f"unexpected shutdown response: {result!r}", stderr=self.stderr_text())
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        self.closed = True
        try:
            rc = self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            raise StepFailure("djg serve did not exit within timeout after shutdown/stdin EOF", stderr=self.stderr_text()) from exc
        self.reader_thread.join(timeout=5)
        for obj in list(self.stdout_seen):
            if not isinstance(obj, dict) or obj.get("jsonrpc") != "2.0" or "__stdio_failure__" in obj:
                raise StepFailure(f"invalid trailing stdio frame: {str(obj)[:200]!r}", stderr=self.stderr_text())
        if rc != 0:
            raise StepFailure(f"djg serve exited with {rc} after shutdown", stderr=self.stderr_text())
        return rc

    def cleanup(self):
        if self.proc.poll() is None:
            if not self.closed and self.proc.stdin and not self.proc.stdin.closed:
                try:
                    self.proc.stdin.close()
                except OSError:
                    pass
            try:
                self.proc.terminate()
                self.proc.wait(timeout=5)
            except (subprocess.TimeoutExpired, OSError):
                try:
                    self.proc.kill()
                    self.proc.wait(timeout=5)
                except OSError:
                    pass
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        self.reader_thread.join(timeout=2)
        self.err_thread.join(timeout=2)


def step_sdk_stdio(ctx):
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found for stdio step: {binary}")
    stdio_cwd = (ctx["root"] / "stdio-cwd").resolve()
    ws_dir = (stdio_cwd / "workspace-one").resolve()
    ws_dir.mkdir(parents=True, exist_ok=True)

    client = StdioSession([binary, "serve"], ctx["env"]("home-stdio"), stdio_cwd)
    try:
        init = client.call(
            1, "initialize", {"protocol_version": {"major": 1, "minor": 0}, "client_name": "release-smoke"},
            timeout=ctx.get("initialize_timeout", 60.0), phase="initialize",
        )
        if not isinstance(init, dict) or "protocol_version" not in init or not isinstance(init.get("capabilities"), list):
            raise StepFailure(f"invalid initialize result: {init!r}", stderr=client.stderr_text())
        if "ping" not in init["capabilities"]:
            raise StepFailure(f"initialize capabilities missing ping: {init['capabilities']!r}", stderr=client.stderr_text())

        pong = client.call(2, "ping", {})
        if not isinstance(pong, dict) or pong.get("pong") is not True:
            raise StepFailure(f"ping did not return pong=true: {pong!r}", stderr=client.stderr_text())

        created = client.call(3, "session/create", {"workspace": str(ws_dir)})
        if not isinstance(created, dict) or not created.get("session_id"):
            raise StepFailure(f"session/create failed: {created!r}", stderr=client.stderr_text())

        listed = client.call(4, "session/list", {"limit": 10})
        if not isinstance(listed, dict) or not isinstance(listed.get("sessions"), list) or not listed["sessions"]:
            raise StepFailure(f"session/list after create was empty or invalid: {listed!r}", stderr=client.stderr_text())

        rc = client.shutdown_and_wait(timeout=30)
        return (
            f"stdio initialize/ping/session/create/session/list/shutdown passed; "
            f"{len(client.stdout_seen)} frames well-formed, exit={rc} without kill"
        )
    finally:
        client.cleanup()


def step_bindings_sdk(ctx):
    if not ctx["no_build"]:
        run_checked(
            ["cargo", "build", "--locked", "-p", "djg-cli"],
            ctx["env"]("build-home-bindings"), ROOT, CARGO_TIMEOUT, label="build djg for bindings sdk",
        )
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found for bindings sdk: {binary}")
    env = ctx["env"]("home-bindings-sdk")
    env["PYTHONUTF8"] = "1"
    out, _ = run_checked(
        [sys.executable, "-B", ROOT / "bindings/test_sdk.py", binary],
        env, ROOT, 900, label="bindings/test_sdk.py",
    )
    return f"bindings/test_sdk.py passed ({len(out.splitlines())} output lines)"


PY_HANDSHAKE_PROBE = r'''
import asyncio
import os
from pathlib import Path
import shutil
import sys
import time

sys.path.insert(0, os.environ["SDK_PYTHON_PATH"])
from dajieguo_sdk import Client, TimeoutError as DjgTimeoutError  # noqa: E402


def make_launcher(fake_script, work_dir):
    py = sys.executable
    if os.name == "nt":
        script = Path(work_dir) / "fake_stdio_server.py"
        shutil.copy2(fake_script, script)
        launcher = Path(work_dir) / "fake-djg.cmd"
        launcher.write_bytes(f'@echo off\r\n"{py}" "{script}" %*\r\n'.encode("utf-8"))
    else:
        launcher = Path(work_dir) / "fake-djg"
        launcher.write_text(f'#!/bin/sh\nexec "{py}" "{fake_script}" "$@"\n', encoding="utf-8")
        launcher.chmod(0o755)
    return launcher


async def main():
    binary, fake_script, rounds_s, work_dir = sys.argv[1:5]
    rounds = int(rounds_s)
    home = Path(work_dir) / "home"
    home.mkdir(parents=True, exist_ok=True)
    env = {"DAJIEGUO_HOME": str(home)}
    max_init_ms = 0.0

    for _ in range(rounds):
        t0 = time.monotonic()
        c = await Client.connect(work_dir, executable=binary, env=env, timeout=5.0, initialize_timeout=30.0)
        max_init_ms = max(max_init_ms, (time.monotonic() - t0) * 1000)
        if not await c.ping():
            raise RuntimeError("real djg ping failed")
        await c.close()
    batch = await asyncio.gather(*(
        Client.connect(work_dir, executable=binary, env=env, timeout=5.0, initialize_timeout=30.0)
        for _ in range(min(max(rounds, 4), 24))
    ))
    await asyncio.gather(*(c.close() for c in batch))

    launcher = make_launcher(fake_script, work_dir)

    slow = await Client.connect(
        work_dir, executable=launcher, env={"FAKE_MODE": "slow_init_ok"}, timeout=0.25, initialize_timeout=10.0
    )
    if not await slow.ping(timeout=1.0):
        raise RuntimeError("slow_init_ok ping failed")
    await slow.close()

    t0 = time.monotonic()
    try:
        await Client.connect(
            work_dir, executable=launcher, env={"FAKE_MODE": "init_hang"},
            timeout=5.0, initialize_timeout=3.0,
        )
    except DjgTimeoutError as e:
        msg = str(e)
        if e.phase != "initialize" or "phase=initialize" not in msg or "child_exited=false" not in msg or "marker-123" not in msg:
            raise RuntimeError(f"bad initialize timeout message: {msg}") from e
        if time.monotonic() - t0 > 4.0:
            raise RuntimeError("initialize timeout did not fire on initialize budget") from e
    else:
        raise RuntimeError("expected initialize timeout")

    normal = await Client.connect(
        work_dir, executable=launcher, env={"FAKE_MODE": "unresponsive"}, timeout=2.0, initialize_timeout=5.0
    )
    try:
        await normal.ping(timeout=0.15)
        raise RuntimeError("expected request timeout")
    except DjgTimeoutError as e:
        if e.phase != "request" or "phase=request" not in str(e):
            raise RuntimeError(f"bad request timeout phase: {e}") from e
    finally:
        await normal.close()

    flooded = await asyncio.gather(*(
        Client.connect(
            work_dir, executable=launcher, env={"FAKE_MODE": "stderr_flood"},
            timeout=5.0, initialize_timeout=20.0,
        )
        for _ in range(4)
    ))
    await asyncio.gather(*(c.close() for c in flooded))
    print(f"BINDINGS_HANDSHAKE_PY PASS rounds={rounds} max_init_ms={max_init_ms:.1f}", flush=True)


asyncio.run(main())
'''

GO_HANDSHAKE_PROBE = r'''
package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"time"

	dajieguo "github.com/dajieguo-dev/dajieguo/bindings/go"
)

func makeLauncher(fakeScript, dir string) string {
	py := os.Getenv("PYTHON")
	if py == "" {
		py = "python3"
	}
	if runtime.GOOS == "windows" {
		p := filepath.Join(dir, "fake-djg.cmd")
		_ = os.WriteFile(p, []byte(fmt.Sprintf("@echo off\r\n\"%s\" \"%s\" %%*\r\n", py, fakeScript)), 0700)
		return p
	}
	p := filepath.Join(dir, "fake-djg")
	_ = os.WriteFile(p, []byte(fmt.Sprintf("#!/bin/sh\nexec \"%s\" \"%s\" \"$@\"\n", py, fakeScript)), 0700)
	return p
}

func main() {
	if len(os.Args) < 6 {
		fmt.Fprintln(os.Stderr, "usage: probe <djg> <fake_script> <rounds> <work_dir> <python>")
		os.Exit(2)
	}
	bin, fakeScript, rounds := os.Args[1], os.Args[2], 5
	_, _ = fmt.Sscanf(os.Args[3], "%d", &rounds)
	workDir := os.Args[4]
	home := filepath.Join(workDir, "go-home")
	_ = os.MkdirAll(home, 0700)

	for i := 0; i < rounds; i++ {
		c, err := dajieguo.Connect(context.Background(), dajieguo.Options{
			Workspace: workDir, Executable: bin, Timeout: 5 * time.Second, InitializeTimeout: 30 * time.Second,
			Env: []string{"DAJIEGUO_HOME=" + home},
		})
		if err != nil {
			panic(fmt.Sprintf("real sequential handshake %d failed: %v", i, err))
		}
		c.Close()
	}
	var wg sync.WaitGroup
	errCh := make(chan error, 24)
	for i := 0; i < 24; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			c, err := dajieguo.Connect(context.Background(), dajieguo.Options{
				Workspace: workDir, Executable: bin, Timeout: 5 * time.Second, InitializeTimeout: 30 * time.Second,
				Env: []string{"DAJIEGUO_HOME=" + home},
			})
			if err != nil {
				errCh <- err
				return
			}
			c.Close()
			errCh <- nil
		}()
	}
	wg.Wait()
	close(errCh)
	for err := range errCh {
		if err != nil {
			panic(fmt.Sprintf("real concurrent handshake failed: %v", err))
		}
	}

	launcher := makeLauncher(fakeScript, workDir)

	slow, err := dajieguo.Connect(context.Background(), dajieguo.Options{
		Workspace: workDir, Executable: launcher, Timeout: 250 * time.Millisecond, InitializeTimeout: 10 * time.Second,
		Env: []string{"FAKE_MODE=slow_init_ok"},
	})
	if err != nil {
		panic(fmt.Sprintf("slow_init_ok should succeed with separate initialize budget: %v", err))
	}
	slow.Close()

	t0 := time.Now()
	_, err = dajieguo.Connect(context.Background(), dajieguo.Options{
		Workspace: workDir, Executable: launcher, Timeout: 5 * time.Second, InitializeTimeout: 3 * time.Second,
		Env: []string{"FAKE_MODE=init_hang"},
	})
	var te *dajieguo.TimeoutError
	if err == nil || !errors.As(err, &te) {
		panic(fmt.Sprintf("expected initialize TimeoutError, got %v", err))
	}
	if te.Phase != "initialize" || !strings.Contains(te.Message, "phase=initialize") ||
		!strings.Contains(te.Message, "child_exited=false") || !strings.Contains(te.Message, "marker-123") ||
		time.Since(t0) > 4*time.Second {
		panic(fmt.Sprintf("bad initialize timeout diagnostics: %+v", te))
	}

	normal, err := dajieguo.Connect(context.Background(), dajieguo.Options{
		Workspace: workDir, Executable: launcher, Timeout: 2 * time.Second, InitializeTimeout: 5 * time.Second,
		Env: []string{"FAKE_MODE=unresponsive"},
	})
	if err != nil {
		panic(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 150*time.Millisecond)
	_, err = normal.Ping(ctx)
	cancel()
	var rpte *dajieguo.TimeoutError
	if !errors.As(err, &rpte) || rpte.Phase != "request" {
		panic(fmt.Sprintf("expected request phase timeout, got %v", err))
	}
	normal.Close()

	var floodWg sync.WaitGroup
	floodErr := make(chan error, 4)
	for i := 0; i < 4; i++ {
		floodWg.Add(1)
		go func() {
			defer floodWg.Done()
			c, ferr := dajieguo.Connect(context.Background(), dajieguo.Options{
				Workspace: workDir, Executable: launcher, Timeout: 5 * time.Second, InitializeTimeout: 20 * time.Second,
				Env: []string{"FAKE_MODE=stderr_flood"},
			})
			if ferr != nil {
				floodErr <- ferr
				return
			}
			c.Close()
			floodErr <- nil
		}()
	}
	floodWg.Wait()
	close(floodErr)
	for ferr := range floodErr {
		if ferr != nil {
			panic(fmt.Sprintf("stderr flood handshake failed: %v", ferr))
		}
	}
	fmt.Printf("BINDINGS_HANDSHAKE_GO PASS rounds=%d\n", rounds)
}
'''


def step_bindings_handshake(ctx):
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found for binding handshake: {binary}")
    fake_script = ROOT / "bindings/fixtures/fake_stdio_server.py"
    rounds = int(ctx.get("handshake_rounds", 5))
    work_py = ctx["root"] / "binding-hs-py"
    work_go = ctx["root"] / "binding-hs-go"
    work_py.mkdir(parents=True, exist_ok=True)
    work_go.mkdir(parents=True, exist_ok=True)

    env_py = ctx["env"]("home-binding-hs-py")
    env_py["SDK_PYTHON_PATH"] = str(ROOT / "bindings/python")
    out_py, _ = run_checked(
        [sys.executable, "-B", "-c", PY_HANDSHAKE_PROBE, str(binary), str(fake_script), str(rounds), str(work_py)],
        env_py, ROOT, 600, marker="BINDINGS_HANDSHAKE_PY PASS", label="Python binding handshake probe",
    )

    go_dir = work_go / "mod"
    go_dir.mkdir(parents=True, exist_ok=True)
    go_mod = (
        "module djg_binding_hs_probe\n\n"
        "go 1.22\n\n"
        "require github.com/dajieguo-dev/dajieguo/bindings/go v0.0.0\n\n"
        f"replace github.com/dajieguo-dev/dajieguo/bindings/go => {(ROOT / 'bindings/go').resolve()}\n"
    )
    (go_dir / "go.mod").write_text(go_mod, encoding="utf-8")
    (go_dir / "main.go").write_text(GO_HANDSHAKE_PROBE, encoding="utf-8")
    probe_bin = work_go / f"go-probe{EXE_SUFFIX}"
    env_go = ctx["env"]("home-binding-hs-go")
    env_go["GOPROXY"] = "off"
    env_go["PYTHON"] = sys.executable
    # 复用调用方 Go 编译缓存加速；缓存目录只读/增量编译，数据目录仍为临时目录。
    real_home = pathlib.Path(os.environ.get("HOME") or str(Path.home()))
    if os.environ.get("GOCACHE"):
        env_go["GOCACHE"] = os.environ["GOCACHE"]
    elif (real_home / "Library/Caches/go-build").is_dir():
        env_go["GOCACHE"] = str(real_home / "Library/Caches/go-build")
    elif (real_home / ".cache/go-build").is_dir():
        env_go["GOCACHE"] = str(real_home / ".cache/go-build")
    if os.environ.get("GOPATH"):
        env_go["GOPATH"] = os.environ["GOPATH"]
    elif (real_home / "go").is_dir():
        env_go["GOPATH"] = str(real_home / "go")
    if os.environ.get("GOMODCACHE"):
        env_go["GOMODCACHE"] = os.environ["GOMODCACHE"]
    run_checked(
        ["go", "build", "-o", str(probe_bin), "."], env_go, go_dir, CARGO_TIMEOUT,
        label="build Go binding handshake probe",
    )
    out_go, _ = run_checked(
        [str(probe_bin), str(binary), str(fake_script), str(rounds), str(work_go), sys.executable],
        env_go, work_go, 600, marker="BINDINGS_HANDSHAKE_GO PASS", label="Go binding handshake probe",
    )
    py_line = next((l for l in out_py.splitlines() if l.startswith("BINDINGS_HANDSHAKE_PY PASS")), "py pass")
    go_line = next((l for l in out_go.splitlines() if l.startswith("BINDINGS_HANDSHAKE_GO PASS")), "go pass")
    return f"{py_line}; {go_line}; fake stderr-flood/slow-init/init-hang/request-timeout all verified"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--no-build", action="store_true", help="reuse compiled binaries instead of running cargo build")
    parser.add_argument(
        "--handshake-rounds", type=int, default=5,
        help="bindings-handshake 串行真子进程握手轮数（默认 5，压测可传 20-50），另含并发批次与模拟异常握手",
    )
    parser.add_argument("--keep", action="store_true", help="keep temporary directories for debugging instead of cleaning")
    parser.add_argument("--fast", action="store_true", help="精简冒烟：只跑 sdk-stdio 与 bindings-handshake（日常快速发版用）")
    parser.add_argument(
        "--with-bindings-sdk", action="store_true",
        help="also run full python3 -B bindings/test_sdk.py (off by default to keep smoke lightweight)",
    )
    args = parser.parse_args()

    total_start = time.monotonic()
    tmp_root = pathlib.Path(tempfile.mkdtemp(prefix="djg-release-smoke-")).resolve()
    fake_home = tmp_root / "fake-home"
    fake_home.mkdir(parents=True, exist_ok=True)
    lock_rel = "examples/unattended-shipping/Cargo.lock"
    lock_path = ROOT / lock_rel
    lock_tracked = subprocess.run(
        ["git", "ls-files", "--error-unmatch", "--", lock_rel], cwd=str(ROOT), capture_output=True
    ).returncode == 0

    env_cache = {}

    def env_for(name):
        if name not in env_cache:
            home_dir = tmp_root / f"djg-home-{name}"
            home_dir.mkdir(parents=True, exist_ok=True)
            env_cache[name] = clean_env(home_dir, fake_home)
        return env_cache[name]

    ctx = {
        "root": tmp_root, "target": target_dir(), "no_build": args.no_build, "env": env_for,
        "handshake_rounds": max(1, args.handshake_rounds), "initialize_timeout": 60.0,
    }

    steps = [
        ("model-offline", step_model_offline),
        ("storage-cleanup", step_storage_cleanup),
        ("unattended-shipping", step_unattended),
        ("sdk-stdio", step_sdk_stdio),
        ("bindings-handshake", step_bindings_handshake),
    ]
    if args.fast:
        steps = [("build-djg-cli", step_build_djg_cli)] + [
            item for item in steps if item[0] in ("sdk-stdio", "bindings-handshake")
        ]
    if args.with_bindings_sdk:
        steps.append(("bindings-sdk", step_bindings_sdk))

    results = []
    try:
        for name, func in steps:
            started = time.monotonic()
            print(f"[RUN ] {name}", flush=True)
            try:
                detail = func(ctx)
                elapsed = time.monotonic() - started
                results.append((name, "PASS", elapsed, detail, "", ""))
                print(f"[PASS] {name} ({elapsed:.2f}s) {detail}", flush=True)
            except StepFailure as exc:
                elapsed = time.monotonic() - started
                results.append((name, "FAIL", elapsed, str(exc), exc.stdout, exc.stderr))
                print(f"[FAIL] {name} ({elapsed:.2f}s) {exc}", flush=True)
            except Exception as exc:  # 未预期异常也进入汇总表与非零退出
                elapsed = time.monotonic() - started
                results.append((name, "FAIL", elapsed, repr(exc), "", ""))
                print(f"[FAIL] {name} ({elapsed:.2f}s) {exc!r}", flush=True)
    finally:
        if not lock_tracked:
            try:
                lock_path.unlink(missing_ok=True)
            except OSError as exc:
                print(f"warning: could not remove untracked {lock_path}: {exc}", flush=True)
        if args.keep:
            print(f"Keeping temporary directory: {tmp_root}", flush=True)
        else:
            shutil.rmtree(tmp_root, ignore_errors=True)

    total_elapsed = time.monotonic() - total_start
    print("\nRelease smoke summary")
    name_width = max([len("step")] + [len(r[0]) for r in results])
    print(f"+-{'-' * name_width}-+--------+-----------+")
    print(f"| {'step':<{name_width}} | result | seconds   |")
    print(f"+-{'-' * name_width}-+--------+-----------+")
    for name, status, elapsed, *_ in results:
        print(f"| {name:<{name_width}} | {status:<6} | {elapsed:>9.2f} |")
    print(f"+-{'-' * name_width}-+--------+-----------+")
    print(f"total_time_seconds={total_elapsed:.2f} temp_cleaned={not args.keep and not tmp_root.exists()}")

    failures = [r for r in results if r[1] != "PASS"]
    for name, _, _, detail, stdout, stderr in failures:
        print(f"\n--- failure detail: {name} ({detail}) ---", file=sys.stderr)
        if stdout:
            print(f"stdout tail:\n{tail(stdout)}", file=sys.stderr)
        if stderr:
            print(f"stderr tail:\n{tail(stderr)}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
