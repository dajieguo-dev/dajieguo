from __future__ import annotations

import asyncio
import json
import math
import os
from pathlib import Path
import re
import sys
import tempfile
import unittest
from urllib.request import urlopen
import uuid

import dajieguo_sdk
from dajieguo_sdk import (
    CLIENT_PROTOCOL_VERSION,
    ConnectionClosedError,
    DisconnectedError,
    ProtocolError,
    ResultExpiredError,
    RpcError,
    RunNotFoundError,
    TaskFailedError,
    TimeoutError as DjgTimeoutError,
    Client,
    supports_protocol_version,
)

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "fixtures"
PRICING_TOML = """
[[billing.prices]]
provider_id = "fixture"
model_id = "fixture"
currency = "USD"
input = 1000000
cache_read = 100000
cache_write = 1000000
output = 2000000
"""


def model_port() -> int | None:
    config = os.environ.get("DJG_TEST_CONFIG")
    if not config:
        return None
    m = re.search(r'base_url\s*=\s*"http://127\.0\.0\.1:(\d+)/v1"', config)
    return int(m.group(1)) if m else None


def model_request_count(marker: str) -> int:
    from urllib.parse import quote
    port = model_port()
    assert port is not None
    with urlopen(f"http://127.0.0.1:{port}/__count?marker={quote(marker)}", timeout=5) as resp:
        return json.loads(resp.read())["count"]


def fake_executable(tmp: str) -> Path:
    script = FIXTURES / "fake_stdio_server.py"
    if os.name == "nt":
        import shutil as _shutil
        local_script = Path(tmp) / "fake_stdio_server.py"
        _shutil.copy2(script, local_script)
        script = local_script
        launcher = Path(tmp) / "fake-djg.cmd"
        launcher.write_bytes(f'@echo off\r\n"{sys.executable}" "{script}" %*\r\n'.encode("utf-8"))
    else:
        launcher = Path(tmp) / "fake-djg"
        launcher.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n', encoding="utf-8")
        launcher.chmod(0o755)
    return launcher


class ProtocolFixturesTest(unittest.TestCase):
    def test_shared_samples_and_version_cases(self):
        samples = json.loads((FIXTURES / "sdk_protocol_samples.json").read_text(encoding="utf-8"))
        h = samples["historical"]
        exp = samples["expect"]
        self.assertEqual(h["session_summary"]["session_id"], exp["session_id"])
        self.assertEqual(h["session_summary"]["title"], exp["title"])
        self.assertEqual(h["session_summary"]["last_seq"], exp["last_seq"])
        self.assertEqual(h["run_finished"]["status"], exp["finished_status"])
        self.assertEqual(h["run_finished"]["text"], exp["finished_text"])
        self.assertEqual(h["run_finished_with_usage"]["request_count"], exp["usage_request_count"])
        self.assertEqual(h["run_finished_with_usage"]["total_tokens"], exp["usage_total_tokens"])
        self.assertAlmostEqual(h["run_finished_with_usage"]["cost"], exp["usage_cost"], places=12)
        self.assertIn(exp["idempotency_wire_key"], h["run_start_idempotent"]["params"])
        self.assertNotIn("idempotency_key", h["run_start_legacy"]["params"])

        versions = json.loads((FIXTURES / "sdk_version_cases.json").read_text(encoding="utf-8"))
        self.assertEqual(versions["client_version"], CLIENT_PROTOCOL_VERSION)
        for case in versions["cases"]:
            self.assertEqual(
                supports_protocol_version(case["host"], case["required"]), case["supported"], case
            )
            self.assertEqual(
                Client.supports_protocol_version(case["host"], case["required"]), case["supported"]
            )

        errs = json.loads((FIXTURES / "sdk_error_cases.json").read_text(encoding="utf-8"))
        for cls_name, category in errs["local_classes"].items():
            self.assertEqual(getattr(dajieguo_sdk, cls_name).category, category)
        self.assertIs(ConnectionClosedError, DisconnectedError)

    def test_windows_style_paths_serialize_cleanly(self):
        raw = "C:\\Users\\张三\\my folder\\project"
        encoded = dajieguo_sdk.json.dumps({"workspace": raw}, ensure_ascii=False)
        self.assertEqual(dajieguo_sdk.json.loads(encoded)["workspace"], raw)


