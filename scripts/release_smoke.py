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


class StdioSession:
    """按行 JSON-RPC stdio 客户端：严格校验帧边界、id 配对与优雅关闭退出。"""

    def __init__(self, cmd, env, cwd):
        self.proc = subprocess.Popen(
            [str(c) for c in cmd], cwd=str(cwd), env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0,
        )
        self.lines = queue.Queue()
        self.stderr_parts = []
        self.stdout_seen = []
        self.notifications = []
        self.closed = False
        self.reader_thread = threading.Thread(target=self._read_stdout, daemon=True)
        self.err_thread = threading.Thread(target=self._read_stderr, daemon=True)
        self.reader_thread.start()
        self.err_thread.start()

    def _read_stdout(self):
        for raw in self.proc.stdout:
            text = raw.decode("utf-8", errors="replace").rstrip("\r\n")
            if text:
                self.lines.put(text)
        self.lines.put(None)

    def _read_stderr(self):
        for chunk in iter(lambda: self.proc.stderr.read(65536), b""):
            if chunk:
                self.stderr_parts.append(chunk.decode("utf-8", errors="replace"))

    def stderr_text(self):
        self.err_thread.join(timeout=5)
        return "".join(self.stderr_parts)

    def call(self, req_id, method, params, timeout=45):
        frame = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            frame["params"] = params
        try:
            self.proc.stdin.write((json.dumps(frame) + "\n").encode("utf-8"))
            self.proc.stdin.flush()
        except (BrokenPipeError, OSError) as exc:
            raise StepFailure(f"stdio broken pipe on {method}", stderr=self.stderr_text()) from exc
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise StepFailure(f"stdio response timeout for {method} (id={req_id})", stderr=self.stderr_text())
            try:
                line = self.lines.get(timeout=remaining)
            except queue.Empty as exc:
                raise StepFailure(f"stdio queue timeout for {method}", stderr=self.stderr_text()) from exc
            if line is None:
                raise StepFailure(f"stdio EOF before response for {method} (id={req_id})", stderr=self.stderr_text())
            try:
                obj = json.loads(line)
            except json.JSONDecodeError as exc:
                raise StepFailure(f"stdout line is not valid JSON (frame misaligned): {line[:200]!r}", stderr=self.stderr_text()) from exc
            if not isinstance(obj, dict) or obj.get("jsonrpc") != "2.0":
                raise StepFailure(f"unexpected JSON-RPC frame shape: {line[:200]!r}", stderr=self.stderr_text())
            self.stdout_seen.append(obj)
            if obj.get("id") == req_id:
                if "error" in obj:
                    raise StepFailure(f"{method} returned JSON-RPC error: {obj['error']}", stderr=self.stderr_text())
                return obj.get("result")
            self.notifications.append(obj)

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
        # 排空剩余行，验证全部仍是合法 JSON 帧，无尾部非协议输出。
        while True:
            try:
                line = self.lines.get_nowait()
            except queue.Empty:
                break
            if line is None:
                continue
            obj = json.loads(line)
            if not isinstance(obj, dict) or obj.get("jsonrpc") != "2.0":
                raise StepFailure(f"invalid trailing stdio frame: {line[:200]!r}", stderr=self.stderr_text())
            self.stdout_seen.append(obj)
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


def step_sdk_stdio(ctx):
    binary = ctx["target"] / "debug" / f"djg{EXE_SUFFIX}"
    if not binary.is_file():
        raise StepFailure(f"djg binary not found for stdio step: {binary}")
    stdio_cwd = (ctx["root"] / "stdio-cwd").resolve()
    ws_dir = (stdio_cwd / "workspace-one").resolve()
    ws_dir.mkdir(parents=True, exist_ok=True)

    client = StdioSession([binary, "serve"], ctx["env"]("home-stdio"), stdio_cwd)
    try:
        init = client.call(1, "initialize", {"protocol_version": {"major": 1, "minor": 0}, "client_name": "release-smoke"})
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


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--no-build", action="store_true", help="reuse compiled binaries instead of running cargo build")
    parser.add_argument("--keep", action="store_true", help="keep temporary directories for debugging instead of cleaning")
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

    ctx = {"root": tmp_root, "target": target_dir(), "no_build": args.no_build, "env": env_for}

    steps = [
        ("model-offline", step_model_offline),
        ("storage-cleanup", step_storage_cleanup),
        ("unattended-shipping", step_unattended),
        ("sdk-stdio", step_sdk_stdio),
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
