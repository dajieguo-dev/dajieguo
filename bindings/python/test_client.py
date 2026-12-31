import asyncio
import os
from pathlib import Path
import tempfile
import unittest

from dajieguo_sdk import Client, RpcError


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


class LifecycleTest(unittest.IsolatedAsyncioTestCase):
    async def test_executable_missing(self):
        with tempfile.TemporaryDirectory() as root:
            with self.assertRaises(FileNotFoundError):
                await Client.connect(root, executable=Path(root) / "missing-executable")
