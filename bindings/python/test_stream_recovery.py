"""共享事件恢复契约样本与握手三阶段超时/洪峰压力回归（由 test_sdk.py 自动发现执行）。"""

from __future__ import annotations

import asyncio
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time
import unittest

from dajieguo_sdk import (
    DisconnectedError,
    DjgError,
    RunNotFoundError,
    TimeoutError as DjgTimeoutError,
    Client,
)

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "fixtures"
CONTRACT_FIXTURE = FIXTURES / "sdk_event_recovery_cases.json"


def fake_executable(tmp: str) -> Path:
    script = FIXTURES / "fake_stdio_server.py"
    if os.name == "nt":
        local_script = Path(tmp) / "fake_stdio_server.py"
        shutil.copy2(script, local_script)
        script = local_script
        launcher = Path(tmp) / "fake-djg.cmd"
        launcher.write_bytes(f'@echo off\r\n"{sys.executable}" "{script}" %*\r\n'.encode("utf-8"))
    else:
        launcher = Path(tmp) / "fake-djg"
        launcher.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n', encoding="utf-8")
        launcher.chmod(0o755)
    return launcher


def is_gap(ev: dict) -> bool:
    return ev.get("event") == "event_gap" or ev.get("category") == "gap"


class HandshakeBudgetTest(unittest.IsolatedAsyncioTestCase):
    async def connect_fake(self, mode: str, **kwargs):
        tmp = tempfile.mkdtemp(prefix="djg_hs_")
        self.addCleanup(lambda: shutil.rmtree(tmp, ignore_errors=True))
        launcher = fake_executable(tmp)
        env = {"FAKE_MODE": mode, **(kwargs.pop("env", {}) or {})}
        return await Client.connect(
            tmp, executable=launcher, env=env, timeout=kwargs.pop("timeout", 2.0), **kwargs
        )

    async def test_initialize_timeout_budget_and_error_context(self):
        t0 = time.monotonic()
        with self.assertRaises(DjgTimeoutError) as caught:
            await self.connect_fake("init_hang", initialize_timeout=3.0)
        elapsed = time.monotonic() - t0
        e = caught.exception
        self.assertEqual(e.phase, "initialize")
        self.assertFalse(e.child_exited)
        self.assertAlmostEqual(e.budget or 0.0, 3.0, places=2)
        self.assertIn("phase=initialize", str(e))
        self.assertIn("child_exited=false", str(e))
        self.assertIn("marker-123", str(e))
        self.assertIn("marker-123", e.stderr_tail)
        self.assertLess(elapsed, 10.0, f"initialize timeout took too long: {elapsed:.3f}s")
        self.assertGreaterEqual(e.waited or 0.0, 2.9)

    async def test_initialize_budget_value_precise_without_stderr_race(self):
        # slow_init_ok 固定睡 0.8s 后才回复：0.25s initialize 预算必在其前触发；同样进程给 5s 预算则成功。
        with self.assertRaises(DjgTimeoutError) as caught:
            await self.connect_fake("slow_init_ok", timeout=3.0, initialize_timeout=0.25)
        self.assertEqual(caught.exception.phase, "initialize")
        self.assertAlmostEqual(caught.exception.budget or 0.0, 0.25, places=2)
        c = await self.connect_fake("slow_init_ok", timeout=0.3, initialize_timeout=5.0)
        try:
            self.assertTrue(await c.ping(timeout=1.0))
        finally:
            await c.close()

    async def test_small_request_timeout_does_not_shorten_initialize_budget(self):
        # 普通请求 timeout=0.25s 但 slow_init_ok 睡 0.8s：initialize 独立预算应让它成功。
        c = await self.connect_fake("slow_init_ok", timeout=0.25, initialize_timeout=10.0)
        try:
            self.assertTrue(await c.ping(timeout=1.0))
        finally:
            await c.close()

    async def test_normal_request_timeout_phase_and_recovery(self):
        c = await self.connect_fake("unresponsive")
        try:
            for _ in range(3):
                with self.assertRaises(DjgTimeoutError) as caught:
                    await c.ping(timeout=0.12)
                self.assertEqual(caught.exception.phase, "request")
                self.assertIn("phase=request", str(caught.exception))
                self.assertIn("method=ping", str(caught.exception))
        finally:
            await c.close()

    async def test_stderr_flood_before_initialize_never_blocks_pipe(self):
        # 每轮都在握手应答前写 2 MiB stderr；stderr 若用 PIPE 但不排空，第一轮后就会卡死。
        for round_idx in range(6):
            clients = await asyncio.gather(*(
                self.connect_fake("stderr_flood", initialize_timeout=8.0) for _ in range(4)
            ))
            try:
                self.assertTrue(all([await c.ping() for c in clients]))
            finally:
                await asyncio.gather(*(c.close() for c in clients))
        self.assertEqual(round_idx, 5)

    async def test_child_exits_during_initialize_fails_fast_with_stderr(self):
        t0 = time.monotonic()
        with self.assertRaises(DjgError) as caught:
            await self.connect_fake("init_exit", initialize_timeout=5.0)
        self.assertLess(time.monotonic() - t0, 8.0)
        self.assertIn("marker-456", str(caught.exception))

    async def test_real_binary_handshake_stress_30x_and_parallel(self):
        exe = os.environ.get("DJG_BIN")
        if not exe:
            self.skipTest("DJG_BIN not set")
        ws = tempfile.mkdtemp(prefix="djg_real_hs_")
        self.addCleanup(lambda: shutil.rmtree(ws, ignore_errors=True))
        home = tempfile.mkdtemp(prefix="djg_real_hs_home_")
        self.addCleanup(lambda: shutil.rmtree(home, ignore_errors=True))
        env = {"DAJIEGUO_HOME": home}
        for _ in range(30):
            c = await Client.connect(
                ws, executable=exe, env=env, timeout=5.0, startup_timeout=20.0, initialize_timeout=25.0
            )
            self.assertTrue(await c.ping())
            await c.close()
        parallel = await asyncio.gather(*(
            Client.connect(ws, executable=exe, env=env, timeout=5.0, initialize_timeout=25.0)
            for _ in range(24)
        ))
        try:
            self.assertTrue(all(await asyncio.gather(*(c.ping() for c in parallel))))
        finally:
            await asyncio.gather(*(c.close() for c in parallel))


class SharedRecoveryContractTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        cls.f = json.loads(CONTRACT_FIXTURE.read_text(encoding="utf-8"))

    async def asyncSetUp(self):
        self.clients: list[Client] = []

    async def asyncTearDown(self):
        await asyncio.gather(*(c.close() for c in self.clients), return_exceptions=True)

    async def connect_contract(self, mode: str = "contract", **extra_env: str) -> Client:
        tmp = tempfile.mkdtemp(prefix="djg_contract_")
        self.addCleanup(lambda: shutil.rmtree(tmp, ignore_errors=True))
        launcher = fake_executable(tmp)
        env = {
            "FAKE_MODE": mode,
            "FAKE_CONTRACT_FIXTURE": str(CONTRACT_FIXTURE),
            **extra_env,
        }
        c = await Client.connect(tmp, executable=launcher, env=env, timeout=5.0)
        self.clients.append(c)
        return c

    async def collect_n(self, sub, n: int) -> list[dict]:
        out = []
        for _ in range(n):
            out.append(await asyncio.wait_for(sub.__anext__(), timeout=5.0))
        return out

    async def test_shared_live_gap_dedup_cancel_backfill(self):
        f = self.f
        c = await self.connect_contract()
        sub = await c.subscribe_events(f["session_id"])
        got = await self.collect_n(sub, 5)
        committed = [ev for ev in got if not is_gap(ev)]
        gaps = [ev for ev in got if is_gap(ev)]
        exp = f["expected_live"]
        self.assertEqual([ev["seq"] for ev in committed], exp["committed_seqs"])
        self.assertEqual(committed[0]["text"], exp["first_text"])
        self.assertEqual(len({(ev["session_id"], ev["seq"]) for ev in committed}), len(committed))
        self.assertEqual(len(gaps), len(exp["gaps"]))
        for g, want in zip(gaps, exp["gaps"]):
            self.assertEqual(g["from_seq"], want["from_seq"])
            self.assertEqual(g["to_seq"], want["to_seq"])
            self.assertEqual(g["reason"], want["reason"])
            self.assertIn("after_seq", g)

        ct = f["cancel_target"]
        self.assertEqual(await c.cancel_run(ct), f["cancel_result"])

        he = f["history_expect"]
        page = await c.read_events_page(f["session_id"], after_seq="0", limit=he["page_limit"])
        self.assertEqual([ev["seq"] for ev in page["events"]], he["first_page_seqs"])
        self.assertEqual(page["next_after_seq"], he["first_next_after_seq"])
        page2 = await c.read_events_page(f["session_id"], cursor=page["next_after_seq"], limit=he["page_limit"])
        self.assertEqual([ev["seq"] for ev in page2["events"]][:2], ["4", "5"])

        all_events = await c.read_events(f["session_id"], after_seq="0", limit=he["page_limit"])
        self.assertEqual([ev["seq"] for ev in all_events], he["all_seqs"])
        self.assertEqual(len({(ev["session_id"], ev["seq"]) for ev in all_events}), len(all_events))
        tail = await c.read_events(f["session_id"], after_seq=he["after_seq"], limit=2)
        self.assertEqual([ev["seq"] for ev in tail], he["after_seqs"])
        filtered = await c.read_events(f["session_id"], after_seq="0", run_id="run-b", limit=2)
        self.assertEqual([ev["seq"] for ev in filtered], he["run_b_seqs"])
        first_only = await c.read_events(f["session_id"], after_seq="0", limit=3, max_pages=1)
        self.assertEqual([ev["seq"] for ev in first_only], he["first_page_seqs"])
        await sub.close()

    async def test_disconnect_then_query_terminal_and_missing_run(self):
        f = self.f
        c1 = await self.connect_contract("contract", FAKE_EXIT_AFTER_LIVE="1")
        sub = await c1.subscribe_events(f["session_id"])
        seen = []
        with self.assertRaises(DisconnectedError):
            async for ev in sub:
                seen.append(ev)
        self.assertGreaterEqual(len(seen), 3)

        # 断连后新建独立连接直接核对权威终态，不依赖旧实时流。
        c2 = await self.connect_contract("contract")
        for run_id, expected in f["terminals"].items():
            term = await c2.get_terminal(run_id, session_id=f["session_id"])
            if expected["status"] == "running":
                self.assertIsNone(term)
            else:
                self.assertIsNotNone(term)
                self.assertEqual(term["status"], expected["status"])
                self.assertEqual(term["text"], expected.get("text", ""))
        with self.assertRaises(RunNotFoundError):
            await c2.get_terminal("missing-run", session_id=f["session_id"])

    async def test_burst_overflow_and_514_style_silent_skip_never_happens(self):
        f = self.f
        count = int(f["burst"]["count"])
        # 覆盖默认 512 缓冲下的旧 bug（原先 514 条事件从序号 3 开始且无提示），以及小缓冲强溢出。
        for max_buffer in (None, int(f["burst"]["max_buffer"])):
            c = await self.connect_contract("contract_burst")
            kwargs = {} if max_buffer is None else {"max_buffer": max_buffer}
            sub = await c.subscribe_events(f["session_id"], **kwargs)
            ordered: list[dict] = []
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                ev = await asyncio.wait_for(sub.__anext__(), timeout=5.0)
                ordered.append(ev)
                committed = [x for x in ordered if not is_gap(x)]
                gaps = [x for x in ordered if is_gap(x)]
                skipped_sum = sum(int(g.get("skipped", 0)) for g in gaps)
                if len(committed) + skipped_sum >= count:
                    break
            self.assertEqual(len(committed) + sum(int(g.get("skipped", 0)) for g in gaps), count)
            self.assertGreater(len(gaps), 0, "buffer overflow must emit explicit gap events")
            delivered_seqs = [int(ev["seq"]) for ev in committed]
            self.assertEqual(len(delivered_seqs), len(set(delivered_seqs)), "duplicate committed event delivered")
            # 按消费顺序重放：任何新交付序号之前的未交付空隙，都必须已被先前收到的 gap 区间覆盖。
            last_out = 0
            reported_ranges: list[tuple[int, int]] = []
            for item in ordered:
                if is_gap(item):
                    self.assertIn("after_seq", item)
                    if "from_seq" in item and "to_seq" in item:
                        reported_ranges.append((int(item["from_seq"]), int(item["to_seq"])))
                    continue
                seq = int(item["seq"])
                for missing in range(last_out + 1, seq):
                    self.assertTrue(
                        any(lo <= missing <= hi for lo, hi in reported_ranges),
                        f"silent sequence skip at {missing} before seq {seq} (buffer={max_buffer})",
                    )
                last_out = max(last_out, seq)
            # 终了时再确认剩余未交付序号均被报告覆盖。
            delivered_set = set(delivered_seqs)
            for seq in range(1, count + 1):
                if seq not in delivered_set:
                    self.assertTrue(any(lo <= seq <= hi for lo, hi in reported_ranges))
            await sub.close()


