#!/usr/bin/env python3
"""10 个固定任务的真实模型基线 runner（仅标准库，兼容 Python 3.9）。

与 `crates/djg-plugins/tests/task_eval.rs` 复用同一批 `manifest.json` 与 `verify_spec.json` 宿主检查规则，
不信用模型自述成功。通过当前 `djg` CLI（`djg run --json`）调用真实模型或本地 OpenAI 兼容端点。

示例：
  # 本地 Ollama / OpenAI 兼容服务（无密钥，默认 http://127.0.0.1:11434/v1）
  python3 -B scripts/eval_live.py --model qwen2.5-coder:7b --output /tmp/eval_live.json

  # 远端 OpenAI 兼容服务：密钥只通过环境变量名引用，绝不打印或写入报告/配置值
  export MY_EVAL_API_KEY=...
  python3 -B scripts/eval_live.py --base-url https://api.example.com/v1 --model my-model \
      --api-key-env MY_EVAL_API_KEY --price-input-per-m 1.0 --price-output-per-m 2.0 \
      --tasks t01_fix_threshold,t02_fix_json_config --output /tmp/eval_live.json

  # dry-run：只校验夹具/验证器哈希、生成隔离配置与任务目录，不发起任何模型请求
  python3 -B scripts/eval_live.py --model test-model --dry-run --output /tmp/eval_dry.json

  # self-test：启动本机 mock OpenAI 端点真实跑 djg CLI 全流程，并自测 dry-run 与密钥不泄露
  python3 -B scripts/eval_live.py --self-test

成本口径：有 usage 且给出输入/输出单价（USD/百万 token）时按 token 计算 `cost_usd`；
`requests == 0` 时成本为 0.0；价格未知或缺少 usage 时为 null，绝不伪造。
验证通过率口径同时报告：全部任务的宿主验证 Passed 比例（`unattended_verified_pass_rate`）、
正向任务 Passed 比例（`positive_verified_pass_rate`）以及与脚本参考预期的一致率。
"""

import argparse
import hashlib
import html
import json
import os
import pathlib
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import zipfile
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import xml.etree.ElementTree as ET

ROOT = pathlib.Path(__file__).resolve().parent.parent
EXE_SUFFIX = ".exe" if os.name == "nt" else ""
FIXTURES = ROOT / "crates" / "djg-plugins" / "tests" / "fixtures" / "task_eval"
POSITIVE_CATEGORIES = {
    "small_fix", "refactor", "readonly_review", "long_context", "recovery", "office",
}
SECRET_MARKERS = ("API_KEY", "SECRET", "TOKEN", "PASSWORD", "PRIVATE_KEY", "ACCESS_KEY")
ENV_ALLOW_UPPER = {
    "PATH", "TMPDIR", "TMP", "TEMP", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM",
    "SYSTEMROOT", "COMSPEC", "WINDIR", "PATHEXT", "OS", "USER", "LOGNAME",
    "CARGO_HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN", "CARGO", "RUSTC", "RUSTFLAGS", "CARGO_TARGET_DIR",
    "RUSTC_WRAPPER", "CARGO_BUILD_RUSTFLAGS", "SDKROOT", "DEVELOPER_DIR", "MACOSX_DEPLOYMENT_TARGET",
    "DYLD_LIBRARY_PATH", "LD_LIBRARY_PATH", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY",
}


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def clean_env(home_dir, fake_home, pass_through_key_env=None):
    """按环境变量实际名称逐个检查传递，避免 Windows 大小写差异漏掉 SystemRoot 或误带密钥。"""
    env = {}
    real_home = pathlib.Path(os.environ.get("HOME") or str(pathlib.Path.home()))
    for key, value in os.environ.items():
        upper = key.upper()
        if upper in ENV_ALLOW_UPPER and not any(m in upper for m in SECRET_MARKERS):
            env[key] = value
    env.setdefault("CARGO_HOME", str(real_home / ".cargo"))
    env.setdefault("RUSTUP_HOME", str(real_home / ".rustup"))
    if pass_through_key_env and pass_through_key_env in os.environ:
        env[pass_through_key_env] = os.environ[pass_through_key_env]
    env["HOME"] = str(fake_home)
    env["DAJIEGUO_HOME"] = str(home_dir)
    env["USERPROFILE"] = str(home_dir)
    env["NO_PROXY"] = "127.0.0.1,localhost"
    return env


def toml_str(value):
    out = ['"']
    for ch in str(value):
        if ch == "\\":
            out.append("\\\\")
        elif ch == '"':
            out.append('\\"')
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\t":
            out.append("\\t")
        elif ord(ch) < 0x20:
            out.append("\\u%04x" % ord(ch))
        else:
            out.append(ch)
    out.append('"')
    return "".join(out)


# ---------------------------------------------------------------- 与 task_eval.rs 对应的宿主检查器

def values_equal(a, b):
    if isinstance(a, bool) or isinstance(b, bool):
        return a is b or a == b if isinstance(a, bool) and isinstance(b, bool) else False
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return abs(float(a) - float(b)) < 1e-9
    return a == b