@unittest.skipUnless(os.environ.get("DJG_BIN"), "set DJG_BIN to the djg executable")
class IntegrationTest(unittest.IsolatedAsyncioTestCase):
    async def test_real_subprocess(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "data"
            config = os.environ.get("DJG_TEST_CONFIG")
            if config:
                home.mkdir()
                (home / "config.toml").write_text(config, encoding="utf-8")
            async with await Client.connect(
                root, executable=Path(os.environ["DJG_BIN"]).resolve(), env={"DAJIEGUO_HOME": str(home)}
            ) as client:
                self.assertTrue(await client.ping())
                self.assertIn("run/cancel", client.capabilities)
                self.assertIn("run/status", client.capabilities)
                self.assertEqual(await client.list_sessions(), [])
                with self.assertRaises(RpcError) as denied:
                    await client.create_session("..")
                self.assertEqual(denied.exception.client_code, "unauthorized")
                sessions = await asyncio.gather(client.create_session(), client.create_session())
                self.assertEqual(len(await client.list_sessions()), 2)
                self.assertEqual(
                    (await client.resume_session(sessions[0]["session_id"]))["session_id"], sessions[0]["session_id"]
                )
                targets = await asyncio.gather(
                    *(client.start_run(session["session_id"], "offline") for session in sessions)
                )
                results = await asyncio.gather(*(client.wait_run(target, timeout=5) for target in targets))
                for target, result in zip(targets, results):
                    self.assertTrue(target["expected_revision"].isdecimal())
                    self.assertEqual(result["run_id"], target["run_id"])
                    self.assertEqual(result["session_id"], target["root_session_id"])
                    self.assertEqual(result["status"], "done" if config else "failed")
                    if config:
                        self.assertEqual(result["text"], "loopback reply")
                    else:
                        with self.assertRaises(TaskFailedError) as failed:
                            await client.wait_run(target, raise_on_failure=True)
                        self.assertEqual(failed.exception.result["run_id"], target["run_id"])
                    self.assertEqual(await client.cancel_run(target), "already_done")
                    self.assertEqual(await client.wait_run(target, timeout=5), result)
                if config:
                    session = await client.create_session()
                    target = await client.start_run(session["session_id"], "hold")
                    with self.assertRaises(asyncio.TimeoutError):
                        await client.wait_run(target, timeout=0.01)
                    self.assertEqual(await client.cancel_run(target), "accepted")
                    self.assertEqual((await client.wait_run(target, timeout=5))["status"], "interrupted")
            with self.assertRaises(ConnectionError):
                await client.ping()
            with self.assertRaises(DisconnectedError):
                await client.ping()

    async def test_cross_eviction_query_and_result_expired(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "data"
            home.mkdir()
            (home / "config.toml").write_text(os.environ.get("DJG_TEST_CONFIG", ""), encoding="utf-8")
            exe = Path(os.environ["DJG_BIN"]).resolve()
            client = await Client.connect(
                root,
                executable=exe,
                env={"DAJIEGUO_HOME": str(home)},
                cache_capacity=8,
                wait_timeout=15,
            )
            try:
                session = await client.create_session()
                sid = session["session_id"]
                has_model = bool(model_port())
                expected_status = "done" if has_model else "failed"
                targets = []
                for i in range(135):
                    t = await client.start_run(sid, f"echo:r-{i}-{uuid.uuid4().hex[:6]}")
                    res = await client.wait_run(t, timeout=15)
                    self.assertEqual(res["status"], expected_status)
                    if has_model:
                        self.assertTrue(res["text"].startswith(f"r-{i}-"))
                    targets.append(t)
                # 客户端缓存容量为 8，前 127 个早已被本地淘汰，必须从服务端 run/status 取回正确结果。
                for idx in (0, 1, 63, 127, 134):
                    got = await client.wait_run(targets[idx], timeout=15)
                    self.assertEqual(got["run_id"], targets[idx]["run_id"])
                    self.assertEqual(got["status"], expected_status)
                    if has_model:
                        self.assertTrue(got["text"].startswith(f"r-{idx}-"), got)
                        self.assertEqual(got["request_count"], 1)
                        self.assertEqual(got["input_tokens"], 12)
                        self.assertEqual(got["output_tokens"], 3)
                        self.assertEqual(got["total_tokens"], 15)
                # 不存在的运行立即返回 RunNotFoundError，绝不挂起。
                t0 = asyncio.get_running_loop().time()
                with self.assertRaises(RunNotFoundError):
                    await client.wait_run(
                        {"root_session_id": sid, "run_id": "does-not-exist-run", "expected_revision": "1"}, timeout=5
                    )
                self.assertLess(asyncio.get_running_loop().time() - t0, 3)
            finally:
                await client.close()

            # 服务端容量调小后验证 ResultExpiredError 链路。
            home2 = Path(root) / "data2"
            home2.mkdir()
            (home2 / "config.toml").write_text(os.environ.get("DJG_TEST_CONFIG", ""), encoding="utf-8")
            small = await Client.connect(
                root, executable=exe, env={"DAJIEGUO_HOME": str(home2), "DJG_SERVE_RESULT_CAPACITY": "16"},
                cache_capacity=8,
            )
            try:
                sid2 = (await small.create_session())["session_id"]
                first = None
                last = None
                for _ in range(24):
                    t = await small.start_run(sid2, "echo:small-cap")
                    await small.wait_run(t, timeout=15)
                    first = first or t
                    last = t
                with self.assertRaises(ResultExpiredError) as ctx:
                    await small.wait_run(first, timeout=5)
                self.assertEqual(ctx.exception.category, "result_expired")
                self.assertEqual(ctx.exception.client_code, "result_expired")
                self.assertEqual(
                    (await small.wait_run(last, timeout=5))["status"],
                    "done" if model_port() else "failed",
                )
            finally:
                await small.close()

    async def test_idempotency_timeout_retry_single_execution_and_pagination(self):
        if not model_port():
            self.skipTest("loopback model config not set")
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "data"
            home.mkdir()
            (home / "config.toml").write_text(os.environ["DJG_TEST_CONFIG"], encoding="utf-8")
            async with await Client.connect(
                root, executable=Path(os.environ["DJG_BIN"]).resolve(), env={"DAJIEGUO_HOME": str(home)}
            ) as client:
                sid = (await client.create_session())["session_id"]
                token = uuid.uuid4().hex
                prompt = f"echo:once-{token}"
                key = f"idem-{token}"
                saw_timeout = False
                for _ in range(6):
                    try:
                        # timeout=0 时帧已同步写入 stdin 缓冲，drain 等待立即超时取消。
                        await client.start_run(sid, prompt, idempotency_key=key, timeout=0)
                    except DjgTimeoutError:
                        saw_timeout = True
                        break
                    await asyncio.sleep(0.01)
                self.assertTrue(saw_timeout, "expected a simulated client-side start timeout")
                await asyncio.sleep(0.2)
                retried = await client.start_run(sid, prompt, idempotency_key=key, timeout=5)
                concurrent = await asyncio.gather(
                    *(client.start_run(sid, prompt, idempotency_key=key, timeout=5) for _ in range(5))
                )
                for c in concurrent:
                    self.assertEqual(c["run_id"], retried["run_id"])
                result = await client.wait_run(retried, timeout=10)
                self.assertEqual(result["text"], f"once-{token}")
                await asyncio.sleep(0.1)
                self.assertEqual(model_request_count(token), 1, "idempotent retry must not bill/run model twice")
                with self.assertRaises(RpcError) as mismatch:
                    await client.start_run(sid, "other text", idempotency_key=key)
                self.assertEqual(mismatch.exception.client_code, "invalid_request")

                # 会话分页
                for _ in range(10):
                    await client.create_session()
                all_sessions = await client.list_sessions()
                self.assertEqual(len(all_sessions), 11)
                paged = []
                cursor = None
                pages = 0
                while True:
                    page = await client.list_sessions_page(limit=3, cursor=cursor)
                    paged.extend(s["session_id"] for s in page["sessions"])
                    pages += 1
                    cursor = page.get("next_cursor")
                    if not cursor:
                        break
                self.assertGreaterEqual(pages, 4)
                self.assertEqual(len(paged), 11)
                self.assertEqual(set(paged), {s["session_id"] for s in all_sessions})
                iterated = [s["session_id"] async for s in client.iter_sessions(limit=4)]
                self.assertEqual(sorted(iterated), sorted(paged))
                self.assertEqual(len(await client.list_sessions(limit=4)), 4)

    async def test_streaming_events_and_pricing_cost(self):
        if not model_port():
            self.skipTest("loopback model config not set")
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "data"
            home.mkdir()
            (home / "config.toml").write_text(os.environ["DJG_TEST_CONFIG"] + PRICING_TOML, encoding="utf-8")
            async with await Client.connect(
                root, executable=Path(os.environ["DJG_BIN"]).resolve(), env={"DAJIEGUO_HOME": str(home)}
            ) as client:
                sid = (await client.create_session())["session_id"]
                sub = await client.subscribe_events(sid)
                text = "中文流式 delta 拼接验证"
                t = await client.start_run(sid, "echo:" + text)
                deltas = []
                categories = set()
                saw_result = None
                async def collect():
                    nonlocal saw_result
                    async for ev in sub:
                        categories.add(ev.get("category"))
                        if ev.get("category") == "delta":
                            deltas.append(ev["delta"])
                        if ev.get("category") == "result" and ev.get("run_id") == t["run_id"]:
                            saw_result = ev
                            return
                await asyncio.wait_for(collect(), timeout=10)
                self.assertEqual("".join(deltas), text)
                self.assertIn("delta", categories)
                self.assertIn("result", categories)
                self.assertEqual(saw_result["status"], "done")
                self.assertEqual(saw_result["request_count"], 1)
                self.assertEqual(saw_result["total_tokens"], 15)
                self.assertTrue(math.isclose(saw_result["cost"], 0.000018, rel_tol=1e-6), saw_result.get("cost"))
                self.assertEqual(saw_result["currency"], "USD")

                # 按 run_id 过滤的订阅与结果费用字段一致性
                sub2 = await client.subscribe_events(sid, run_id=t["run_id"])
                # 已完成运行不会有新事件（订阅在启动前过滤下轮验证）：订阅另一个正在运行的 run
                t2 = await client.start_run(sid, "echo:filtered-run-only")
                sub3 = await client.subscribe_events(sid, run_id=t2["run_id"])
                # t2 可能已完成，直接用 wait 结果核对 D09 字段
                r2 = await client.wait_run(t2, timeout=10)
                self.assertAlmostEqual(r2["cost"], 0.000018, places=9)
                self.assertEqual(r2["total_tokens"], 15)
                await sub2.close()
                await sub3.close()
                await sub.close()
                await sub.close()  # 幂等关闭


class LifecycleTest(unittest.IsolatedAsyncioTestCase):
    async def test_executable_missing(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(FileNotFoundError):
                await Client.connect(root, executable=Path(root) / "missing-executable")


class FakeServerClientTest(unittest.IsolatedAsyncioTestCase):
    async def connect_fake(self, mode: str, extra_env: dict | None = None, **kwargs):
        import shutil
        prefix = "djg_fake_" if os.name == "nt" else "djg fake 中文 "
        tmp = tempfile.mkdtemp(prefix=prefix)
        self.addCleanup(lambda: shutil.rmtree(tmp, ignore_errors=True))
        launcher = fake_executable(tmp)
        env = {"FAKE_MODE": mode, **(extra_env or {})}
        client = await Client.connect(
            tmp, executable=launcher, env=env, timeout=2.0, **kwargs
        )
        self.addAsyncCleanup(client.close)
        return client

    async def test_shared_error_mapping_d08_d03(self):
        fixture = json.loads((FIXTURES / "sdk_error_cases.json").read_text(encoding="utf-8"))
        for case in fixture["cases"]:
            client = await self.connect_fake(
                "error_rpc", {"FAKE_ERROR_JSON": json.dumps(case["error"])}
            )
            with self.assertRaises(RpcError) as caught:
                await client.ping()
            e = caught.exception
            self.assertEqual(type(e).__name__, case["expected_class"])
            self.assertEqual(e.category, case["expected_category"])
            self.assertEqual(e.code, case["rpc_code"])
            self.assertEqual(e.client_code, case.get("client_code"))
            if "data_detail" in case:
                self.assertEqual(e.data["detail"], case["data_detail"])
            await client.close()

    async def test_protocol_errors_oversized_and_utf8_split(self):
        # 未知响应 id → ProtocolError
        c = await self.connect_fake("unknown_id")
        with self.assertRaises(ProtocolError):
            await c.ping()
        await c.close()
        with self.assertRaises(ProtocolError):
            await c.ping()

        # 超时后迟到响应不杀掉连接
        c2 = await self.connect_fake("late_response")
        with self.assertRaises(DjgTimeoutError):
            await c2.ping(timeout=0.15)
        self.assertEqual(len(c2._pending), 0)
        self.assertTrue(await c2.ping())
        await asyncio.sleep(0.55)
        self.assertTrue(await c2.ping())
        await c2.close()

        # 8 MiB 内合法大帧正常；超过 8 MiB 立即 ProtocolError 并断开
        c3 = await self.connect_fake("oversized")
        self.assertTrue(await c3.ping())
        with self.assertRaises(ProtocolError) as big:
            await asyncio.wait_for(c3.ping(), timeout=5)
        self.assertEqual(big.exception.category, "protocol")
        await c3.close()

        # UTF-8 多字节跨 chunk 边界
        c4 = await self.connect_fake("utf8_split")
        self.assertTrue(await c4.ping())
        await c4.close()

        # 非法 JSON → ProtocolError
        c5 = await self.connect_fake("invalid_json")
        with self.assertRaises(ProtocolError):
            await c5.ping()
        await c5.close()

    async def test_crash_half_frame_unresponsive_and_concurrent_close(self):
        # 半帧 EOF → DisconnectedError（明确连接断开类别）
        c = await self.connect_fake("half_frame")
        with self.assertRaises(DisconnectedError):
            await c.ping()
        self.assertEqual(c._error.category, "disconnected")
        await asyncio.gather(*(c.close() for _ in range(8)))

        # 子进程 SIGKILL / 异常退出 → 所有挂起立即 DisconnectedError，并发 close 幂等
        c2 = await self.connect_fake("crash")
        t0 = asyncio.get_running_loop().time()
        with self.assertRaises(DisconnectedError):
            await c2.ping()
        self.assertLess(asyncio.get_running_loop().time() - t0, 2)
        # 外部再次 kill -9 / terminate 兜底（已退出也不报错）
        if c2._process.returncode is None:
            c2._process.kill()
        results = await asyncio.gather(*(c2.close() for _ in range(10)), return_exceptions=True)
        self.assertTrue(all(r is None for r in results), results)

        # 子进程无响应 → 请求超时清理挂起表；超时取消 + 并发 close 不死锁
        c3 = await self.connect_fake("unresponsive")
        for _ in range(3):
            with self.assertRaises(DjgTimeoutError):
                await c3.ping(timeout=0.15)
            self.assertEqual(len(c3._pending), 0)
        # 挂起一个请求时并发 close
        pending = [asyncio.create_task(c3.ping(timeout=5)) for _ in range(5)]
        await asyncio.sleep(0.02)
        closes = await asyncio.gather(*(c3.close() for _ in range(8)), return_exceptions=True)
        self.assertTrue(all(r is None for r in closes))
        for task in pending:
            with self.assertRaises(Exception):
                await task

    async def test_windows_paths_and_chinese_space_workspace_real(self):
        exe_bin = os.environ.get("DJG_BIN")
        if not exe_bin:
            self.skipTest("set DJG_BIN to run real binary path test")
        with tempfile.TemporaryDirectory() as base:
            base_p = Path(base)
            # 中文与空格目录 + 从中文/空格路径复制/链接出的可执行文件
            ws = base_p / "工作 区 with space"
            sub = ws / "子 目录"
            sub.mkdir(parents=True)
            bin_dir = base_p / "bin 目录"
            bin_dir.mkdir()
            bin_name = "djg.exe" if os.name == "nt" else "djg"
            copied_exe = bin_dir / bin_name
            try:
                os.link(exe_bin, copied_exe)
            except OSError:
                import shutil
                shutil.copy2(exe_bin, copied_exe)
                if os.name != "nt":
                    copied_exe.chmod(0o755)
            home = base_p / "data home"
            client = await Client.connect(
                ws, executable=copied_exe, env={"DAJIEGUO_HOME": str(home)}
            )
            try:
                self.assertTrue(await client.ping())
                s1 = await client.create_session(".")
                s2 = await client.create_session("子 目录")
                self.assertNotEqual(s1["session_id"], s2["session_id"])
                # Windows 反斜杠路径字符串作为参数往返不破坏连接
                with self.assertRaises(RpcError):
                    await client.create_session("C:\\Windows\\System32")
                self.assertTrue(await client.ping())
            finally:
                await client.close()
