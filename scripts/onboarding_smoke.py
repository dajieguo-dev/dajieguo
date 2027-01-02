#!/usr/bin/env python3
"""P1 首次上手：安装 → 连接模型 → 跑小任务 → 看差异 → 还原 的干净环境自动化验收。

用法：
  python3 -B scripts/onboarding_smoke.py
  python3 -B scripts/onboarding_smoke.py --djg /path/to/djg
  python3 -B scripts/onboarding_smoke.py --dmg /tmp/Dajieguo-0.25.7-macos-arm64.dmg
  python3 -B scripts/onboarding_smoke.py --app-dir /tmp/大结果.app
  python3 -B scripts/onboarding_smoke.py --write-checklist /tmp/onboarding-checklist.md

所有子进程都跑在独立临时 HOME / USERPROFILE / DAJIEGUO_HOME 与临时工作区下，环境变量逐个白名单传递；
未传 --keep 时清理全部临时目录并关闭本地 mock HTTP 服务端口。
注意：本脚本只做机器自动化验收，不能替代至少 3 位新用户的真人实测。
"""

import argparse
import contextlib
import http.server
import json
import os
import pathlib
import plistlib
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE_SUFFIX = ".exe" if os.name == "nt" else ""
CARGO_TIMEOUT = 1200
RUN_TIMEOUT = 120
FAKE_KEY = "test-onboarding-key"
PROVIDER_ID = "onboard-local"
MODEL_ID = "onboard-chat"
SAMPLE_FILE = "message.txt"
ORIGINAL_TEXT = "Hello, worl!\n"
EXPECTED_TEXT = "Hello, world!\n"
SUMMARY_TEXT = "已经把 message.txt 里的拼写错误改成 Hello, world!。"

SECRET_ENV_MARKERS = ("API_KEY", "SECRET", "TOKEN", "PASSWORD", "PRIVATE_KEY", "ACCESS_KEY")

# Windows 上 SystemRoot / ComSpec / windir / PATHEXT 缺一个都可能让子进程异常退出，逐个按常见大小写列出读取。
ENV_WHITELIST = (
    "PATH", "Path", "TMPDIR", "TMP", "TEMP", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
    "SystemRoot", "SYSTEMROOT", "windir", "WINDIR", "ComSpec", "COMSPEC", "PATHEXT", "PATHEXT",
    "OS", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE",
    "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO", "RUSTC", "RUSTFLAGS",
    "CARGO_TARGET_DIR", "RUSTC_WRAPPER", "CARGO_BUILD_JOBS", "CARGO_BUILD_RUSTFLAGS",
    "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET", "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH",
    "CC", "CXX", "CFLAGS", "CXXFLAGS", "AR", "PKG_CONFIG", "PKG_CONFIG_PATH", "LIBCLANG_PATH",
)


class StepFailure(Exception):
    def __init__(self, message, stdout="", stderr=""):
        super().__init__(message)
        self.stdout = stdout or ""
        self.stderr = stderr or ""


def tail(text, max_chars=4000, max_lines=40):
    lines = text.splitlines()[-max_lines:]
    return "\n".join(lines)[-max_chars:]


def target_dir():
    configured = os.environ.get("CARGO_TARGET_DIR")
    return pathlib.Path(configured).resolve() if configured else (ROOT / "target")


