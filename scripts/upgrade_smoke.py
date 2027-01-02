#!/usr/bin/env python3
"""上一公开版（默认 v0.25.7）真实数据目录升级到当前版本的真实演练。

用法：
  python3 -B scripts/upgrade_smoke.py --old-djg /path/to/v0.25.7/djg [--new-djg /path/to/djg] [--output report.json]
  python3 -B scripts/upgrade_smoke.py --old-version 0.25.7 --old-src /path/to/v0.25.7/checkout
  python3 -B scripts/upgrade_smoke.py --old-version 0.25.7   # 匿名查 Release 资产；无平台 CLI 资产则自动从 v<版本> tag 构建

流程：
  1. 用旧版 `djg` 二进制在临时 DAJIEGUO_HOME/HOME 下对本地 mock OpenAI 端点跑两轮真实会话，
     产生真实 `config.toml`（未分片）、`.jsonl` + `.meta.json`、`workbench/state.sqlite3`；
     定时任务清单取自入仓的真实 v0.25.7 `Scheduler` 生成文件 `schedules.json`（旧版 CLI 无定时任务子命令，
     该文件由旧版类型序列化生成并已随夹具入库，不手写冒充）。
  2. 用当前版本 `djg` 打开旧目录（`doctor`/`config`/`sessions`），并用 `--resume` 真实续写会话；
     再运行 `cargo run -p djg-plugins --example upgrade_migrate -- --dir ...` 触发配置分片迁移与调度器恢复。
  3. 断言 `.version`、分片、`.v1.bak` 原文、自定义配置值、JSONL 旧行字节级前缀不变与追加行合法 JSON、
     定时任务字段保留 / Running→Interrupted / 高权限未审阅停用、工作台 SQLite `PRAGMA integrity_check` = ok。

所有子进程均使用独立临时 HOME 与 DAJIEGUO_HOME，绝不触碰真实 ~/.dajieguo。
"""

import argparse
import hashlib
import json
import os
import pathlib
import shutil
import sqlite3
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE_SUFFIX = ".exe" if os.name == "nt" else ""
FIXTURE_SCHEDULES = (
    ROOT / "crates" / "djg-plugins" / "tests" / "fixtures" / "upgrade" / "v0.25.7" / "schedules.json"
)
SHARDS = ["models.toml", "agent.toml", "security.toml", "app.toml", "ui.toml"]
SECRET_ENV_MARKERS = ("API_KEY", "SECRET", "TOKEN", "PASSWORD", "PRIVATE_KEY", "ACCESS_KEY")
ENV_ALLOW_UPPER = {
    "PATH", "TMPDIR", "TMP", "TEMP", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
    "SYSTEMROOT", "COMSPEC", "WINDIR", "PATHEXT", "OS", "USER", "LOGNAME",
    "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "HOME", "USERPROFILE",
    "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO", "RUSTC", "RUSTFLAGS", "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER", "CARGO_BUILD_RUSTFLAGS", "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET",
    "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH", "CC", "CXX", "CFLAGS", "CXXFLAGS", "AR", "LIBCLANG_PATH",
}
DEFAULT_OLD_COMMIT = "a14143d29ca90a5df669686d20e7844c0d442d678ec75f1f7bbc9f6a2fbfd106"
CUSTOM_INSTRUCTIONS = "V0257_UPGRADE_CUSTOM_MARKER_保留自定义指令"


def target_dir():
    configured = os.environ.get("CARGO_TARGET_DIR")
    return pathlib.Path(configured).resolve() if configured else (ROOT / "target")


