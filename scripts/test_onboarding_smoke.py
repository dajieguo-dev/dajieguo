#!/usr/bin/env python3
"""`scripts/onboarding_smoke.py` 自测：白名单环境、记录模板、mock SSE/非流式协议、失败分支与连跑两次端到端验收。

运行：python3 -B scripts/test_onboarding_smoke.py
可选环境变量：DJG 指定被测 djg 路径；DJG_TEST_DMG 指定额外做 --dmg 端到端测试的镜像路径。
"""

import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
from unittest import mock

sys.dont_write_bytecode = True
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import onboarding_smoke as smoke  # noqa: E402

ROOT = pathlib.Path(__file__).resolve().parent.parent


def resolve_test_djg():
    configured = os.environ.get("DJG")
    if configured:
        return pathlib.Path(configured).resolve()
    candidates = [
        smoke.target_dir() / "debug" / f"djg{smoke.EXE_SUFFIX}",
        ROOT / "target" / "debug" / f"djg{smoke.EXE_SUFFIX}",
    ]
    try:
        common = subprocess.run(
            ["git", "rev-parse", "--git-common-dir"], cwd=str(ROOT), capture_output=True, text=True, timeout=10
        )
        if common.returncode == 0:
            git_dir = pathlib.Path(common.stdout.strip())
            if not git_dir.is_absolute():
                git_dir = (ROOT / git_dir).resolve()
            candidates.append(git_dir.parent / "target" / "debug" / f"djg{smoke.EXE_SUFFIX}")
    except OSError:
        pass
    candidates.append(pathlib.Path("/Users/wzy/Documents/github/dajieguo-dev/dajieguo/target/debug/djg"))
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise unittest.SkipTest(f"找不到可借用的 djg 二进制（试过 {candidates}），请先编译 djg-cli")


def parse_summary(stdout):
    start_marker = "=== ONBOARDING SMOKE JSON SUMMARY ===\n"
    end_marker = "=== END ONBOARDING SMOKE JSON SUMMARY ==="
    start = stdout.rfind(start_marker)
    end = stdout.rfind(end_marker)
    if start < 0 or end < 0 or end <= start:
        raise AssertionError(f"stdout 里找不到结构化 JSON 摘要标记：\n{stdout[-2000:]}")
    return json.loads(stdout[start + len(start_marker):end].strip())


def can_bind_immediately(port):
    # 先看端口上没有残留监听进程（连接立即被拒绝），再按 HTTPServer 默认的 SO_REUSEADDR 方式确认可重新绑定。
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.settimeout(1)
        if probe.connect_ex(("127.0.0.1", port)) == 0:
            return False
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind(("127.0.0.1", port))
            return True
        except OSError:
            return False