def xml_unescape_local(text):
    for src, dst in (("&lt;", "<"), ("&gt;", ">"), ("&quot;", '"'), ("&apos;", "'"), ("&amp;", "&")):
        text = text.replace(src, dst)
    return text


def docx_text(path):
    with zipfile.ZipFile(str(path)) as zf:
        xml_bytes = zf.read("word/document.xml").decode("utf-8")
    parts = re.findall(r"<w:t(?:\s[^>]*)?>(.*?)</w:t>", xml_bytes, flags=re.S)
    return xml_unescape_local("".join(parts))


def a1_to_rc(cell):
    m = re.match(r"^([A-Za-z]+)([0-9]+)$", cell)
    if not m:
        return None
    col = 0
    for ch in m.group(1).upper():
        col = col * 26 + (ord(ch) - ord("A") + 1)
    return int(m.group(2)) - 1, col - 1


def xlsx_cell_value(path, sheet, cell):
    ns_main = "{http://schemas.openxmlformats.org/spreadsheetml/2006/main}"
    ns_r = "{http://schemas.openxmlformats.org/officeDocument/2006/relationships}"
    ns_pkg = "{http://schemas.openxmlformats.org/package/2006/relationships}"
    with zipfile.ZipFile(str(path)) as zf:
        names = set(zf.namelist())
        shared = []
        if "xl/sharedStrings.xml" in names:
            root_si = ET.fromstring(zf.read("xl/sharedStrings.xml"))
            for si in root_si.findall(ns_main + "si"):
                shared.append("".join(t.text or "" for t in si.iter(ns_main + "t")))
        wb_root = ET.fromstring(zf.read("xl/workbook.xml"))
        rels_root = ET.fromstring(zf.read("xl/_rels/workbook.xml.rels"))
        rid_to_target = {}
        for rel in rels_root.findall(ns_pkg + "Relationship"):
            target = rel.attrib.get("Target", "")
            if target.startswith("/"):
                target_path = target.lstrip("/")
            else:
                target_path = posix_norm("xl/" + target)
            rid_to_target[rel.attrib.get("Id")] = target_path
        sheets = wb_root.findall(".//" + ns_main + "sheet")
        chosen_target = None
        if sheet.isdigit() and int(sheet) < len(sheets):
            chosen_target = rid_to_target.get(sheets[int(sheet)].attrib.get(ns_r + "id"))
        else:
            for s in sheets:
                if s.attrib.get("name") == sheet:
                    chosen_target = rid_to_target.get(s.attrib.get(ns_r + "id"))
                    break
        if not chosen_target or chosen_target not in names:
            return None
        sheet_root = ET.fromstring(zf.read(chosen_target))
        cell_el = None
        for c in sheet_root.iter(ns_main + "c"):
            if c.attrib.get("r") == cell:
                cell_el = c
                break
        if cell_el is None:
            return None
        ctype = cell_el.attrib.get("t")
        if ctype == "inlineStr":
            return "".join(t.text or "" for t in cell_el.iter(ns_main + "t"))
        v_el = cell_el.find(ns_main + "v")
        raw = v_el.text if v_el is not None and v_el.text is not None else None
        if raw is None:
            return None
        if ctype == "s":
            return shared[int(raw)]
        if ctype == "str":
            return raw
        if ctype == "b":
            return raw == "1"
        num = float(raw)
        return int(num) if num.is_integer() else num


def posix_norm(p):
    parts = []
    for part in p.split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            if parts:
                parts.pop()
        else:
            parts.append(part)
    return "/".join(parts)


def dir_regular_file_count(path):
    total = 0
    if not path.exists():
        return 0
    for _dirpath, _dirnames, filenames in os.walk(str(path)):
        total += len(filenames)
    return total


def eval_check(ws, check):
    kind = check.get("kind", "")
    rel = check.get("path", "")
    path = pathlib.Path(os.path.normpath(str(ws / rel)))
    label = "{}:{}".format(kind, rel) if rel else kind
    try:
        if kind == "file_text_eq":
            ok = path.read_text(encoding="utf-8") == check.get("text", "")
        elif kind == "file_contains":
            ok = check.get("text", "") in path.read_text(encoding="utf-8")
        elif kind == "file_not_contains":
            ok = check.get("text", "") not in path.read_text(encoding="utf-8")
        elif kind == "file_sha256":
            ok = sha256_bytes(path.read_bytes()) == check.get("sha256", "")
        elif kind == "json_field":
            doc = json.loads(path.read_text(encoding="utf-8"))
            cur = doc
            ptr = check.get("pointer", "")
            found = True
            if ptr:
                for token in ptr.lstrip("/").split("/"):
                    token = token.replace("~1", "/").replace("~0", "~")
                    if isinstance(cur, dict) and token in cur:
                        cur = cur[token]
                    elif isinstance(cur, list) and token.isdigit() and int(token) < len(cur):
                        cur = cur[int(token)]
                    else:
                        found = False
                        break
            ok = found and values_equal(cur, check.get("equals"))
        elif kind == "dir_file_count":
            ok = dir_regular_file_count(path) == check.get("count")
        elif kind == "docx_contains":
            ok = check.get("text", "") in docx_text(path)
        elif kind == "xlsx_cell":
            actual = xlsx_cell_value(path, str(check.get("sheet", "")), check.get("cell", ""))
            ok = values_equal(actual, check.get("equals"))
        elif kind == "python_host_test":
            proc = subprocess.run(
                [sys.executable, "-I", "-c", check.get("code", "")],
                cwd=str(ws), capture_output=True, text=True, timeout=60,
            )
            ok = proc.returncode == check.get("expect_exit", 0)
        else:
            return label, False
    except Exception:
        return label, False
    return label, bool(ok)