def clean_env(home_dir, fake_home):
    """只继承运行与编译必需的非密钥变量，并强制设置临时 DAJIEGUO_HOME、HOME、USERPROFILE。"""
    env = {}
    for key in ENV_WHITELIST:
        value = os.environ.get(key)
        if value:
            env[key] = value
    real_home = pathlib.Path(os.environ.get("HOME") or str(pathlib.Path.home()))
    env.setdefault("CARGO_HOME", str(real_home / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(real_home / ".rustup"))
    pathlib.Path(home_dir).mkdir(parents=True, exist_ok=True)
    pathlib.Path(fake_home).mkdir(parents=True, exist_ok=True)
    env["HOME"] = str(fake_home)
    env["USERPROFILE"] = str(fake_home)
    env["DAJIEGUO_HOME"] = str(home_dir)
    assert not any(marker in key.upper() for key in env for marker in SECRET_ENV_MARKERS), f"secret env leaked: {list(env)}"
    return env


def run_cmd(cmd, env, cwd, timeout, label):
    try:
        return subprocess.run(
            [str(c) for c in cmd],
            cwd=str(cwd),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except subprocess.TimeoutExpired as exc:
        out = (exc.stdout or b"").decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        err = (exc.stderr or b"").decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        raise StepFailure(f"{label} 超时（>{timeout}s）", out, err) from exc


def run_checked(cmd, env, cwd, timeout, label):
    proc = run_cmd(cmd, env, cwd, timeout, label)
    if proc.returncode != 0:
        raise StepFailure(f"{label} 退出码为 {proc.returncode}", proc.stdout, proc.stderr)
    return proc.stdout, proc.stderr


# ---------------------------------------------------------------- 本地 OpenAI 兼容 mock 服务


def plan_reply(body):
    """按本轮对话进度给出下一条回复：(工具名或 None, 参数 dict 或 None, 文本或 None)。"""
    messages = body.get("messages") if isinstance(body, dict) else None
    messages = messages if isinstance(messages, list) else []
    user_indices = [
        i for i, m in enumerate(messages)
        if m.get("role") == "user" and isinstance(m.get("content"), str) and m.get("content", "").strip()
    ]
    current_turn = messages[user_indices[-1] + 1:] if user_indices else messages
    last_tool = next((m for m in reversed(current_turn) if m.get("role") == "tool"), None)
    tool_name = None
    if last_tool is not None:
        call_id = last_tool.get("tool_call_id")
        for m in reversed(current_turn):
            for call in m.get("tool_calls") or []:
                if call.get("id") == call_id:
                    tool_name = (call.get("function") or {}).get("name")
                    break
            if tool_name is not None:
                break
    if tool_name == "edit":
        return None, None, SUMMARY_TEXT
    if tool_name == "read":
        # 真实 edit 工具要求本会话先用 read 读过目标文件，所以模型按 read → edit → 总结推进。
        return "edit", {"path": SAMPLE_FILE, "old_string": "Hello, worl!", "new_string": "Hello, world!"}, None
    return "read", {"path": SAMPLE_FILE}, None


def sse_body(content, tool_name, tool_args):
    """OpenAI Chat Completions SSE 帧：delta.content 或分片 delta.tool_calls，最后 finish_reason + [DONE]。"""
    frames = []

    def chunk(delta, finish_reason=None):
        frames.append("data: " + json.dumps({
            "id": "chatcmpl-onboarding",
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": MODEL_ID,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}],
        }, ensure_ascii=False))

    if tool_name is not None:
        args_text = json.dumps(tool_args, ensure_ascii=False)
        mid = len(args_text) // 2
        chunk({"role": "assistant", "tool_calls": [{
            "index": 0, "id": f"call_{tool_name}_1", "type": "function",
            "function": {"name": tool_name, "arguments": args_text[:mid]},
        }]})
        chunk({"tool_calls": [{"index": 0, "function": {"arguments": args_text[mid:]}}]})
        chunk({}, "tool_calls")
    else:
        chunk({"role": "assistant", "content": content})
        chunk({}, "stop")
    frames.append('data: {"id":"chatcmpl-onboarding","object":"chat.completion.chunk","model":"%s","choices":[],"usage":{"prompt_tokens":20,"completion_tokens":8}}' % MODEL_ID)
    frames.append("data: [DONE]")
    return "".join(f + "\n\n" for f in frames).encode("utf-8")


def non_stream_body(content, tool_name, tool_args):
    message = {"role": "assistant", "content": content or ""}
    if tool_name is not None:
        message["tool_calls"] = [{
            "id": f"call_{tool_name}_1", "type": "function",
            "function": {"name": tool_name, "arguments": json.dumps(tool_args, ensure_ascii=False)},
        }]
    return json.dumps({
        "id": "chatcmpl-onboarding",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": MODEL_ID,
        "choices": [{"index": 0, "message": message, "finish_reason": "tool_calls" if tool_name else "stop"}],
        "usage": {"prompt_tokens": 20, "completion_tokens": 8, "total_tokens": 28},
    }, ensure_ascii=False).encode("utf-8")


class MockOpenAIHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):
        # 静默访问日志：避免把 Authorization 头或请求体打进终端日志。
        return

    def _send(self, status, content_type, payload):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True
        try:
            self.wfile.write(payload)
            self.wfile.flush()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            self._send(200, "application/json", json.dumps({"object": "list", "data": [{"id": MODEL_ID, "object": "model"}]}).encode("utf-8"))
        else:
            self._send(404, "application/json", b'{"error":{"message":"not found"}}')

    def do_POST(self):
        if self.path.rstrip("/") not in ("/v1/chat/completions", "/chat/completions"):
            self._send(404, "application/json", b'{"error":{"message":"not found"}}')
            return
        try:
            length = int(self.headers.get("Content-Length") or "0")
            raw = self.rfile.read(length)
            body = json.loads(raw.decode("utf-8"))
        except (ValueError, UnicodeDecodeError) as exc:
            self._send(400, "application/json", json.dumps({"error": {"message": f"bad request: {exc}"}}).encode("utf-8"))
            return
        auth_ok = self.headers.get("Authorization") == f"Bearer {FAKE_KEY}"
        with self.server.records_lock:
            self.server.records.append({
                "path": self.path,
                "auth_ok": auth_ok,
                "model": body.get("model"),
                "stream": bool(body.get("stream")),
                "message_count": len(body.get("messages") or []),
            })
        if not auth_ok:
            self._send(401, "application/json", b'{"error":{"message":"invalid API key"}}')
            return
        tool_name, tool_args, content = plan_reply(body)
        if body.get("stream"):
            payload = sse_body(content, tool_name, tool_args)
            self._send(200, "text/event-stream; charset=utf-8", payload)
        else:
            self._send(200, "application/json; charset=utf-8", non_stream_body(content, tool_name, tool_args))


class OnboardingMockServer(http.server.ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True


@contextlib.contextmanager
def running_mock_server():
    server = OnboardingMockServer(("127.0.0.1", 0), MockOpenAIHandler)
    server.records = []
    server.records_lock = threading.Lock()
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    thread.start()
    try:
        yield server, server.server_address[1]
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


# ---------------------------------------------------------------- 安装包检查（仅临时目录，绝不安装到 /Applications）


def verify_app_bundle(app_path, run_codesign=True):
    """核对 .app 结构与签名（macOS）；返回可汇报的信息字典。只读检查，不启动 GUI。"""
    app_path = pathlib.Path(app_path)
    if not app_path.is_dir() or not app_path.name.endswith(".app"):
        raise StepFailure(f"不是有效的 .app 目录：{app_path.name}")
    contents = app_path / "Contents"
    macos_dir = contents / "MacOS"
    if not macos_dir.is_dir():
        raise StepFailure(f"包内缺少 Contents/MacOS 目录：{app_path.name}")
    plist_file = contents / "Info.plist"
    if not plist_file.is_file():
        raise StepFailure(f"包内缺少 Contents/Info.plist：{app_path.name}")
    try:
        info = plistlib.loads(plist_file.read_bytes())
    except Exception as exc:
        raise StepFailure(f"Info.plist 无法解析：{exc}") from exc
    main_exe_name = info.get("CFBundleExecutable")
    main_exe = macos_dir / str(main_exe_name) if main_exe_name else None
    if main_exe is None or not main_exe.is_file():
        raise StepFailure(f"Contents/MacOS 主程序缺失（Info.plist CFBundleExecutable={main_exe_name!r}）")

    codesign_checked = False
    codesign_detail = "非 macOS 或未启用签名检查，跳过 codesign"
    if run_codesign and sys.platform == "darwin":
        codesign_bin = "/usr/bin/codesign" if pathlib.Path("/usr/bin/codesign").exists() else "codesign"
        proc = run_cmd([codesign_bin, "--verify", "--deep", "--strict", app_path], clean_env_for_tool(), contents, 60, "codesign verify")
        if proc.returncode != 0:
            raise StepFailure(f"codesign --verify --deep --strict 失败（退出码 {proc.returncode}）", proc.stdout, proc.stderr)
        codesign_checked = True
        codesign_detail = "codesign --verify --deep --strict 通过"

    # 只在包内显式存在 CLI 二进制 djg 时才执行 --version；绝不执行主 GUI 程序避免弹出窗口。
    cli_candidates = [
        macos_dir / f"djg{EXE_SUFFIX}",
        contents / "Helpers" / f"djg{EXE_SUFFIX}",
        contents / "Resources" / f"djg{EXE_SUFFIX}",
    ]
    cli_helper = next((p for p in cli_candidates if p.is_file()), None)
    cli_version = None
    if cli_helper is not None:
        env = clean_env_for_tool()
        out, err = run_checked([cli_helper, "--version"], env, app_path.parent, 30, "包内 djg --version")
        cli_version = (out or err).strip()

    return {
        "app_name": app_path.name,
        "bundle_id": info.get("CFBundleIdentifier"),
        "version": info.get("CFBundleShortVersionString") or info.get("CFBundleVersion"),
        "main_executable": str(main_exe.relative_to(app_path)),
        "codesign_checked": codesign_checked,
        "codesign_detail": codesign_detail,
        "cli_helper": str(cli_helper.relative_to(app_path)) if cli_helper else None,
        "cli_version": cli_version,
    }


def clean_env_for_tool():
    """给 hdiutil / codesign 等系统工具用的最小白名单环境（不泄露任何密钥）。"""
    env = {}
    for key in ("PATH", "HOME", "TMPDIR", "SystemRoot", "SYSTEMROOT", "ComSpec", "COMSPEC", "PATHEXT", "LANG"):
        value = os.environ.get(key)
        if value:
            env[key] = value
    return env


def verify_dmg_and_copy(dmg_path, tmp_root):
    """挂载只读 DMG 到临时挂载点 → 拷出 .app 到临时目录 → detach，再对临时副本做结构与签名校验。"""
    if sys.platform != "darwin":
        raise StepFailure("--dmg 冒烟目前只在 macOS 支持")
    dmg_path = pathlib.Path(dmg_path)
    if not dmg_path.is_file():
        raise StepFailure(f"DMG 文件不存在：{dmg_path}")

    mount_point = tmp_root / "dmg-mount"
    mount_point.mkdir(parents=True, exist_ok=True)
    env = clean_env_for_tool()
    attached = False
    try:
        proc = run_cmd(
            ["hdiutil", "attach", "-nobrowse", "-readonly", "-mountpoint", mount_point, dmg_path],
            env, tmp_root, 120, "hdiutil attach",
        )
        if proc.returncode != 0:
            raise StepFailure(f"hdiutil attach 失败（退出码 {proc.returncode}）", proc.stdout, proc.stderr)
        attached = True

        apps = sorted(p for p in mount_point.iterdir() if p.is_dir() and p.name.endswith(".app") and not p.name.startswith("."))
        if not apps:
            raise StepFailure("DMG 挂载点根目录下没有找到 .app 包")
        if len(apps) > 1:
            raise StepFailure(f"DMG 根目录下有多个 .app 包，需人工确认是否为双份安装问题：{[p.name for p in apps]}")

        copy_root = tmp_root / "dmg-app-copy"
        copy_root.mkdir(parents=True, exist_ok=True)
        copied_app = copy_root / apps[0].name
        shutil.copytree(apps[0], copied_app, symlinks=True)
    finally:
        if attached:
            det = run_cmd(["hdiutil", "detach", mount_point], env, tmp_root, 60, "hdiutil detach")
            if det.returncode != 0:
                run_cmd(["hdiutil", "detach", "-force", mount_point], env, tmp_root, 60, "hdiutil detach -force")

    info = verify_app_bundle(copied_app, run_codesign=True)
    info["detached_before_verify"] = True
    info["copied_outside_dmg"] = True
    return info


# ---------------------------------------------------------------- 冒烟各步骤


def step_install_binary(ctx):
    binary = ctx["djg"]
    out, err = run_checked([binary, "--version"], ctx["env"]("install-version"), ctx["tmp_root"], 30, "djg --version")
    version_text = (out or err).strip()
    match = re.search(r"\d+\.\d+\.\d+", version_text)
    if not match:
        raise StepFailure(f"djg --version 输出里没有版本号：{version_text!r}")

    help_out, _ = run_checked([binary, "doctor", "--help"], ctx["env"]("doctor-help"), ctx["tmp_root"], 30, "djg doctor --help")
    supports_json_flag = "--json" in help_out
    doctor_args = ["doctor", "--json"] if supports_json_flag else ["doctor"]
    doctor_out, doctor_err = run_checked(
        [binary, *doctor_args], ctx["env"]("doctor"), ctx["tmp_root"], 30, f"djg {' '.join(doctor_args)}"
    )
    try:
        report = json.loads(doctor_out.strip())
    except json.JSONDecodeError as exc:
        raise StepFailure("djg doctor 输出不是可解析的 JSON", doctor_out, doctor_err) from exc
    if not isinstance(report, dict):
        raise StepFailure(f"djg doctor JSON 顶层不是对象：{type(report).__name__}", doctor_out, doctor_err)
    real_home = str(ctx["real_home"])
    if real_home and real_home in doctor_out:
        raise StepFailure("djg doctor 输出泄露了真实用户主目录路径", doctor_out)
    if report.get("config_ok") is not True:
        raise StepFailure(f"全新临时数据目录下 doctor 报告 config_ok 非 true：{report}", doctor_out, doctor_err)

    extra = {
        "djg_version": match.group(0),
        "version_output": version_text,
        "doctor_supports_json_flag": supports_json_flag,
        "doctor_command": "djg " + " ".join(doctor_args),
        "doctor_report": report,
        "doctor_note": "djg doctor 本身输出脱敏 JSON、不接收 --json 参数，脚本按 --help 自动回退" if not supports_json_flag else "",
    }
    return f"--version={match.group(0)}，doctor JSON 解析通过（命令：{extra['doctor_command']}），不含真实主目录路径", extra


def step_demo_offline(ctx):
    cwd = ctx["tmp_root"] / "demo-cwd"
    cwd.mkdir(parents=True, exist_ok=True)
    out_auto, err_auto = run_checked(
        [ctx["djg"], "demo", "--auto"], ctx["env"]("demo-auto"), cwd, 120, "djg demo --auto"
    )
    if "3/3" not in out_auto:
        raise StepFailure("djg demo --auto 输出缺少预期通过标志 3/3", out_auto, err_auto)
    out_plain, err_plain = run_checked(
        [ctx["djg"], "demo"], ctx["env"]("demo-plain"), cwd, 120, "djg demo（stdin 关闭）"
    )
    if "3/3" not in out_plain:
        raise StepFailure("djg demo（非 --auto）输出缺少 3/3", out_plain, err_plain)
    return (
        f"djg demo --auto 与 djg demo（stdin 非交互关闭）均退出 0 且含 3/3（输出 {len(out_auto.splitlines())}+{len(out_plain.splitlines())} 行）",
        {"auto_3_3": True, "plain_3_3": True},
    )


def write_cli_config(data_home, base_url):
    data_home = pathlib.Path(data_home)
    data_home.mkdir(parents=True, exist_ok=True)
    config_toml = (
        "[defaults]\n"
        f'provider = "{PROVIDER_ID}"\n'
        f'model = "{MODEL_ID}"\n'
        'permission_mode = "auto"\n'
        'sandbox_mode = "workspace-write"\n\n'
        "[agent]\n"
        "auto_title = false\n"
        "max_retries = 0\n\n"
        f"[providers.{PROVIDER_ID}]\n"
        'name = "本地上手冒烟模型"\n'
        'protocol = "openai-chat"\n'
        f'base_url = "{base_url}"\n\n'
        f"[[providers.{PROVIDER_ID}.models]]\n"
        f'id = "{MODEL_ID}"\n'
        "context_window = 32000\n"
        "max_output_tokens = 4096\n"
    )
    (data_home / "config.toml").write_text(config_toml, encoding="utf-8")
    creds_file = data_home / "credentials.json"
    creds_file.write_text(json.dumps({PROVIDER_ID: FAKE_KEY}), encoding="utf-8")
    try:
        os.chmod(creds_file, 0o600)
    except OSError:
        pass


def step_model_task(ctx):
    workspace = ctx["tmp_root"] / "model-workspace"
    workspace.mkdir(parents=True, exist_ok=True)
    sample = workspace / SAMPLE_FILE
    sample.write_text(ORIGINAL_TEXT, encoding="utf-8")
    data_home = ctx["root_for"]("model-data")

    with running_mock_server() as (server, port):
        base_url = f"http://127.0.0.1:{port}/v1"
        write_cli_config(data_home, base_url)

        # 先用 urllib 直接验证 mock 的非流式分支与密钥校验本身可用（该请求也记录，后面按模型轮次核对）。
        direct_req = urllib.request.Request(
            f"{base_url}/chat/completions",
            data=json.dumps({"model": MODEL_ID, "stream": False, "messages": [{"role": "user", "content": "ping"}]}).encode("utf-8"),
            headers={"Content-Type": "application/json", "Authorization": f"Bearer {FAKE_KEY}"},
            method="POST",
        )
        with urllib.request.urlopen(direct_req, timeout=10) as resp:
            non_stream_check = json.loads(resp.read().decode("utf-8"))
        if non_stream_check.get("object") != "chat.completion" or not non_stream_check.get("choices"):
            raise StepFailure(f"mock 非流式响应格式不对：{non_stream_check}")

        prompt = "请把 message.txt 里的 Hello, worl! 拼写错误改成 Hello, world!，改完简短确认。"
        out, err = run_checked(
            [
                ctx["djg"], "run", "--cwd", workspace, "--mode", "auto",
                "--sandbox", "workspace-write", "--json", prompt,
            ],
            ctx["env"]("model-data", shared_home=data_home),
            workspace,
            RUN_TIMEOUT,
            "djg run（本地 mock OpenAI 模型）",
        )

    events = []
    for lineno, line in enumerate(out.splitlines(), start=1):
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError as exc:
            raise StepFailure(f"djg run --json 第 {lineno} 行不是合法 JSON：{line[:200]!r}", out, err) from exc
        if not isinstance(obj, dict):
            raise StepFailure(f"djg run --json 第 {lineno} 行不是 JSON 对象", out, err)
        events.append(obj)

    if not events:
        raise StepFailure("djg run --json 没有输出任何事件", out, err)
    run_finished = [e for e in events if e.get("type") == "run_finished"]
    if not run_finished or run_finished[-1].get("status") != "done":
        raise StepFailure(f"djg run --json 缺少 status=done 的 run_finished：{run_finished}", out, err)
    turn_done = [
        e for e in events
        if isinstance(e.get("event"), dict)
        and e["event"].get("type") == "turn_finished"
        and e["event"].get("status") == "done"
    ]
    if not turn_done:
        raise StepFailure("事件流里没有 turn_finished status=done 事件", out, err)
    approvals = [e for e in events if e.get("type") == "approval_requested"]
    if approvals:
        raise StepFailure(f"权限模式 auto 下出现了需要人工审批的请求：{len(approvals)} 次", out, err)

    session_id = next((e["session_id"] for e in events if isinstance(e.get("session_id"), str) and e["session_id"]), None)
    if not session_id:
        raise StepFailure("JSONL 事件中找不到 session_id", out, err)

    actual_text = sample.read_text(encoding="utf-8")
    if actual_text != EXPECTED_TEXT:
        raise StepFailure(f"工作区 {SAMPLE_FILE} 内容不符合预期：{actual_text!r} != {EXPECTED_TEXT!r}", out, err)
    workspace_files = sorted(p.name for p in workspace.iterdir())
    if workspace_files != [SAMPLE_FILE]:
        raise StepFailure(f"工作区出现预期外的文件改动：{workspace_files}")

    # 检查持久化会话 JSONL 与检查点产物（变更前后完整版本）。
    sessions_dir = data_home / "sessions"
    log_file = sessions_dir / f"{session_id}.jsonl"
    if not log_file.is_file():
        raise StepFailure(f"数据目录下未找到会话持久化 JSONL：{log_file.name}")
    log_lines = [line for line in log_file.read_text(encoding="utf-8").splitlines() if line.strip()]
    for line in log_lines:
        json.loads(line)
    checkpoints_dir = sessions_dir / f"{session_id}.artifacts" / "checkpoints"
    checkpoint_files = sorted(checkpoints_dir.glob("*.json")) if checkpoints_dir.is_dir() else []
    matched_cp = None
    for cp_file in checkpoint_files:
        data = json.loads(cp_file.read_text(encoding="utf-8"))
        if data.get("before") == ORIGINAL_TEXT and data.get("after") == EXPECTED_TEXT:
            matched_cp = cp_file.name
            break
    if matched_cp is None:
        raise StepFailure("checkpoints 目录里没有找到保存变更前/后内容的检查点 JSON", out, err)

    with server.records_lock:
        records = list(server.records)
    model_records = [r for r in records if r.get("stream") is True]
    if len(model_records) < 3:
        raise StepFailure(f"mock 服务收到的流式模型请求不足 3 次（read/edit/总结），实际 {len(model_records)}", out, err)
    if not all(r["auth_ok"] for r in records):
        raise StepFailure("mock 服务收到缺少正确 Bearer 测试密钥的请求", out, err)

    extra = {
        "mock_port": port,
        "session_id": session_id,
        "jsonl_event_lines": len(events),
        "persisted_jsonl_lines": len(log_lines),
        "checkpoint_matched": matched_cp,
        "model_stream_requests": len(model_records),
        "approvals_requested": 0,
        "checkpoint_before_after_verified": True,
        "non_stream_mock_selfcheck": True,
        "mock_server_closed": True,
    }
    detail = (
        f"djg run 退出 0、{len(events)} 行 JSONL 全部可解析、终态 done、无审批弹窗；"
        f"{SAMPLE_FILE} 按预期修改；持久化 JSONL {len(log_lines)} 行 + 检查点 {matched_cp} 就位"
    )
    return detail, extra


def step_package_negative(ctx):
    """主动构造非 App 目录与损坏 DMG，确认校验代码会明确失败而不是误报通过。"""
    bad_app = ctx["tmp_root"] / "NonAppDummy.app"
    (bad_app / "Contents" / "Resources").mkdir(parents=True, exist_ok=True)
    (bad_app / "Contents" / "Resources" / "dummy.txt").write_text("not a bundle", encoding="utf-8")
    try:
        verify_app_bundle(bad_app, run_codesign=False)
    except StepFailure as exc:
        non_app_reason = str(exc)
    else:
        raise StepFailure("非 App 包负例未被拦截（错误地通过了校验）")

    corrupt_dmg_rejected = None
    if sys.platform == "darwin":
        corrupt_dmg = ctx["tmp_root"] / "corrupt-invalid.dmg"
        corrupt_dmg.write_bytes(b"NOT_A_REAL_DMG_IMAGE_" * 64 + os.urandom(256))
        mount_point = ctx["tmp_root"] / "corrupt-mount"
        mount_point.mkdir(parents=True, exist_ok=True)
        proc = run_cmd(
            ["hdiutil", "attach", "-nobrowse", "-readonly", "-mountpoint", mount_point, corrupt_dmg],
            clean_env_for_tool(), ctx["tmp_root"], 60, "hdiutil attach（损坏镜像负例）",
        )
        if proc.returncode == 0:
            run_cmd(["hdiutil", "detach", "-force", mount_point], clean_env_for_tool(), ctx["tmp_root"], 60, "清理误挂载")
            raise StepFailure("损坏的 DMG 负例未被 hdiutil 拒绝")
        corrupt_dmg_rejected = True

    return (
        f"非 App 包被明确拒绝（{non_app_reason}）"
        + (f"；损坏 DMG 被 hdiutil 拒绝（退出非零）" if corrupt_dmg_rejected else "；非 macOS 跳过 hdiutil 负例"),
        {"non_app_rejected": True, "corrupt_dmg_rejected": corrupt_dmg_rejected},
    )


# ---------------------------------------------------------------- 人工实测记录模板


CHECKLIST_TEMPLATE = """# 大结果（Dajieguo）新用户首次上手实测记录表（人工填写模板）

> **重要说明**：本文件是**人工实测记录模板**，用于发给**至少 3 位此前未使用过本产品的新用户**，由每位受试者独立完成测试后如实填写。
> 自动化脚本（`scripts/onboarding_smoke.py`）只覆盖机器可验证的安装包/CLI/协议链路检查，**不填写本表，也不代表或声称任何真人测试已经完成**。
> 填写时请隐去真实 API Key、账号密码与个人隐私路径（可用 `~` 代替家目录）。

## 一、统一实测任务说明（给受试者看的步骤）

请像第一次使用这款产品一样，按自己的理解完成下面 5 步；过程中**除非完全卡住，不要向开发者求助**，并随手记下每一步耗时与困惑：

1. **安装**：按拿到的安装包说明完成安装并首次启动。
2. **连接模型**：在设置里添加一个模型服务商（填服务地址与 API Key），选中默认模型，确认模型可用。
3. **跑一个小任务**：选一个测试文件夹（不要选重要资料目录），让它修改一个小文本文件（例如把文件里的一处拼写错误改掉）。
4. **看差异**：在界面上找到刚才的改动差异（Diff）并看懂它改了哪几行、改了什么。
5. **还原**：使用产品的恢复/还原功能撤销这次修改，打开文件确认内容已经变回修改前的样子。

---

## 二、受试者实测记录（每位新用户复制填写一份；下方已附 3 份空白表）

### 受试者 1 记录表

| 项目 | 填写内容 |
| --- | --- |
| 受试者编号 / 代号（勿写真名） | 新用户 1 |
| 是否此前完全没用过本产品 | 是 / 否： |
| 环境：操作系统与版本 | 例如 macOS 15.6 / Windows 11 24H2 / Ubuntu 24.04 |
| 环境：芯片架构 | 例如 Apple Silicon (arm64) / Intel (x64) |
| 安装包版本与来源 | 版本号：；来源（官网 dmg / GitHub Release / 内部构建 / 其他）： |
| 安装耗时（秒或分钟） |  |
| 安装方式是否顺利、有无报错或拦截 |  |
| 首次启动是否顺利（时间、是否闪退/白屏/打不开） |  |
| 连接模型耗时与卡点（找入口、填地址/Key、选默认模型各卡在哪） |  |
| 连接模型后是否确认能正常回复 | 是 / 否： |
| 是否无需帮助完成跑小任务 | 是（无求助）/ 否（求助次数与原因）： |
| 是否成功找到并查看差异（Diff） | 是 / 否： |
| 是否能正确理解差异改了什么 | 完全看懂 / 部分看懂 / 看不懂（说明原因）： |
| 是否独立完成还原 | 是 / 否（卡住位置）： |
| 还原后是否亲自打开文件确认恢复原样 | 是，完全一致 / 是，但内容不对 / 没确认： |
| 首次上手总耗时（从开始安装到还原确认） |  |
| 是否发现双份安装（如 `/Applications` 出现两份 App、新旧名字并存） | 无 / 有（路径与名称）： |
| 是否遇到权限卡点（macOS 权限弹窗、命令权限审批、文件夹读写权限等） | 无 / 有（弹窗原文或提示）： |
| 遇到的困惑与卡点（时间线流水账） |  |
| 原话反馈（尽量逐字记录受试者抱怨/疑问/夸奖的原句） | 1. “……”<br>2. “……”<br>3. “……” |
| 建议优先修复的问题（按影响排序） | 1. <br>2. <br>3. |
| 跟进 issue 链接 / 编号 |  |

### 受试者 2 记录表

| 项目 | 填写内容 |
| --- | --- |
| 受试者编号 / 代号（勿写真名） | 新用户 2 |
| 是否此前完全没用过本产品 | 是 / 否： |
| 环境：操作系统与版本 |  |
| 环境：芯片架构 |  |
| 安装包版本与来源 | 版本号：；来源： |
| 安装耗时（秒或分钟） |  |
| 安装方式是否顺利、有无报错或拦截 |  |
| 首次启动是否顺利 |  |
| 连接模型耗时与卡点 |  |
| 连接模型后是否确认能正常回复 |  |
| 是否无需帮助完成跑小任务 |  |
| 是否成功找到并查看差异（Diff） |  |
| 是否能正确理解差异改了什么 |  |
| 是否独立完成还原 |  |
| 还原后是否亲自打开文件确认恢复原样 |  |
| 首次上手总耗时 |  |
| 是否发现双份安装 |  |
| 是否遇到权限卡点 |  |
| 遇到的困惑与卡点（时间线流水账） |  |
| 原话反馈 | 1. “……”<br>2. “……”<br>3. “……” |
| 建议优先修复的问题（按影响排序） | 1. <br>2. <br>3. |
| 跟进 issue 链接 / 编号 |  |

### 受试者 3 记录表

| 项目 | 填写内容 |
| --- | --- |
| 受试者编号 / 代号（勿写真名） | 新用户 3 |
| 是否此前完全没用过本产品 | 是 / 否： |
| 环境：操作系统与版本 |  |
| 环境：芯片架构 |  |
| 安装包版本与来源 | 版本号：；来源： |
| 安装耗时（秒或分钟） |  |
| 安装方式是否顺利、有无报错或拦截 |  |
| 首次启动是否顺利 |  |
| 连接模型耗时与卡点 |  |
| 连接模型后是否确认能正常回复 |  |
| 是否无需帮助完成跑小任务 |  |
| 是否成功找到并查看差异（Diff） |  |
| 是否能正确理解差异改了什么 |  |
| 是否独立完成还原 |  |
| 还原后是否亲自打开文件确认恢复原样 |  |
| 首次上手总耗时 |  |
| 是否发现双份安装 |  |
| 是否遇到权限卡点 |  |
| 遇到的困惑与卡点（时间线流水账） |  |
| 原话反馈 | 1. “……”<br>2. “……”<br>3. “……” |
| 建议优先修复的问题（按影响排序） | 1. <br>2. <br>3. |
| 跟进 issue 链接 / 编号 |  |

---

## 三、3 人横向汇总与跟进（主持人填，收齐 3 份后再汇总）

| 维度 | 新用户 1 | 新用户 2 | 新用户 3 |
| --- | --- | --- | --- |
| OS / 芯片 |  |  |  |
| 安装包版本与来源 |  |  |  |
| 安装耗时 |  |  |  |
| 首次启动顺利 |  |  |  |
| 连接模型耗时 |  |  |  |
| 无需帮助完成小任务 |  |  |  |
| 看懂差异 |  |  |  |
| 完成还原并核对原文 |  |  |  |
| 首次上手总耗时 |  |  |  |
| 双份安装 / 权限卡点 |  |  |  |
| 跟进 issue |  |  |  |

- [ ] 已收齐 **≥ 3 位新用户**各自独立填写的记录表（未由开发者代填或代跑）。
- [ ] 高频卡点（≥ 2 人遇到）已建立对应 issue 并记录链接。
- [ ] 汇总中未粘贴任何真实 API Key 或个人敏感信息。
"""


def write_checklist(path):
    out = pathlib.Path(path).expanduser().resolve()
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(CHECKLIST_TEMPLATE, encoding="utf-8")
    return out


# ---------------------------------------------------------------- 主流程与 JSON 摘要


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--djg", help=f"指定被测 djg 二进制路径（默认 {target_dir() / 'debug' / ('djg' + EXE_SUFFIX)}，不存在则 cargo build -p djg-cli）")
    parser.add_argument("--no-build", action="store_true", help="缺少默认 djg 时不自动编译（直接报错）")
    parser.add_argument("--dmg", help="可选：macOS .dmg 路径；挂载到临时目录后拷出 .app 做结构与 codesign 检查")
    parser.add_argument("--app-dir", help="可选：本机已有或拷出的 .app 路径，直接做结构与 codesign 检查")
    parser.add_argument("--keep", action="store_true", help="调试时保留临时目录（默认全部清理，并在摘要里报告清理结果）")
    parser.add_argument("--write-checklist", metavar="PATH", help="生成中文《新用户首次上手实测记录表》Markdown 人工模板到指定路径后退出")
    parser.add_argument("--summary-json", metavar="PATH", help="可选：把结构化 JSON 摘要额外写入指定文件")
    args = parser.parse_args(argv)

    if args.write_checklist:
        target = write_checklist(args.write_checklist)
        print(f"已生成人工实测记录模板（供至少 3 位新用户各填一份，不代表真人实测已完成）：{target}")
        return 0

    total_start = time.monotonic()
    tmp_root = pathlib.Path(tempfile.mkdtemp(prefix="djg-onboarding-smoke-")).resolve()
    fake_home = (tmp_root / "fake-home").resolve()
    fake_home.mkdir(parents=True, exist_ok=True)
    real_home = pathlib.Path(os.environ.get("HOME") or str(pathlib.Path.home())).resolve()

    env_cache = {}
    data_dir_cache = {}

    def data_dir_for(name):
        if name not in data_dir_cache:
            p = (tmp_root / f"djg-home-{name}").resolve()
            p.mkdir(parents=True, exist_ok=True)
            data_dir_cache[name] = p
        return data_dir_cache[name]

    def env_for(name, shared_home=None):
        home_dir = pathlib.Path(shared_home) if shared_home else data_dir_for(name)
        # 每次独立子步骤都给独立 fake_home（HOME/USERPROFILE），避免 demo 在共享 HOME 下留缓存互相干扰。
        sub_home = fake_home if shared_home else (tmp_root / f"fake-home-{name}").resolve()
        return clean_env(home_dir, sub_home)

    # 决定被测 djg：显式 --djg 原样使用；默认仓库 target/debug/djg，不存在时先 cargo build -p djg-cli。
    djg = pathlib.Path(args.djg).expanduser().resolve() if args.djg else (target_dir() / "debug" / f"djg{EXE_SUFFIX}").resolve()
    if not djg.is_file() and not args.djg and not args.no_build:
        print("[RUN ] build djg-cli（默认 target/debug/djg 不存在）", flush=True)
        build_env = env_for("cargo-build")
        # 编译时 HOME 仍指向临时 fake_home，但 CARGO_HOME / RUSTUP_HOME 已指向真实工具链缓存。
        run_checked(["cargo", "build", "-p", "djg-cli"], build_env, ROOT, CARGO_TIMEOUT, "cargo build -p djg-cli")
    if not djg.is_file():
        print(f"找不到被测 djg 二进制：{djg}", file=sys.stderr)
        shutil.rmtree(tmp_root, ignore_errors=not args.keep)
        return 2

    ctx = {
        "tmp_root": tmp_root,
        "djg": djg,
        "real_home": real_home,
        "env": env_for,
        "root_for": data_dir_for,
    }

    steps = [
        ("install-binary-doctor", step_install_binary),
        ("demo-offline", step_demo_offline),
        ("model-task-mock-http", step_model_task),
        ("package-negative-selfcheck", step_package_negative),
    ]
    if args.app_dir:
        steps.append(("app-dir-verify", lambda c: _step_app_dir(c, args.app_dir)))
    if args.dmg:
        steps.append(("dmg-verify", lambda c: _step_dmg(c, args.dmg)))

    results = []
    try:
        for name, func in steps:
            started = time.monotonic()
            print(f"[RUN ] {name}", flush=True)
            try:
                detail, extra = func(ctx)
                elapsed = round(time.monotonic() - started, 3)
                results.append({"name": name, "status": "PASS", "seconds": elapsed, "detail": detail, "extra": extra})
                print(f"[PASS] {name} ({elapsed:.2f}s) {detail}", flush=True)
            except StepFailure as exc:
                elapsed = round(time.monotonic() - started, 3)
                results.append({
                    "name": name, "status": "FAIL", "seconds": elapsed,
                    "detail": str(exc), "stdout_tail": tail(exc.stdout), "stderr_tail": tail(exc.stderr),
                })
                print(f"[FAIL] {name} ({elapsed:.2f}s) {exc}", flush=True)
            except Exception as exc:
                elapsed = round(time.monotonic() - started, 3)
                results.append({"name": name, "status": "FAIL", "seconds": elapsed, "detail": repr(exc)})
                print(f"[FAIL] {name} ({elapsed:.2f}s) {exc!r}", flush=True)
    finally:
        if not args.keep:
            shutil.rmtree(tmp_root, ignore_errors=True)

    total_elapsed = round(time.monotonic() - total_start, 3)
    temp_cleaned = not tmp_root.exists()
    all_pass = all(r["status"] == "PASS" for r in results)
    summary = {
        "name": "onboarding_smoke",
        "status": "PASS" if (all_pass and (temp_cleaned or args.keep)) else "FAIL",
        "djg": str(djg),
        "steps": results,
        "total_seconds": total_elapsed,
        "temp_dir_cleaned": temp_cleaned if not args.keep else False,
        "keep_requested": bool(args.keep),
        "mock_port_closed_check": all(
            _port_is_free(r["extra"]["mock_port"]) for r in results
            if r["status"] == "PASS" and "mock_port" in r.get("extra", {})
        ),
        "manual_human_testing_completed": False,
        "manual_human_testing_note": "机器冒烟通过不代表 3 位新用户真人实测已完成；真人实测须用 --write-checklist 生成模板另行填写。",
    }
    if not summary["mock_port_closed_check"] and summary["status"] == "PASS":
        summary["status"] = "FAIL"
    if not args.keep and not temp_cleaned:
        summary["status"] = "FAIL"

    print("\n=== ONBOARDING SMOKE JSON SUMMARY ===")
    print(json.dumps(summary, ensure_ascii=False, indent=2))
    print("=== END ONBOARDING SMOKE JSON SUMMARY ===")

    if args.summary_json:
        out_path = pathlib.Path(args.summary_json).expanduser().resolve()
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    failures = [r for r in results if r["status"] != "PASS"]
    for r in failures:
        print(f"\n--- 失败详情：{r['name']} ({r['detail']}) ---", file=sys.stderr)
        if r.get("stdout_tail"):
            print(f"stdout 末尾：\n{r['stdout_tail']}", file=sys.stderr)
        if r.get("stderr_tail"):
            print(f"stderr 末尾：\n{r['stderr_tail']}", file=sys.stderr)

    return 0 if summary["status"] == "PASS" else 1


def _port_is_free(port):
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind(("127.0.0.1", port))
        return True
    except OSError:
        return False


def _step_app_dir(ctx, app_dir):
    info = verify_app_bundle(pathlib.Path(app_dir), run_codesign=True)
    return (
        f".app 结构通过（{info['app_name']}，主程序 {info['main_executable']}，版本 {info['version']}），{info['codesign_detail']}"
        + (f"，包内 djg --version：{info['cli_version']}" if info["cli_version"] else "（包内未附独立 djg CLI，未运行主 GUI 程序）"),
        info,
    )


def _step_dmg(ctx, dmg_path):
    info = verify_dmg_and_copy(dmg_path, ctx["tmp_root"])
    return (
        f"DMG 只读挂载→拷出→detach 成功（挂载点下 .app 唯一）；副本 {info['app_name']} 版本 {info['version']}，"
        f"主程序存在，{info['codesign_detail']}"
        + (f"，包内 djg --version：{info['cli_version']}" if info["cli_version"] else "（包内未附独立 djg CLI，未运行主 GUI 程序）"),
        info,
    )


if __name__ == "__main__":
    sys.exit(main())