def clean_env(home_dir, fake_home):
    """逐个实际环境变量名判断白名单（大小写归一后比较），避免 Windows 漏掉 SystemRoot 或混入密钥。"""
    env = {}
    real_home = pathlib.Path(os.environ.get("HOME") or str(pathlib.Path.home()))
    for key in list(os.environ.keys()):
        upper = key.upper()
        value = os.environ.get(key)
        if value is None:
            continue
        if upper in ENV_ALLOW_UPPER and not any(m in upper for m in SECRET_ENV_MARKERS):
            # 强制隔离的 HOME 类变量后面统一覆盖，不在这里透传。
            if upper in ("HOME", "USERPROFILE"):
                continue
            env[key] = value
    env.setdefault("CARGO_HOME", str(real_home / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(real_home / ".rustup"))
    env["HOME"] = str(fake_home)
    env["DAJIEGUO_HOME"] = str(home_dir)
    env["USERPROFILE"] = str(home_dir)
    env["NO_PROXY"] = "127.0.0.1,localhost"
    assert not any(marker in key.upper() for key in env for marker in SECRET_ENV_MARKERS), "secret env leaked"
    return env


def run_cmd(cmd, env, cwd=ROOT, timeout=180):
    try:
        proc = subprocess.run(
            [str(c) for c in cmd], cwd=str(cwd), env=env, capture_output=True, text=True, timeout=timeout
        )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError("命令超时（{}s）：{}".format(timeout, cmd[0])) from exc
    return proc


def toml_str(value):
    out = ['"']
    for ch in str(value):
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ord(ch) < 0x20:
            out.append("\\u%04x" % ord(ch))
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


class LocalMockOpenAI:
    """固定回复的本地 OpenAI SSE 服务：旧版/新版各跑两轮真实模型适配器与 JSONL 落盘。"""

    def __init__(self):
        self.request_count = 0
        self.lock = threading.Lock()
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_POST(self):
                if not self.path.endswith("/chat/completions"):
                    self.send_response(404)
                    self.end_headers()
                    return
                length = int(self.headers.get("Content-Length") or 0)
                try:
                    body = json.loads(self.rfile.read(length).decode("utf-8"))
                except Exception:
                    self.send_response(400)
                    self.end_headers()
                    return
                with outer.lock:
                    outer.request_count += 1
                last_user = ""
                for m in body.get("messages", []):
                    if m.get("role") == "user" and isinstance(m.get("content"), str):
                        last_user = m["content"]
                reply = "Offline assistant reply to: " + last_user[:60]
                chunks = [
                    {
                        "id": "chatcmpl-upg", "object": "chat.completion.chunk", "created": 1,
                        "model": body.get("model", "mock-0257-model"),
                        "choices": [{"index": 0, "delta": {"role": "assistant", "content": reply}, "finish_reason": None}],
                    },
                    {
                        "id": "chatcmpl-upg", "object": "chat.completion.chunk", "created": 1,
                        "model": body.get("model", "mock-0257-model"),
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    },
                    {
                        "id": "chatcmpl-upg", "object": "chat.completion.chunk", "created": 1,
                        "model": body.get("model", "mock-0257-model"), "choices": [],
                        "usage": {"prompt_tokens": 64, "completion_tokens": 16, "total_tokens": 80},
                    },
                ]
                data = "".join("data: " + json.dumps(c, ensure_ascii=False) + "\n\n" for c in chunks) + "data: [DONE]\n\n"
                raw = data.encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(raw)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(raw)
                self.close_connection = True

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def start(self):
        self.thread.start()
        return "http://127.0.0.1:{}/v1".format(self.httpd.server_address[1])

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


def anonymous_release_assets(version):
    url = "https://api.github.com/repos/dajieguo-dev/dajieguo/releases/tags/v{}".format(version)
    req = urllib.request.Request(url, headers={"User-Agent": "dajieguo-upgrade-smoke", "Accept": "application/vnd.github+json"})
    with urllib.request.urlopen(req, timeout=30) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    return data.get("assets", [])


def download_url(url, dest):
    req = urllib.request.Request(url, headers={"User-Agent": "dajieguo-upgrade-smoke"})
    with urllib.request.urlopen(req, timeout=120) as resp, open(str(dest), "wb") as out:
        shutil.copyfileobj(resp, out)


def extract_djg_from_archive(archive_path, dest_dir):
    name = archive_path.name
    if name.endswith(".zip"):
        with zipfile.ZipFile(str(archive_path)) as zf:
            for member in zf.namelist():
                base = member.replace("\\", "/").rstrip("/").split("/")[-1]
                if base in ("djg.exe", "djg"):
                    zf.extract(member, str(dest_dir))
                    found = dest_dir / member
                    if os.name != "nt":
                        found.chmod(0o755)
                    return found
    elif name.endswith(".tar.gz") or name.endswith(".tgz"):
        with tarfile.open(str(archive_path), "r:gz") as tf:
            for member in tf.getmembers():
                base = member.name.replace("\\", "/").rstrip("/").split("/")[-1]
                if member.isfile() and base in ("djg", "djg.exe"):
                    tf.extract(member, str(dest_dir))
                    found = dest_dir / member.name
                    found.chmod(0o755)
                    return found
    return None


def build_old_from_src(src_checkout, build_root):
    src_checkout = pathlib.Path(src_checkout).resolve()
    target = build_root / "old-build-target"
    env = clean_env(build_root / "cargo-home", build_root / "cargo-fake-home")
    env["CARGO_TARGET_DIR"] = str(target)
    if os.environ.get("RUSTC_WRAPPER"):
        env["RUSTC_WRAPPER"] = os.environ["RUSTC_WRAPPER"]
    elif shutil.which("sccache"):
        env["RUSTC_WRAPPER"] = "sccache"
    if os.environ.get("CARGO_BUILD_JOBS"):
        env["CARGO_BUILD_JOBS"] = os.environ["CARGO_BUILD_JOBS"]
    proc = run_cmd(["cargo", "build", "--locked", "-p", "djg-cli"], env=env, cwd=src_checkout, timeout=1800)
    if proc.returncode != 0:
        raise RuntimeError("旧版 djg-cli 构建失败：\n" + "\n".join(proc.stderr.splitlines()[-20:]))
    binary = target / "debug" / ("djg" + EXE_SUFFIX)
    if not binary.is_file():
        raise RuntimeError("构建后找不到旧版二进制 {}".format(binary))
    return binary


def resolve_old_binary(args, work_root):
    """返回 (old_binary_path, provenance_dict, temp_worktree_to_remove, temp_old_target_to_clean)。"""
    if args.old_djg:
        p = pathlib.Path(args.old_djg).expanduser().resolve()
        if not p.is_file():
            raise SystemExit("--old-djg 不存在: {}".format(p))
        return p, {"source": "explicit_binary", "path_recorded_only_in_temp": True}, None, None

    if args.old_src:
        binary = build_old_from_src(args.old_src, work_root)
        return binary, {"source": "old_src_build", "old_src": str(args.old_src)}, None, work_root / "old-build-target"

    version = args.old_version
    asset_lookup_error = None
    try:
        assets = anonymous_release_assets(version)
    except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError) as exc:
        # 共享出口匿名 API 限流（403/429）时不让整个升级演练失败，回退本地 tag 源码构建。
        assets = []
        asset_lookup_error = "{}: {}".format(type(exc).__name__, exc)
    asset_names = [a.get("name") for a in assets]
    arch = platform_machine()
    candidates = []
    if os.name == "nt":
        candidates = ["windows-x64.zip"]
    elif sys.platform.startswith("linux"):
        candidates = ["linux-{}.tar.gz".format("arm64" if arch in ("arm64", "aarch64") else "x64")]
    else:
        candidates = []

    dl_dir = work_root / "release-dl"
    dl_dir.mkdir(parents=True, exist_ok=True)
    for cand in candidates:
        match = next((a for a in assets if a.get("name") == cand), None)
        if not match:
            continue
        archive_path = dl_dir / cand
        try:
            download_url(match["browser_download_url"], archive_path)
            found = extract_djg_from_archive(archive_path, dl_dir / cand.replace("/", "_"))
            if found:
                return found, {"source": "github_release_cli_asset", "asset_name": cand, "release_assets_seen": asset_names}, None, None
        except Exception:
            continue

    # macOS Release 只有 GUI App 包（无独立 djg CLI），自动从 v<version> tag 构建。
    tag = "v{}".format(version)
    temp_src = pathlib.Path(tempfile.mkdtemp(prefix="djg-old-src-", dir=str(work_root)))
    temp_src.rmdir()
    proc = run_cmd(["git", "-C", str(ROOT), "worktree", "add", "--detach", str(temp_src), tag], env=clean_env(work_root / "h1", work_root / "h2"), cwd=ROOT, timeout=120)
    if proc.returncode != 0:
        raise RuntimeError("无法创建旧 tag worktree {}: {}".format(tag, proc.stderr[-500:]))
    commit_proc = run_cmd(["git", "rev-parse", "HEAD"], env=os.environ.copy(), cwd=temp_src, timeout=30)
    commit = commit_proc.stdout.strip()
    binary = build_old_from_src(temp_src, work_root)
    return binary, {
        "source": "tag_source_build_fallback",
        "release_asset_lookup_error": asset_lookup_error,
        "tag": tag,
        "commit": commit,
        "release_assets_seen": asset_names,
    }, temp_src, work_root / "old-build-target"