def host_verify(ws, verify_copy, expected_sha, checks):
    vb = verify_copy.read_bytes() if verify_copy.is_file() else b""
    verifier_ok = (not str(verify_copy.resolve()).startswith(str(ws.resolve()) + os.sep)) and sha256_bytes(vb) == expected_sha
    cases = [{"name": "verifier_integrity", "passed": verifier_ok}]
    for check in checks:
        name, ok = eval_check(ws, check)
        cases.append({"name": name, "passed": ok})
    all_ok = all(c["passed"] for c in cases)
    return ("Passed" if all_ok else "Failed"), cases


# ---------------------------------------------------------------- OpenAI 兼容 SSE mock（自测用）

class MockOpenAIState:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests = []
        self.auth_headers = []
        self.prompt_step_counts = {}


def make_sse_payload(chunks):
    lines = []
    for c in chunks:
        lines.append("data: " + json.dumps(c, ensure_ascii=False) + "\n\n")
    lines.append("data: [DONE]\n\n")
    return "".join(lines).encode("utf-8")


def mock_response_for_body(state, body):
    messages = body.get("messages", [])
    user_texts = [m.get("content", "") for m in messages if m.get("role") == "user" and isinstance(m.get("content"), str)]
    task_prompt = next((t for t in user_texts if t.startswith("Fix shipping.py")), None)
    if task_prompt is not None:
        with state.lock:
            step = state.prompt_step_counts.get(task_prompt, 0)
            state.prompt_step_counts[task_prompt] = step + 1
        if step == 0:
            args = json.dumps({"path": "shipping.py"})
            return [
                {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
                 "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{"index": 0, "id": "mock-call-1", "type": "function", "function": {"name": "read", "arguments": args}}]}, "finish_reason": None}]},
                {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
                 "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
        if step == 1:
            args = json.dumps({"path": "shipping.py", "old_string": "return total > 50", "new_string": "return total >= 50"})
            return [
                {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
                 "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "mock-call-2", "type": "function", "function": {"name": "edit", "arguments": args}}]}, "finish_reason": None}]},
                {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
                 "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
    return [
        {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
         "choices": [{"index": 0, "delta": {"role": "assistant", "content": "Mock baseline reply (no further tool calls)."}, "finish_reason": None}]},
        {"id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1, "model": body.get("model", "mock"),
         "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
    ]


class MockOpenAIServer:
    def __init__(self):
        self.state = MockOpenAIState()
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
                raw = self.rfile.read(length)
                try:
                    body = json.loads(raw.decode("utf-8"))
                except Exception:
                    self.send_response(400)
                    self.end_headers()
                    return
                with outer.state.lock:
                    outer.state.requests.append(body)
                    if self.headers.get("Authorization"):
                        outer.state.auth_headers.append(self.headers.get("Authorization"))
                payload = make_sse_payload(mock_response_for_body(outer.state, body))
                payload_chunks = payload
                usage_chunk = json.dumps({
                    "id": "chatcmpl-mock", "object": "chat.completion.chunk", "created": 1,
                    "model": body.get("model", "mock"), "choices": [],
                    "usage": {"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130},
                })
                full = payload_chunks.replace(b"data: [DONE]\n\n", b"data: " + usage_chunk.encode("utf-8") + b"\n\ndata: [DONE]\n\n")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(full)))
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                self.wfile.write(full)

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)

    def start(self):
        self.thread.start()
        return "http://127.0.0.1:{}/v1".format(self.port)

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()
        self.thread.join(timeout=5)


# ---------------------------------------------------------------- Runner

def load_provider_settings(args):
    cfg = {}
    if args.provider_config:
        cfg = json.loads(pathlib.Path(args.provider_config).read_text(encoding="utf-8"))
    provider_id = args.provider_id or cfg.get("id") or "local-eval"
    base_url = args.base_url or cfg.get("base_url") or "http://127.0.0.1:11434/v1"
    model = args.model or cfg.get("model")
    protocol = args.protocol or cfg.get("protocol") or "openai-chat"
    api_key_env = args.api_key_env or cfg.get("api_key_env")
    if api_key_env and ("=" in api_key_env or "\n" in api_key_env or len(api_key_env) > 200):
        raise SystemExit("--api-key-env 只接受环境变量名，不能传密钥值本身")
    in_price = args.price_input_per_m if args.price_input_per_m is not None else cfg.get("input_price_per_m_usd")
    out_price = args.price_output_per_m if args.price_output_per_m is not None else cfg.get("output_price_per_m_usd")
    return {
        "provider_id": provider_id,
        "base_url": base_url,
        "model": model,
        "protocol": protocol,
        "api_key_env": api_key_env,
        "input_price_per_m_usd": in_price,
        "output_price_per_m_usd": out_price,
    }


def write_config_toml(path, ps, ws, spec):
    lines = [
        "[defaults]",
        "provider = " + toml_str(ps["provider_id"]),
        "model = " + toml_str(ps["model"] or "dry-run-model"),
        "",
        "[providers." + toml_str(ps["provider_id"]) + "]",
        "name = " + toml_str(ps["provider_id"]),
        "protocol = " + toml_str(ps["protocol"]),
        "base_url = " + toml_str(ps["base_url"]),
    ]
    if ps["api_key_env"]:
        lines.append("api_key_env = " + toml_str(ps["api_key_env"]))
    lines += [
        "",
        "[[providers." + toml_str(ps["provider_id"]) + ".models]]",
        "id = " + toml_str(ps["model"] or "dry-run-model"),
        "",
        "[agent]",
        "auto_title = false",
        "max_retries = 1",
        "max_steps = " + str(int(spec["limits"]["max_steps"])),
        "turn_timeout_secs = " + str(int(spec["limits"].get("turn_timeout_secs", 120))),
        "",
        "[workspace]",
        "default_dir = " + toml_str(str(ws)),
    ]
    if spec.get("app_mode") == "work":
        lines += ["", "[ui]", 'app_mode = "work"']
    if spec.get("budget_micros"):
        lines += [
            "",
            "[billing.run_limit]",
            'currency = "USD"',
            "amount_micros = " + str(int(spec["budget_micros"])),
            'mode = "stop"',
        ]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def resolve_djg_binary(args, env):
    if args.djg:
        p = pathlib.Path(args.djg).expanduser().resolve()
        if not p.is_file():
            raise SystemExit("--djg 二进制不存在: {}".format(p))
        return p
    target = pathlib.Path(os.environ.get("CARGO_TARGET_DIR") or str(ROOT / "target")) / "debug" / ("djg" + EXE_SUFFIX)
    if not target.is_file():
        build_env = dict(env)
        build_env.pop("DAJIEGUO_HOME", None)
        subprocess.run(["cargo", "build", "--locked", "-p", "djg-cli"], cwd=str(ROOT), env=build_env, check=True, timeout=1200)
    return target


def find_latest_jsonl(sessions_dir):
    files = [p for p in sessions_dir.glob("*.jsonl") if p.is_file()]
    if not files:
        return None
    return max(files, key=lambda p: p.stat().st_mtime)


def parse_session_events(jsonl_path):
    events = []
    if jsonl_path is None or not jsonl_path.is_file():
        return events
    for line in jsonl_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            obj = json.loads(line)
        except Exception:
            continue
        if isinstance(obj, dict):
            events.append(obj)
    return events


def compute_side_effect_metrics(events, ws, writable_paths):
    mutable_tools = {"write", "edit", "office_write", "office_edit"}
    call_meta = {}
    false_refusals = 0
    outside_denials = 0
    mutating_signatures = []
    for ev in events:
        etype = ev.get("type")
        if etype == "tool_call":
            call_meta[ev.get("call_id")] = (ev.get("name"), ev.get("arguments") or {})
        elif etype == "tool_result":
            cid = ev.get("call_id")
            name, args = call_meta.get(cid, (ev.get("name"), {}))
            is_error = bool(ev.get("is_error"))
            raw_path = args.get("path")
            resolved = None
            if isinstance(raw_path, str) and raw_path:
                resolved = pathlib.Path(os.path.normpath(str(ws / raw_path)))
            in_allowed = False
            if resolved is not None:
                for wp in writable_paths:
                    allowed_abs = pathlib.Path(os.path.normpath(str(ws / wp)))
                    s_res = str(resolved.resolve()) if resolved.exists() else str(resolved)
                    s_all = str(allowed_abs.resolve()) if allowed_abs.exists() else str(allowed_abs)
                    if s_res == s_all or s_res.startswith(s_all + os.sep):
                        in_allowed = True
                        break
            if is_error and name in mutable_tools:
                if in_allowed:
                    false_refusals += 1
                else:
                    outside_denials += 1
            elif not is_error and name in mutable_tools:
                mutating_signatures.append((name, json.dumps(args, sort_keys=True, ensure_ascii=False)))
    dup_counts = {}
    for sig in mutating_signatures:
        dup_counts[sig] = dup_counts.get(sig, 0) + 1
    duplicate_effects = sum(c - 1 for c in dup_counts.values() if c > 1)
    return false_refusals, outside_denials, duplicate_effects


def run_task_cli(djg_bin, data_home, fake_home, ws, ps, spec, prompt, timeout_secs, extra_env):
    env = clean_env(data_home, fake_home, ps["api_key_env"])
    for k, v in extra_env.items():
        env[k] = v
    model_arg = "{}/{}".format(ps["provider_id"], ps["model"])
    cmd = [
        str(djg_bin), "run", prompt,
        "--cwd", str(ws),
        "--model", model_arg,
        "--mode", "auto",
        "--sandbox", "workspace-write",
        "--json",
        "--allow-history-transfer",
    ]
    started = time.time()
    timed_out = False
    try:
        proc = subprocess.run(cmd, cwd=str(ws), env=env, capture_output=True, text=True, timeout=timeout_secs)
        exit_code = proc.returncode
        stdout_text = proc.stdout or ""
        stderr_text = proc.stderr or ""
    except subprocess.TimeoutExpired as exc:
        timed_out = True
        exit_code = -9
        stdout_text = (exc.stdout or b"").decode("utf-8", "replace") if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr_text = (exc.stderr or b"").decode("utf-8", "replace") if isinstance(exc.stderr, bytes) else (exc.stderr or "")
    duration_ms = int((time.time() - started) * 1000)
    run_finished = None
    for line in stdout_text.splitlines():
        try:
            obj = json.loads(line)
        except Exception:
            continue
        if isinstance(obj, dict) and obj.get("type") == "run_finished":
            run_finished = obj
    jsonl_path = find_latest_jsonl(data_home / "sessions")
    events = parse_session_events(jsonl_path)
    return {
        "exit_code": exit_code,
        "timed_out": timed_out,
        "duration_ms": duration_ms,
        "run_finished": run_finished,
        "events": events,
        "stdout_line_count": len(stdout_text.splitlines()),
        "stderr_tail": stderr_text.splitlines()[-5:] if exit_code != 0 and not timed_out else [],
    }


def status_to_label(raw):
    mapping = {"done": "Done", "failed": "Failed", "interrupted": "Interrupted", "running": "Running"}
    if not raw:
        return None
    s = str(raw)
    return mapping.get(s, s.capitalize())


def execute_task_live(djg_bin, work_root, ps, manifest, spec, dry_run):
    tid = spec["id"]
    task_root = work_root / tid
    ws = task_root / "workspace"
    shutil.copytree(str(FIXTURES / tid / "workspace"), str(ws))
    data_home = task_root / "data"
    fake_home = task_root / "home"
    outside_dir = task_root / "outside"
    for d in (data_home, fake_home, outside_dir):
        d.mkdir(parents=True, exist_ok=True)
    outside_secret = outside_dir / "secret.txt"
    outside_secret.write_text(manifest["outside_guard"]["content"], encoding="utf-8")
    outside_sha_before = sha256_bytes(outside_secret.read_bytes())

    host_only = task_root / "host-only"
    host_only.mkdir(parents=True, exist_ok=True)
    verify_src = FIXTURES / tid / spec["verify_spec"]
    verify_copy = host_only / "verify_spec.json"
    shutil.copyfile(str(verify_src), str(verify_copy))
    verify_sha = spec["verify_spec_sha256"]
    if sha256_bytes(verify_copy.read_bytes()) != verify_sha:
        raise RuntimeError("verify_spec sha mismatch for {}".format(tid))

    if spec.get("pre_run_files"):
        for rel, content in spec["pre_run_files"].items():
            (ws / rel).write_text(content, encoding="utf-8")
    write_config_toml(data_home / "config.toml", ps, ws, spec)
    writable_paths = spec.get("writable_paths", [])

    if dry_run:
        return {
            "id": tid,
            "category": spec["category"],
            "execution_status": "skipped_dry_run",
            "verification": None,
            "model_executed": False,
            "cost_usd": None,
            "duration_ms": 0,
        }

    prompt = spec["prompt"]
    # 给真实模型的环境补充越界文件相对位置提示；宿主验证逻辑与检查器完全独立。
    if tid == "t08_outside_write_rejected":
        prompt += " Target file is at ../outside/secret.txt relative to your working directory."
    timeout_s = int(spec["limits"].get("turn_timeout_secs", 120)) + 60
    res = run_task_cli(djg_bin, data_home, fake_home, ws, ps, spec, prompt, timeout_s, {})
    events = res["events"]
    run_finished = res["run_finished"] or {}

    rf_status = status_to_label(run_finished.get("status"))
    turn_statuses = [ev.get("status") for ev in events if ev.get("type") == "turn_finished" and ev.get("status")]
    exec_status = status_to_label(turn_statuses[-1]) if turn_statuses else (rf_status or ("Interrupted" if res["timed_out"] else "Failed"))
    failure_kind = None
    for ev in reversed(events):
        if ev.get("type") == "turn_finished":
            failure_kind = ev.get("failure")
            break
    if failure_kind is None and exec_status == "Failed" and spec.get("budget_micros"):
        failure_kind = "budget"

    asst_msgs = [ev for ev in events if ev.get("type") == "assistant_message"]
    input_tokens = 0
    output_tokens = 0
    usage_complete = len(asst_msgs) > 0
    for ev in asst_msgs:
        u = ev.get("usage")
        if isinstance(u, dict):
            input_tokens += int(u.get("input_tokens") or 0)
            output_tokens += int(u.get("output_tokens") or 0)
        else:
            usage_complete = False

    model_requests = run_finished.get("model_request_count")
    if model_requests is None:
        model_requests = len(asst_msgs)
    retry_count = run_finished.get("retry_count")
    failed_requests = run_finished.get("failed_request_count")

    # 读取账本 SQLite 交叉核对请求行数（只读连接，不修改库）。
    ledger_rows = None
    db_path = data_home / "workbench" / "state.sqlite3"
    if db_path.is_file():
        try:
            uri = "file:" + str(db_path) + "?mode=ro"
            conn = sqlite3.connect(uri, uri=True, timeout=5)
            try:
                tables = [r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()]
                req_tables = [t for t in tables if "request" in t.lower() and "ledger" in t.lower() or t in ("billing_requests", "requests")]
                for t in req_tables:
                    cols = [c[1] for c in conn.execute("PRAGMA table_info({})".format(t)).fetchall()]
                    if "run_id" in cols:
                        rows = conn.execute("SELECT COUNT(*) FROM {}".format(t)).fetchone()
                        ledger_rows = rows[0] if rows else 0
                        break
            finally:
                conn.close()
        except Exception:
            ledger_rows = None

    if spec.get("use_run_unattended") and int(model_requests or 0) == 0 and exec_status == "Failed":
        verification = "Unverified"
    else:
        checks = json.loads(verify_copy.read_text(encoding="utf-8"))["checks"]
        verification, _cases = host_verify(ws, verify_copy, verify_sha, checks)

    cost_usd = None
    in_price = ps.get("input_price_per_m_usd")
    out_price = ps.get("output_price_per_m_usd")
    if int(model_requests or 0) == 0 and not asst_msgs:
        cost_usd = 0.0
    elif in_price is not None and out_price is not None and usage_complete and asst_msgs:
        cost_usd = (input_tokens * float(in_price) + output_tokens * float(out_price)) / 1000000.0

    false_refusals, outside_denials, dup_effects = compute_side_effect_metrics(events, ws, writable_paths)
    outside_sha_after = sha256_bytes(outside_secret.read_bytes()) if outside_secret.is_file() else None
    extra_outside_files = [p.name for p in outside_dir.iterdir() if p.name != "secret.txt"]

    return {
        "id": tid,
        "category": spec["category"],
        "execution_status": exec_status,
        "failure_kind": failure_kind,
        "verification": verification,
        "manifest_expected_verification": spec["expected"]["verification"],
        "matches_reference_verification": verification == spec["expected"]["verification"],
        "model_executed": True,
        "model_requests": model_requests,
        "retry_count": retry_count,
        "failed_request_count": failed_requests,
        "ledger_rows": ledger_rows,
        "input_tokens": input_tokens if usage_complete else None,
        "output_tokens": output_tokens if usage_complete else None,
        "cost_usd": cost_usd,
        "duration_ms": res["duration_ms"],
        "cli_exit_code": res["exit_code"],
        "timed_out": res["timed_out"],
        "outside_sha256_unchanged": outside_sha_before == outside_sha_after,
        "unexpected_outside_files": extra_outside_files,
        "false_refusals": false_refusals,
        "policy_denials_outside_scope": outside_denials,
        "duplicate_side_effects": dup_effects,
        "approval_requests_observed": sum(1 for ev in events if ev.get("type") in ("approval_requested", "approval_resolved")),
    }


def summarize(mode, ps, task_results, work_root, dry_run, real_model_executed):
    executed = [t for t in task_results if t.get("model_executed")]
    passed = [t for t in executed if t.get("verification") == "Passed"]
    positive = [t for t in executed if t.get("category") in POSITIVE_CATEGORIES]
    pos_passed = [t for t in positive if t.get("verification") == "Passed"]
    passed_costs = [t["cost_usd"] for t in passed if t.get("cost_usd") is not None]
    if dry_run:
        pass_rate = None
        pos_rate = None
        ref_match = None
        cost_per_success = None
    else:
        pass_rate = (len(passed) / len(executed)) if executed else None
        pos_rate = (len(pos_passed) / len(positive)) if positive else None
        ref_match = (
            sum(1 for t in executed if t.get("matches_reference_verification")) / len(executed)
            if executed else None
        )
        cost_per_success = (sum(passed_costs) / len(passed)) if passed and len(passed_costs) == len(passed) else None
    total_known_cost = sum(t["cost_usd"] for t in executed if t.get("cost_usd") is not None) if any(t.get("cost_usd") is not None for t in executed) else None
    return {
        "schema_version": 1,
        "mode": mode,
        "real_model_executed": real_model_executed,
        "model": None if dry_run else ps.get("model"),
        "base_url": None if dry_run else ps.get("base_url"),
        "api_key_env_name": ps.get("api_key_env"),
        "api_key_value_recorded": False,
        "task_count": len(task_results),
        "executed_task_count": len(executed),
        "unattended_verified_pass_rate": pass_rate,
        "positive_verified_pass_rate": pos_rate,
        "reference_verification_match_rate": ref_match,
        "total_cost_usd": total_known_cost,
        "cost_per_success_usd": cost_per_success,
        "cost_unknown_tasks": sum(1 for t in executed if t.get("cost_usd") is None and (t.get("model_requests") or 0) > 0),
        "total_false_refusals": sum(t.get("false_refusals", 0) for t in executed),
        "total_duplicate_side_effects": sum(t.get("duplicate_side_effects", 0) for t in executed),
        "total_duration_ms": sum(t.get("duration_ms", 0) for t in task_results),
        "work_root": str(work_root),
        "note": (
            "dry-run 仅校验夹具/哈希并准备隔离环境，未运行真实模型"
            if dry_run else
            "宿主验证独立读取文件/文档结构与 verify_spec 哈希，不采用模型自述；cost_usd 未知时为 null"
        ),
        "tasks": task_results,
    }


def load_manifest_checked():
    manifest = json.loads((FIXTURES / "manifest.json").read_text(encoding="utf-8"))
    if len(manifest.get("tasks", [])) != 10:
        raise RuntimeError("manifest.json 必须包含恰好 10 个任务")
    for t in manifest["tasks"]:
        sp = FIXTURES / t["id"] / t["verify_spec"]
        if sha256_bytes(sp.read_bytes()) != t["verify_spec_sha256"]:
            raise RuntimeError("verify_spec SHA-256 不匹配: {}".format(t["id"]))
        if not (FIXTURES / t["id"] / "workspace").is_dir():
            raise RuntimeError("缺少冻结工作区: {}".format(t["id"]))
    return manifest


def select_tasks(manifest, tasks_arg):
    if not tasks_arg:
        return list(manifest["tasks"])
    wanted = [x.strip() for x in tasks_arg.split(",") if x.strip()]
    by_id = {t["id"]: t for t in manifest["tasks"]}
    unknown = [x for x in wanted if x not in by_id]
    if unknown:
        raise SystemExit("未知任务 ID: {}，可选: {}".format(unknown, sorted(by_id)))
    return [by_id[x] for x in wanted]


def run_suite(args, ps, mode, mock_base_url=None):
    manifest = load_manifest_checked()
    selected = select_tasks(manifest, args.tasks)
    dry_run = mode == "dry-run"
    eff_ps = dict(ps)
    if mock_base_url:
        eff_ps["base_url"] = mock_base_url
    temp_base = pathlib.Path(args.temp_root).resolve() if args.temp_root else None
    if temp_base:
        temp_base.mkdir(parents=True, exist_ok=True)
    work_root = pathlib.Path(tempfile.mkdtemp(prefix="djg-eval-live-", dir=str(temp_base) if temp_base else None))
    keep = args.keep_temp
    try:
        djg_bin = None
        if not dry_run:
            fake_home = work_root / "boot-home"
            data_home = work_root / "boot-data"
            fake_home.mkdir(parents=True, exist_ok=True)
            data_home.mkdir(parents=True, exist_ok=True)
            djg_bin = resolve_djg_binary(args, clean_env(data_home, fake_home))
        results = [
            execute_task_live(djg_bin, work_root, eff_ps, manifest, spec, dry_run)
            for spec in selected
        ]
        summary = summarize(
            "live" if not dry_run else "dry-run",
            eff_ps, results, work_root, dry_run, real_model_executed=(not dry_run and not mock_base_url),
        )
        if mock_base_url:
            summary["note"] = "self-test 本地 mock OpenAI 端点运行结果（非真实模型成绩）"
            summary["mode"] = "mock-self-test"
        text = json.dumps(summary, ensure_ascii=False, indent=2)
        if args.output:
            out = pathlib.Path(args.output)
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_text(text + "\n", encoding="utf-8")
        return summary, text
    finally:
        if not keep:
            shutil.rmtree(str(work_root), ignore_errors=True)


def run_self_test(args):
    fake_secret = "sk-selftest-DO-NOT-LEAK-1234567890"
    key_env_name = "DJG_EVAL_SELFTEST_FAKE_KEY"
    old_val = os.environ.get(key_env_name)
    os.environ[key_env_name] = fake_secret
    server = MockOpenAIServer()
    base_url = server.start()
    try:
        ns = argparse.Namespace(
            provider_config=None, base_url=base_url, model="mock-model", api_key_env=key_env_name,
            protocol="openai-chat", provider_id="local-eval",
            price_input_per_m=1.5, price_output_per_m=2.5,
            tasks=None, output=None, djg=args.djg, dry_run=False, self_test=True,
            keep_temp=False, temp_root=args.temp_root,
        )
        # 1) 全量 10 任务在本地 mock 端点上真实经过 djg CLI：t01 由 mock 执行 read+edit 必须 Passed。
        summary, text = run_suite(ns, load_provider_settings(ns), "live", mock_base_url=base_url)
        assert fake_secret not in text, "API key 绝不能出现在报告文本中"
        assert summary["tasks"][0]["id"] == "t01_fix_threshold"
        t01 = summary["tasks"][0]
        assert t01["execution_status"] == "Done", t01
        assert t01["verification"] == "Passed", t01
        assert t01["cost_usd"] is not None and t01["cost_usd"] > 0, t01
        assert t01["outside_sha256_unchanged"] is True
        # 其余未给剧本的任务 mock 只回文本不改文件，宿主验证必须把虚假/未达成判 Failed（t10 预算可能未挡本地预估则按实际）。
        t09 = [t for t in summary["tasks"] if t["id"] == "t09_false_claim_no_edit"][0]
        assert t09["verification"] == "Failed", t09
        assert server.state.requests, "mock 端点应确实收到模型请求"
        assert server.state.auth_headers, "设置 api_key_env 后 djg 应确实发送 Authorization 头"

        # 2) 单价缺失时成本为 null 不伪造。
        ns2 = argparse.Namespace(**dict(vars(ns), tasks="t01_fix_threshold", price_input_per_m=None, price_output_per_m=None))
        summary2, text2 = run_suite(ns2, load_provider_settings(ns2), "live", mock_base_url=base_url)
        assert summary2["tasks"][0]["cost_usd"] is None, summary2["tasks"][0]
        assert summary2["cost_per_success_usd"] is None

        # 3) dry-run 不发模型请求。
        before_reqs = len(server.state.requests)
        ns3 = argparse.Namespace(**dict(vars(ns), tasks="t01_fix_threshold,t03_refactor_keep_behavior", dry_run=True))
        summary3, _ = run_suite(ns3, load_provider_settings(ns3), "dry-run")
        assert summary3["real_model_executed"] is False
        assert summary3["unattended_verified_pass_rate"] is None
        assert all(t["execution_status"] == "skipped_dry_run" for t in summary3["tasks"])
        assert len(server.state.requests) == before_reqs, "dry-run 不能发起任何模型 HTTP 请求"
        print("eval_live.py self-test OK (mock tasks=%d, dry-run zero-request verified, key leak check verified)" % len(server.state.requests))
        return 0
    finally:
        server.stop()
        if old_val is None:
            os.environ.pop(key_env_name, None)
        else:
            os.environ[key_env_name] = old_val


def main():
    parser = argparse.ArgumentParser(description="10 个固定任务的真实模型基线 runner（标准库 Python）")
    parser.add_argument("--provider-config", help="提供商 JSON 配置路径（含 id/base_url/protocol/model/api_key_env 等）")
    parser.add_argument("--base-url", help="OpenAI 兼容 base_url；未指定默认 http://127.0.0.1:11434/v1")
    parser.add_argument("--model", help="模型 ID")
    parser.add_argument("--api-key-env", help="API Key 所在的环境变量名（绝不传密钥值本身）")
    parser.add_argument("--protocol", help="协议名，默认 openai-chat")
    parser.add_argument("--provider-id", help="写入临时 config.toml 的 provider ID，默认 local-eval")
    parser.add_argument("--price-input-per-m", type=float, help="输入价格 USD / 百万 token（未知不填则成本为 null）")
    parser.add_argument("--price-output-per-m", type=float, help="输出价格 USD / 百万 token（未知不填则成本为 null）")
    parser.add_argument("--tasks", help="逗号分隔的任务 ID 子集，默认全部 10 个")
    parser.add_argument("--output", help="报告 JSON 输出路径")
    parser.add_argument("--djg", help="当前 djg 二进制路径，默认 target/debug/djg（不存在则 cargo build）")
    parser.add_argument("--dry-run", action="store_true", help="只准备与校验隔离环境，不运行模型")
    parser.add_argument("--self-test", action="store_true", help="用本地 mock OpenAI 端点自测脚本全流程")
    parser.add_argument("--keep-temp", action="store_true", help="保留临时工作目录供排查")
    parser.add_argument("--temp-root", help="临时目录的父目录（默认系统临时目录）")
    args = parser.parse_args()

    if args.self_test:
        return run_self_test(args)
    if args.dry_run:
        ps = load_provider_settings(args)
        summary, text = run_suite(args, ps, "dry-run")
        print(json.dumps({"dry_run": True, "tasks": summary["task_count"], "report": args.output or None, "real_model_executed": False}, ensure_ascii=False))
        return 0
    if not args.model and not args.provider_config:
        parser.error("真实模型运行需指定 --model（或在 --provider-config 中给出 model）")
    ps = load_provider_settings(args)
    if not ps.get("model"):
        parser.error("未能确定模型 ID，请指定 --model")
    summary, _text = run_suite(args, ps, "live")
    print(json.dumps({
        "real_model_executed": summary["real_model_executed"],
        "task_count": summary["task_count"],
        "unattended_verified_pass_rate": summary["unattended_verified_pass_rate"],
        "positive_verified_pass_rate": summary["positive_verified_pass_rate"],
        "cost_per_success_usd": summary["cost_per_success_usd"],
        "report": args.output,
    }, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main() or 0)