class OnboardingSmokeUnitTest(unittest.TestCase):
    def test_clean_env_whitelist_isolation(self):
        with tempfile.TemporaryDirectory(prefix="djg-test-env-") as tmp:
            tmp = pathlib.Path(tmp)
            fake_env = {"PATH": "/usr/bin:/bin", "SystemRoot": "C:\\Windows", "API_KEY_SECRET": "must-not-leak"}
            with mock.patch.dict(os.environ, fake_env, clear=False):
                env = smoke.clean_env(tmp / "home", tmp / "fake-home")
            self.assertEqual(env["HOME"], str(tmp / "fake-home"))
            self.assertEqual(env["USERPROFILE"], str(tmp / "fake-home"))
            self.assertEqual(env["DAJIEGUO_HOME"], str(tmp / "home"))
            self.assertEqual(env.get("PATH"), "/usr/bin:/bin")
            self.assertNotIn("API_KEY_SECRET", env)
            self.assertFalse(any(marker in key.upper() for key in env for marker in smoke.SECRET_ENV_MARKERS))
            for key in ("SystemRoot", "SYSTEMROOT", "ComSpec", "PATHEXT"):
                self.assertIn(key, smoke.ENV_WHITELIST)

    def test_checklist_template_fields_and_cli(self):
        required = [
            "人工实测记录模板", "至少 3 位", "不代表", "操作系统", "芯片", "安装包版本与来源",
            "安装耗时", "首次启动是否顺利", "连接模型耗时与卡点", "无需帮助完成跑小任务",
            "查看差异", "正确理解差异", "完成还原", "恢复原样", "首次上手总耗时",
            "原话反馈", "双份安装", "权限卡点", "跟进 issue",
        ]
        with tempfile.TemporaryDirectory(prefix="djg-checklist-test-") as tmp:
            out_path = pathlib.Path(tmp) / "nested" / "checklist.md"
            written = smoke.write_checklist(out_path)
            self.assertEqual(written, out_path.resolve())
            content = out_path.read_text(encoding="utf-8")
            for field in required:
                self.assertIn(field, content)
            for i in (1, 2, 3):
                self.assertIn(f"受试者 {i} 记录表", content)

            cli_out = pathlib.Path(tmp) / "cli-checklist.md"
            proc = subprocess.run(
                [sys.executable, "-B", str(ROOT / "scripts" / "onboarding_smoke.py"), "--write-checklist", str(cli_out)],
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("不代表真人实测已完成", proc.stdout)
            self.assertTrue(cli_out.is_file())

    def test_mock_server_sse_nonstream_and_auth(self):
        with smoke.running_mock_server() as (server, port):
            url = f"http://127.0.0.1:{port}/v1/chat/completions"

            def post(payload, key=smoke.FAKE_KEY):
                req = urllib.request.Request(
                    url, data=json.dumps(payload).encode("utf-8"), method="POST",
                    headers={"Content-Type": "application/json", "Authorization": f"Bearer {key}"},
                )
                return urllib.request.urlopen(req, timeout=10)

            # 非流式：第一次回复 read 工具调用
            with post({"model": smoke.MODEL_ID, "stream": False, "messages": [{"role": "user", "content": "改文件"}]}) as resp:
                data = json.loads(resp.read().decode("utf-8"))
            self.assertEqual(data["object"], "chat.completion")
            call = data["choices"][0]["message"]["tool_calls"][0]
            self.assertEqual(call["function"]["name"], "read")
            self.assertEqual(json.loads(call["function"]["arguments"]), {"path": smoke.SAMPLE_FILE})

            # SSE：模拟模型工具列表里带回 read 与 edit 结果，验证 SSE 帧格式与 [DONE] 结尾
            tool_messages = [
                {"role": "user", "content": "改文件"},
                {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "read", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "c1", "content": "Hello, worl!\n"},
            ]
            with post({"model": smoke.MODEL_ID, "stream": True, "messages": tool_messages}) as resp:
                self.assertIn("text/event-stream", resp.headers.get("Content-Type", ""))
                raw_sse = resp.read().decode("utf-8")
            data_lines = [line[len("data: "):] for line in raw_sse.splitlines() if line.startswith("data: ")]
            self.assertEqual(data_lines[-1], "[DONE]")
            chunks = [json.loads(d) for d in data_lines[:-1]]
            args_joined = "".join(
                (tc.get("function") or {}).get("arguments", "")
                for ch in chunks for c in ch.get("choices", [])
                for tc in (c.get("delta", {}).get("tool_calls") or [])
            )
            self.assertEqual(json.loads(args_joined), {
                "path": smoke.SAMPLE_FILE, "old_string": "Hello, worl!", "new_string": "Hello, world!",
            })
            self.assertEqual(chunks[-1]["choices"][0]["finish_reason"] if chunks[-1]["choices"] else None, None)
            self.assertTrue(any(c.get("choices") and c["choices"][0].get("finish_reason") == "tool_calls" for c in chunks))

            # 错误密钥必须返回 401 而不是放行
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                post({"model": smoke.MODEL_ID, "stream": False, "messages": []}, key="wrong-key")
            self.assertEqual(ctx.exception.code, 401)
            ctx.exception.close()
            records = list(server.records)
            self.assertTrue(any(not r["auth_ok"] for r in records))
        self.assertTrue(can_bind_immediately(port), "mock server 关闭后端口应立即可以重新绑定")

    def test_explicit_bad_dmg_exits_nonzero(self):
        djg = resolve_test_djg()
        with tempfile.TemporaryDirectory(prefix="djg-bad-dmg-test-") as tmp:
            bad_dmg = pathlib.Path(tmp) / "broken.dmg"
            bad_dmg.write_bytes(b"garbage not a dmg" * 32)
            proc = subprocess.run(
                [sys.executable, "-B", str(ROOT / "scripts" / "onboarding_smoke.py"), "--djg", str(djg), "--dmg", str(bad_dmg)],
                capture_output=True, text=True, timeout=180,
            )
            self.assertNotEqual(proc.returncode, 0, "显式传入损坏 DMG 时脚本必须非零退出")
            summary = parse_summary(proc.stdout)
            self.assertEqual(summary["status"], "FAIL")
            self.assertTrue(summary["temp_dir_cleaned"])
            dmg_steps = [s for s in summary["steps"] if s["name"] == "dmg-verify"]
            self.assertEqual(len(dmg_steps), 1)
            self.assertEqual(dmg_steps[0]["status"], "FAIL")
            self.assertTrue(dmg_steps[0]["detail"])

    def test_full_smoke_twice_no_port_or_temp_leftover(self):
        djg = resolve_test_djg()
        temp_root = pathlib.Path(tempfile.gettempdir())
        leftovers_before = set(temp_root.glob("djg-onboarding-smoke-*"))
        dmg = os.environ.get("DJG_TEST_DMG")
        for run_index in (1, 2):
            with self.subTest(run_index=run_index):
                cmd = [sys.executable, "-B", str(ROOT / "scripts" / "onboarding_smoke.py"), "--djg", str(djg)]
                if dmg:
                    cmd.extend(["--dmg", dmg])
                proc = subprocess.run(cmd, capture_output=True, text=True, timeout=240)
                self.assertEqual(proc.returncode, 0, f"第 {run_index} 次冒烟失败：\n{proc.stdout}\n{proc.stderr}")
                summary = parse_summary(proc.stdout)
                self.assertEqual(summary["status"], "PASS")
                self.assertTrue(summary["temp_dir_cleaned"])
                self.assertTrue(summary["mock_port_closed_check"])
                self.assertFalse(summary["manual_human_testing_completed"])
                model_steps = [s for s in summary["steps"] if s["name"] == "model-task-mock-http"]
                port = model_steps[0]["extra"]["mock_port"]
                self.assertTrue(can_bind_immediately(port), f"第 {run_index} 次冒烟后 mock 端口 {port} 仍可立即绑定")
        leftovers_after = set(temp_root.glob("djg-onboarding-smoke-*"))
        self.assertEqual(leftovers_after - leftovers_before, set(), "连续跑两次后没有新增临时目录残留")


if __name__ == "__main__":
    unittest.main(verbosity=2)