class ReleaseSmokeSessionTest(unittest.TestCase):
    def test_release_smoke_stdio_session_late_response_and_concurrent_stress(self):
        import importlib.util
        import threading

        spec = importlib.util.spec_from_file_location(
            "release_smoke", ROOT.parent / "scripts/release_smoke.py"
        )
        rs = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(rs)
        tmp = tempfile.mkdtemp(prefix="djg_rs_smoke_")
        self.addCleanup(lambda: shutil.rmtree(tmp, ignore_errors=True))
        launcher = fake_executable(tmp)

        cmd = ["cmd.exe", "/d", "/c", str(launcher)] if os.name == "nt" else [str(launcher)]
        s = rs.StdioSession(cmd, {**os.environ, "FAKE_MODE": "late_response"}, tmp)
        try:
            s.call(1, "initialize", {"protocol_version": {"major": 1, "minor": 0}}, phase="initialize")
            out = {}

            def one(rid):
                out[rid] = s.call(rid, "ping", {})

            t1 = threading.Thread(target=one, args=(10,))
            t2 = threading.Thread(target=one, args=(11,))
            t1.start()
            time.sleep(0.03)
            t2.start()
            t1.join(timeout=5)
            t2.join(timeout=5)
            self.assertEqual(out[10]["pong"], True)
            self.assertEqual(out[11]["pong"], True)
            s.shutdown_and_wait()
        finally:
            s.cleanup()

        s2 = rs.StdioSession(cmd, {**os.environ, "FAKE_MODE": "stderr_flood"}, tmp)
        try:
            s2.call(1, "initialize", {"protocol_version": {"major": 1, "minor": 0}}, timeout=20, phase="initialize")
            errs = []

            def burst(base):
                try:
                    for i in range(10):
                        assert s2.call(base + i, "ping", {})["pong"] is True
                except Exception as exc:
                    errs.append(exc)

            threads = [threading.Thread(target=burst, args=(10000 * (k + 1),)) for k in range(24)]
            for t in threads:
                t.start()
            for t in threads:
                t.join(timeout=10)
            self.assertEqual(errs, [])
            self.assertIsNone(s2.proc.poll())
            self.assertLessEqual(len(s2.stderr_text()), 65536 * 2)
            s2.shutdown_and_wait()
        finally:
            s2.cleanup()


if __name__ == "__main__":
    unittest.main()