def platform_machine():
    import platform
    return platform.machine().lower()


def write_legacy_config(config_path, base_url):
    text = """[defaults]
provider = "upgrade-mock"
model = "mock-0257-model"

[providers.upgrade-mock]
name = "Upgrade Mock"
protocol = "openai-chat"
base_url = {base_url}

[[providers.upgrade-mock.models]]
id = "mock-0257-model"

[agent]
max_steps = 37
custom_instructions = {custom}
auto_compact = true

[permissions]
allow = ["bash:pwd"]

[sandbox]
network_access = false

[storage]
automatic = false
checkpoint_days = 23
archived_days = 45

[ui]
theme = "dark"
locale = "zh-CN"
""".format(base_url=toml_str(base_url), custom=toml_str(CUSTOM_INSTRUCTIONS))
    config_path.parent.mkdir(parents=True, exist_ok=True)
    config_path.write_text(text, encoding="utf-8")
    return text.encode("utf-8")


def parse_last_json_line(text, marker=None):
    lines = text.splitlines()
    for line in reversed(lines):
        if marker and line.startswith(marker):
            return json.loads(line[len(marker):])
        if not marker and line.strip().startswith("{"):
            try:
                return json.loads(line)
            except Exception:
                pass
    return None


def main():
    parser = argparse.ArgumentParser(description="上一公开版真实升级演练（全程隔离临时目录）")
    parser.add_argument("--old-djg", help="上一公开版 djg 二进制路径")
    parser.add_argument("--old-version", default="0.25.7", help="上一公开版版本号，默认 0.25.7")
    parser.add_argument("--old-src", help="旧版源码 checkout（含 Cargo.toml 的 v0.25.7 树）")
    parser.add_argument("--new-djg", help="当前构建的 djg 二进制路径（默认 CARGO_TARGET_DIR/debug/djg 或 target/debug/djg）")
    parser.add_argument("--no-build", action="store_true", help="跳过当前 djg 与 upgrade_migrate 示例的 cargo build")
    parser.add_argument("--output", help="报告 JSON 写出路径（默认同时打印摘要到 stdout）")
    parser.add_argument("--keep-temp", action="store_true", help="失败或完成后保留临时目录")
    args = parser.parse_args()

    work_root = pathlib.Path(tempfile.mkdtemp(prefix="djg-upgrade-smoke-"))
    temp_worktree = None
    old_target_to_clean = None
    mock = None
    checks = {}
    commands_run = []
    try:
        build_base_env = clean_env(work_root / "build-home", work_root / "build-fake")
        old_bin, provenance, temp_worktree, old_target_to_clean = resolve_old_binary(args, work_root)

        new_bin = pathlib.Path(args.new_djg).resolve() if args.new_djg else (target_dir() / "debug" / ("djg" + EXE_SUFFIX))
        build_target = new_bin.parent.parent if args.new_djg else target_dir()
        helper_bin = build_target / "debug" / "examples" / ("upgrade_migrate" + EXE_SUFFIX)
        if not args.no_build:
            env = clean_env(work_root / "new-cargo-home", work_root / "new-cargo-fake")
            env["CARGO_TARGET_DIR"] = str(build_target)
            for pkg_args, expect_bin in [
                (["cargo", "build", "--locked", "-p", "djg-cli"], new_bin),
                (["cargo", "build", "--locked", "-p", "djg-plugins", "--example", "upgrade_migrate"], helper_bin),
            ]:
                commands_run.append(" ".join(pkg_args))
                proc = run_cmd(pkg_args, env=env, cwd=ROOT, timeout=1800)
                if proc.returncode != 0:
                    raise RuntimeError("{} 失败：\n{}".format(" ".join(pkg_args), "\n".join(proc.stderr.splitlines()[-30:])))
        if not new_bin.is_file() or not helper_bin.is_file():
            raise RuntimeError("缺少当前二进制：{} 或 {}（先去掉 --no-build 构建）".format(new_bin, helper_bin))

        # 临时数据目录与真实 HOME 隔离。
        data_home = work_root / "legacy-data"
        fake_home = work_root / "legacy-fake-home"
        ws = work_root / "legacy-workspace"
        for d in (data_home, fake_home, ws):
            d.mkdir(parents=True, exist_ok=True)
        env = clean_env(data_home, fake_home)

        ver_proc = run_cmd([old_bin, "--version"], env=env, timeout=30)
        old_version_out = ver_proc.stdout.strip()
        commands_run.append("{} --version".format(old_bin.name))
        old_commit = provenance.get("commit")
        if args.old_djg:
            # 尽量从传入二进制同级源码树或已知默认 tag 记录来源 commit。
            old_commit = args.old_commit if hasattr(args, "old_commit") else DEFAULT_OLD_COMMIT

        mock = LocalMockOpenAI()
        base_url = mock.start()

        config_bytes = write_legacy_config(data_home / "config.toml", base_url)
        if not FIXTURE_SCHEDULES.is_file():
            raise RuntimeError("缺少已入库的真实旧版 schedules.json 夹具：{}".format(FIXTURE_SCHEDULES))
        shutil.copyfile(str(FIXTURE_SCHEDULES), str(data_home / "schedules.json"))

        # 1) 旧版离线读取配置 / doctor。
        commands_run.append("old djg doctor")
        doc_old = run_cmd([old_bin, "doctor"], env=env, cwd=ws, timeout=60)
        if doc_old.returncode != 0:
            raise RuntimeError("旧版 djg doctor 失败：{}".format(doc_old.stderr[-600:]))
        doctor_old_json = json.loads(doc_old.stdout.strip().splitlines()[-1])

        # 2) 旧版二进制跑两轮真实会话，生成 .jsonl + .meta.json 与账本记录。
        commands_run.append("old djg run (turn 1)")
        run1 = run_cmd(
            [old_bin, "run", "V0257_OLD_TURN 1: first user message in legacy release", "--cwd", str(ws),
             "--model", "upgrade-mock/mock-0257-model", "--mode", "auto", "--sandbox", "workspace-write", "--json"],
            env=env, cwd=ws, timeout=120,
        )
        if run1.returncode != 0:
            raise RuntimeError("旧版第 1 轮 djg run 失败（exit {}）：\n{}\n{}".format(run1.returncode, run1.stderr[-1500:], run1.stdout[-1500:]))
        jsonls = sorted((data_home / "sessions").glob("*.jsonl"))
        if len(jsonls) != 1:
            raise RuntimeError("旧版第 1 轮后应恰好有 1 个会话 JSONL，实际 {}".format(len(jsonls)))
        session_jsonl = jsonls[0]
        sid = session_jsonl.stem

        commands_run.append("old djg run --resume (turn 2)")
        run2 = run_cmd(
            [old_bin, "run", "V0257_OLD_TURN 2: second user message in legacy release", "--resume", sid,
             "--model", "upgrade-mock/mock-0257-model", "--mode", "auto", "--sandbox", "workspace-write", "--json",
             "--allow-history-transfer"],
            env=env, cwd=ws, timeout=120,
        )
        if run2.returncode != 0:
            raise RuntimeError("旧版第 2 轮 djg run --resume 失败：{}".format(run2.stderr[-1200:]))

        jsonl_before_upgrade = session_jsonl.read_bytes()
        old_lines = [l for l in jsonl_before_upgrade.splitlines() if l.strip()]
        old_types = [json.loads(l).get("type") for l in old_lines]
        checks["old_jsonl_has_user_and_assistant"] = "user_message" in old_types and "assistant_message" in old_types
        if not all(checks.values()):
            raise RuntimeError("旧版 JSONL 内容不满足预期：{}".format(checks))
        meta_path = data_home / "sessions" / "{}.meta.json".format(sid)
        meta_before = json.loads(meta_path.read_text(encoding="utf-8"))
        old_db = data_home / "workbench" / "state.sqlite3"
        if not old_db.is_file():
            raise RuntimeError("旧版未生成工作台 SQLite {}".format(old_db))
        with sqlite3.connect("file:{}?mode=ro".format(old_db), uri=True) as conn:
            old_integrity = conn.execute("PRAGMA integrity_check").fetchone()[0]
        checks["old_sqlite_integrity_before"] = old_integrity == "ok"
        checks["old_config_still_v1_before_upgrade"] = (data_home / "config.toml").is_file() and not (data_home / "config" / ".version").exists()

        # 3) 新版只读 CLI 打开旧目录。
        for sub in (["doctor"], ["config"], ["sessions"]):
            commands_run.append("new djg {}".format(" ".join(sub)))
            p = run_cmd([new_bin] + sub, env=env, cwd=ws, timeout=90)
            if p.returncode != 0:
                raise RuntimeError("新版 djg {} 失败：{}".format(" ".join(sub), p.stderr[-1000:]))
        checks["new_cli_read_only_open_ok"] = True

        # 4) 新版二进制 --resume 续写旧会话（离线 mock 端点仍在运行）。
        commands_run.append("new djg run --resume")
        new_run = run_cmd(
            [new_bin, "run", "NEW_UPGRADE_TURN: continue legacy session on upgraded release", "--resume", sid,
             "--model", "upgrade-mock/mock-0257-model", "--mode", "auto", "--sandbox", "workspace-write", "--json",
             "--allow-history-transfer"],
            env=env, cwd=ws, timeout=120,
        )
        if new_run.returncode != 0:
            raise RuntimeError("新版 --resume 失败：\n{}\n{}".format(new_run.stderr[-1500:], new_run.stdout[-1500:]))
        jsonl_after_resume = session_jsonl.read_bytes()
        checks["old_jsonl_bytes_prefix_identical_after_resume"] = jsonl_after_resume.startswith(jsonl_before_upgrade)
        appended_chunk = jsonl_after_resume[len(jsonl_before_upgrade):]
        appended_lines = [l for l in appended_chunk.splitlines() if l.strip()]
        appended_valid = all(isinstance(json.loads(l), dict) for l in appended_lines)
        checks["appended_jsonl_lines_valid_json"] = appended_valid and len(appended_lines) >= 2
        if not (checks["old_jsonl_bytes_prefix_identical_after_resume"] and checks["appended_jsonl_lines_valid_json"]):
            raise RuntimeError("续写后 JSONL 前缀或追加行校验未通过")

        # 5) 新版迁移配置 + 调度恢复 + SQLite 检查（upgrade_migrate 示例）。
        commands_run.append("cargo run -p djg-plugins --example upgrade_migrate (prebuilt binary)")
        mproc = run_cmd([helper_bin, "--dir", str(data_home)], env=env, cwd=ws, timeout=120)
        if mproc.returncode != 0:
            raise RuntimeError("upgrade_migrate 示例失败：{}".format(mproc.stderr[-1500:]))
        mjson = parse_last_json_line(mproc.stdout, "UPGRADE_MIGRATE_JSON=")
        if mjson is None:
            raise RuntimeError("upgrade_migrate 未输出结果 JSON：{}".format(mproc.stdout[-1000:]))

        version_file = data_home / "config" / ".version"
        checks["config_version_written"] = version_file.is_file() and version_file.read_text(encoding="utf-8") == "1\n"
        checks["five_shards_created"] = all((data_home / "config" / s).is_file() for s in SHARDS)
        bak_path = data_home / "config.toml.v1.bak"
        checks["config_toml_v1_bak_verbatim"] = bak_path.is_file() and bak_path.read_bytes() == config_bytes
        checks["old_config_toml_renamed_away"] = not (data_home / "config.toml").exists()
        checks["post_migration_update_written"] = mjson.get("sidebar_width") == 321
        checks["custom_config_values_preserved"] = (
            mjson["max_steps"] == 37
            and mjson["custom_instructions"] == CUSTOM_INSTRUCTIONS
            and mjson["checkpoint_days"] == 23
            and mjson["archived_days"] == 45
            and mjson["default_provider"] == "upgrade-mock"
        )
        checks["custom_meta_session_id_preserved"] = json.loads(meta_path.read_text(encoding="utf-8"))["id"] == meta_before["id"]

        tasks_by_id = {t["id"]: t for t in mjson["tasks"]}
        tw = tasks_by_id.get("old-task-weekly") or {}
        th = tasks_by_id.get("old-task-highpriv") or {}
        checks["scheduler_running_marked_interrupted"] = (
            mjson["scheduler_error"] is None
            and tw.get("last_run_status") == "interrupted"
            and tw.get("last_run_finished_at") is not None
            and tw.get("prompt") == "汇总工作区周报并保留原始字段"
        )
        checks["high_priv_unreviewed_disabled_fields_kept"] = (
            th.get("enabled") is False
            and th.get("next_run") is None
            and th.get("prompt") == "旧版自动执行命令任务"
            and th.get("permission_mode") == "auto"
        )

        with sqlite3.connect("file:{}?mode=ro".format(old_db), uri=True) as conn:
            new_integrity = conn.execute("PRAGMA integrity_check").fetchone()[0]
        checks["workbench_sqlite_integrity_ok"] = new_integrity == "ok" and mjson["sqlite_integrity_check"] == "ok"

        # 迁移后再跑 doctor/config 验证分片配置正常加载。
        doc_new = run_cmd([new_bin, "doctor"], env=env, cwd=ws, timeout=60)
        doc_new_json = json.loads(doc_new.stdout.strip().splitlines()[-1])
        cfg_new = run_cmd([new_bin, "config"], env=env, cwd=ws, timeout=60)
        checks["doctor_after_migration_ok"] = (
            doc_new.returncode == 0 and doc_new_json.get("config_ok") is True and doc_new_json.get("config_migrated") is True and cfg_new.returncode == 0
        )

        report = {
            "schema_version": 1,
            "passed": all(checks.values()),
            "old_version_output": old_version_out,
            "old_provenance": dict((k, v) for k, v in provenance.items() if k != "path_recorded_only_in_temp"),
            "tag_commit": old_commit,
            "commands_run": commands_run,
            "checks": checks,
            "session_id": sid,
            "old_jsonl_bytes": len(jsonl_before_upgrade),
            "old_jsonl_lines": len(old_lines),
            "appended_jsonl_lines": len(appended_lines),
            "mock_requests_served": mock.request_count,
            "doctor_before_migration": doctor_old_json,
            "doctor_after_migration": doc_new_json,
            "scheduler_summary": {"tasks": mjson["tasks"], "scheduler_error": mjson["scheduler_error"]},
            "note": "全程使用临时 HOME / DAJIEGUO_HOME 与本地 mock OpenAI 端点；定时任务清单取自真实 v0.25.7 生成并入库的夹具 schedules.json",
        }
        if not report["passed"]:
            failed = [k for k, v in checks.items() if not v]
            raise RuntimeError("升级演练存在未通过断言：{}".format(failed))

        if args.output:
            out = pathlib.Path(args.output)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        print("UPGRADE_SMOKE_OK version={} checks={}/{} old_jsonl_bytes={} appended_lines={} sqlite=ok".format(
            old_version_out, sum(1 for v in checks.values() if v), len(checks), len(jsonl_before_upgrade), len(appended_lines)
        ))
        print(json.dumps({"passed": report["passed"], "checks": checks, "tag_commit": old_commit}, ensure_ascii=False))
        return 0
    except Exception as exc:
        print("UPGRADE_SMOKE_FAILED: {}".format(exc), file=sys.stderr)
        if args.output:
            out = pathlib.Path(args.output)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(json.dumps({"passed": False, "error": str(exc), "checks": checks}, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        return 1
    finally:
        if mock is not None:
            mock.stop()
        if temp_worktree is not None:
            run_cmd(["git", "-C", str(ROOT), "worktree", "remove", "--force", str(temp_worktree)], env=os.environ.copy(), cwd=ROOT, timeout=120)
        if old_target_to_clean is not None and pathlib.Path(old_target_to_clean).exists():
            shutil.rmtree(str(old_target_to_clean), ignore_errors=True)
        if not args.keep_temp:
            shutil.rmtree(str(work_root), ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
