#!/usr/bin/env python3
"""release_gate 单元测试：使用离线 fixture / 内存 mock，不访问网络。"""

from __future__ import annotations

import base64
import json
import os
import tempfile
from pathlib import Path
import unittest
from unittest import mock

import release_gate as rg

ROOT = Path(__file__).resolve().parents[1]
SHA_A = "a" * 40
SHA_B = "b" * 40

JOB_NAMES = [
    "基础检查与开源合规",
    "macOS (arm64 测试 + x64 类型检查)",
    "Windows (x64)",
    "Linux (x64, Ubuntu 22.04)",
    "Linux (arm64, Ubuntu 22.04)",
    "SDK 客户端真实子进程 (ubuntu-24.04)",
    "SDK 客户端真实子进程 (macos-latest)",
    "SDK 客户端真实子进程 (windows-latest)",
]


def make_jobs(fail_name: str = "", skip_name: str = "") -> list[dict]:
    jobs = []
    for name in JOB_NAMES:
        conclusion = "success"
        if name == fail_name:
            conclusion = "failure"
        if name == skip_name:
            conclusion = "skipped"
        jobs.append({"name": name, "status": "completed", "conclusion": conclusion})
    return jobs


def run_item(run_id: int, sha: str, conclusion: str = "success", status: str = "completed") -> dict:
    return {"id": run_id, "head_sha": sha, "conclusion": conclusion, "status": status}


class FakeClient:
    def __init__(self, runs: list[dict], jobs_by_run: dict[int, list[dict]] | None = None) -> None:
        self.runs = runs
        self.jobs_by_run = jobs_by_run or {}
        self.calls = 0

    def list_workflow_runs(self, workflow: str, head_sha: str) -> list[dict]:
        self.calls += 1
        return self.runs

    def list_run_jobs(self, run_id: int) -> list[dict]:
        return self.jobs_by_run.get(run_id, make_jobs())

    def get_commit_sha(self, ref: str):
        return getattr(self, "tag_sha", None)

    def get_release_by_tag(self, tag: str):
        return getattr(self, "release", None)

    def get_latest_release(self):
        return getattr(self, "latest_release", None)


class FakeClock:
    def __init__(self) -> None:
        self.now = 0.0
        self.sleeps: list[float] = []

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


def good_release_env() -> dict[str, str]:
    return {
        "APPLE_CERTIFICATE": "cert-base64",
        "APPLE_CERTIFICATE_PASSWORD": "cert-pass",
        "APPLE_API_KEY": "key-id",
        "APPLE_API_ISSUER": "issuer-id",
        "APPLE_API_KEY_BASE64": "p8-base64",
        "SPARKLE_PRIVATE_KEY": "sparkle-secret",
    }


class CiGateTests(unittest.TestCase):
    def test_same_sha_green_passes_and_skips_failed_and_old_sha_runs(self) -> None:
        runs = [
            run_item(30, SHA_B, "success"),
            run_item(29, SHA_A, "failure"),
            run_item(28, SHA_A, "success"),
        ]
        client = FakeClient(runs, {28: make_jobs(), 30: make_jobs()})
        chosen = rg.check_ci_gate(client, SHA_A, timeout_seconds=10)
        self.assertEqual(chosen["id"], 28)
        self.assertEqual(client.calls, 1)

    def test_sha256_repo_64_hex_commit_supported(self) -> None:
        sha256_commit = "c" * 64
        client = FakeClient([run_item(50, sha256_commit, "success")])
        chosen = rg.check_ci_gate(client, sha256_commit, timeout_seconds=0)
        self.assertEqual(chosen["id"], 50)
        self.assertEqual(rg.parse_flow_marker(rg.flow_marker("release", sha256_commit)), ("release", sha256_commit))

    def test_old_sha_green_current_sha_failed_rejects_immediately(self) -> None:
        client = FakeClient([run_item(1, SHA_B, "success"), run_item(2, SHA_A, "failure")])
        clock = FakeClock()
        with self.assertRaises(rg.GateError):
            rg.check_ci_gate(
                client, SHA_A, timeout_seconds=600, sleep_fn=clock.sleep, monotonic=clock.monotonic
            )
        self.assertEqual(clock.sleeps, [])
        self.assertEqual(client.calls, 1)

    def test_in_progress_only_times_out_bounded(self) -> None:
        runs = [run_item(7, SHA_A, conclusion=None, status="in_progress")]
        client = FakeClient(runs)
        clock = FakeClock()
        with self.assertRaises(rg.GateError) as ctx:
            rg.check_ci_gate(
                client,
                SHA_A,
                timeout_seconds=25,
                interval_seconds=10,
                sleep_fn=clock.sleep,
                monotonic=clock.monotonic,
            )
        self.assertIn("超时", str(ctx.exception))
        self.assertEqual(clock.sleeps, [10, 10, 5])
        self.assertEqual(client.calls, 4)

    def test_in_progress_then_success_polls_again(self) -> None:
        class FlakyClient(FakeClient):
            def list_workflow_runs(self, workflow: str, head_sha: str) -> list[dict]:
                self.calls += 1
                if self.calls == 1:
                    return [run_item(9, SHA_A, conclusion=None, status="queued")]
                return [run_item(9, SHA_A, "success")]

        client = FlakyClient([])
        clock = FakeClock()
        chosen = rg.check_ci_gate(
            client, SHA_A, timeout_seconds=60, interval_seconds=15, sleep_fn=clock.sleep, monotonic=clock.monotonic
        )
        self.assertEqual(chosen["id"], 9)
        self.assertEqual(clock.sleeps, [15])

    def test_windows_job_failure_or_missing_windows_rejects(self) -> None:
        client = FakeClient(
            [run_item(11, SHA_A, "failure")],
            {11: make_jobs(fail_name="Windows (x64)")},
        )
        with self.assertRaises(rg.GateError):
            rg.check_ci_gate(client, SHA_A, timeout_seconds=0)

        misleading = FakeClient(
            [run_item(12, SHA_A, "success")],
            {12: [j for j in make_jobs() if not j["name"].startswith("Windows")]},
        )
        with self.assertRaises(rg.GateError) as ctx:
            rg.check_ci_gate(misleading, SHA_A, timeout_seconds=0)
        self.assertIn("job", str(ctx.exception))

    def test_non_string_job_or_cancelled_matrix_rejects(self) -> None:
        client = FakeClient([run_item(13, SHA_A, "success")], {13: make_jobs(skip_name="Linux (arm64, Ubuntu 22.04)")})
        with self.assertRaises(rg.GateError):
            rg.check_ci_gate(client, SHA_A, timeout_seconds=0)

    def test_daily_level_accepts_skipped_heavy_jobs_and_requires_linux_and_checks(self) -> None:
        jobs = make_jobs()
        for j in jobs:
            if not any(j["name"].startswith(p) for p in rg.DAILY_REQUIRED_CI_JOB_PREFIXES):
                j["conclusion"] = "skipped"
        run = run_item(40, SHA_A, "success")
        run["event"] = "workflow_dispatch"
        client = FakeClient([run], {40: jobs})
        chosen = rg.check_ci_gate(
            client, SHA_A, timeout_seconds=0, level="daily", event="workflow_dispatch"
        )
        self.assertEqual(chosen["id"], 40)
        # 同样 fixture 按 major 全量门禁必须拒绝
        with self.assertRaises(rg.GateError):
            rg.check_ci_gate(
                FakeClient([run], {40: jobs}), SHA_A, timeout_seconds=0, level="major"
            )

    def test_daily_event_filter_ignores_failed_push_run_while_dispatch_running(self) -> None:
        failed_push = run_item(50, SHA_A, "failure")
        failed_push["event"] = "push"
        dispatch_run = run_item(51, SHA_A, None, status="queued")
        dispatch_run["event"] = "workflow_dispatch"

        class TurnClient(FakeClient):
            def list_workflow_runs(self, workflow: str, head_sha: str) -> list[dict]:
                self.calls += 1
                if self.calls == 1:
                    return [failed_push, dispatch_run]
                ok_run = run_item(51, SHA_A, "success")
                ok_run["event"] = "workflow_dispatch"
                return [failed_push, ok_run]

        jobs = [j for j in make_jobs() if j["name"].startswith(rg.DAILY_REQUIRED_CI_JOB_PREFIXES)]
        clock = FakeClock()
        chosen = rg.check_ci_gate(
            TurnClient([], {51: jobs}),
            SHA_A,
            timeout_seconds=60,
            interval_seconds=10,
            sleep_fn=clock.sleep,
            monotonic=clock.monotonic,
            level="daily",
            event="workflow_dispatch",
        )
        self.assertEqual(chosen["id"], 51)
        self.assertEqual(clock.sleeps, [10])

    def test_invalid_level_rejected(self) -> None:
        with self.assertRaises(rg.GateError):
            rg.check_ci_gate(FakeClient([]), SHA_A, level="bogus")

    def test_cli_fixture_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "ci.json"
            fixture.write_text(
                json.dumps(
                    {
                        "workflow_runs": [run_item(99, SHA_A, "success")],
                        "jobs_by_run": {"99": make_jobs()},
                    }
                ),
                encoding="utf-8",
            )
            rc = rg.main(["--fixture", str(fixture), "ci", "--sha", SHA_A, "--timeout-seconds", "0"])
            self.assertEqual(rc, 0)


class GitHubDraftLookupTests(unittest.TestCase):
    def test_get_release_by_tag_falls_back_to_list_for_drafts(self) -> None:
        client = rg.GitHubClient(repo="o/r", token="tok")

        def fake_request(method: str, path: str, body=None, query=None):
            if path.endswith("/releases/tags/v9.9.9"):
                raise rg.ApiNotFound("404")
            assert path.endswith("/releases"), path
            return [{"tag_name": "v9.9.9", "draft": True, "id": 123}]

        client.request = fake_request  # type: ignore[method-assign]
        found = client.get_release_by_tag("v9.9.9")
        assert found is not None and found["id"] == 123 and found["draft"] is True

        def missing_request(method: str, path: str, body=None, query=None):
            if "/tags/" in path:
                raise rg.ApiNotFound("404")
            return []

        client.request = missing_request  # type: ignore[method-assign]
        assert client.get_release_by_tag("v0.0.0") is None


class PreflightAndOverwriteTests(unittest.TestCase):
    def test_missing_sparkle_key_rejected_for_release_allowed_for_manual(self) -> None:
        env = good_release_env()
        del env["SPARKLE_PRIVATE_KEY"]
        with self.assertRaises(rg.GateError) as ctx:
            rg.check_required_secrets("release", env, root=ROOT, version="0.25.8")
        self.assertIn("SPARKLE_PRIVATE_KEY", str(ctx.exception))
        rg.check_required_secrets("manual", env, root=ROOT, version="0.25.8")

        incomplete_cert = good_release_env()
        incomplete_cert["APPLE_CERTIFICATE_PASSWORD"] = ""
        with self.assertRaises(rg.GateError):
            rg.check_required_secrets("release", incomplete_cert, root=ROOT, version="0.25.8")
        no_notary = good_release_env()
        for key in ("APPLE_API_KEY", "APPLE_API_ISSUER", "APPLE_API_KEY_BASE64"):
            no_notary[key] = ""
        with self.assertRaises(rg.GateError):
            rg.check_required_secrets("release", no_notary, root=ROOT, version="0.25.8")

    def test_get_commit_sha_handles_404_and_422(self) -> None:
        from io import BytesIO
        from urllib.error import HTTPError

        client = rg.GitHubClient("dajieguo-dev/dajieguo", token="")
        for code in (404, 422):
            err = HTTPError("https://api.github.com/x", code, "err", {}, BytesIO(b"{}"))
            with mock.patch("release_gate.urlopen", side_effect=err):
                self.assertIsNone(client.get_commit_sha("v0.25.8-manual.abc1234"))
        with self.assertRaises(rg.GateError):
            with mock.patch("release_gate.urlopen", side_effect=HTTPError("https://x", 500, "err", {}, BytesIO(b"{}"))):
                client.get_commit_sha("abc")

    def test_preflight_missing_sparkle_key_via_cli_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "pre.json"
            fixture.write_text("{}", encoding="utf-8")
            env = good_release_env()
            del env["SPARKLE_PRIVATE_KEY"]
            with mock.patch.dict(os.environ, env, clear=True):
                rc = rg.main(
                    [
                        "--fixture",
                        str(fixture),
                        "preflight",
                        "--version",
                        "0.25.8",
                        "--tag",
                        "v0.25.8",
                        "--sha",
                        SHA_A,
                        "--channel",
                        "release",
                    ]
                )
            self.assertEqual(rc, 1)

    def test_sparkle_seed_pubkey_mismatch_rejected(self) -> None:
        from verify_release import _ed25519_public_from_seed

        seed = bytes(range(32))
        pub_b64 = base64.b64encode(_ed25519_public_from_seed(seed)).decode("ascii")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            notes_dir = root / "packaging" / "release-notes"
            mac_dir = root / "packaging" / "macos"
            notes_dir.mkdir(parents=True)
            mac_dir.mkdir(parents=True)
            (notes_dir / "0.25.8.html").write_text("<p>notes</p>", encoding="utf-8")
            (mac_dir / "sparkle-public-key.txt").write_text(pub_b64, encoding="utf-8")
            env = good_release_env()
            env["SPARKLE_PRIVATE_KEY"] = base64.b64encode(seed).decode("ascii")
            rg.check_required_secrets("release", env, root=root, version="0.25.8")
            env["SPARKLE_PRIVATE_KEY"] = base64.b64encode(bytes([7] * 32)).decode("ascii")
            with self.assertRaises(rg.GateError) as ctx:
                rg.check_required_secrets("release", env, root=root, version="0.25.8")
            self.assertIn("不匹配", str(ctx.exception))

    def test_tag_commit_mismatch_rejected(self) -> None:
        with self.assertRaises(rg.GateError) as ctx:
            rg.evaluate_existing_release(
                version="0.25.8",
                tag="v0.25.8",
                sha=SHA_A,
                channel="release",
                tag_commit_sha=SHA_B,
                existing_release=None,
            )
        self.assertIn("tag", str(ctx.exception))

    def test_published_release_with_assets_never_overwritten(self) -> None:
        for assets in ([{"id": 1, "name": "a.dmg"}], []):
            with self.assertRaises(rg.GateError) as ctx:
                rg.evaluate_existing_release(
                    version="0.25.8",
                    tag="v0.25.8",
                    sha=SHA_A,
                    channel="release",
                    tag_commit_sha=SHA_A,
                    existing_release={"draft": False, "assets": assets},
                )
            self.assertIn("拒绝", str(ctx.exception))

    def test_foreign_or_other_sha_draft_rejected_and_owned_draft_reused(self) -> None:
        foreign = {"id": 5, "draft": True, "body": "user draft", "assets": [{"id": 91}]}
        with self.assertRaises(rg.GateError):
            rg.evaluate_existing_release(
                version="0.25.8",
                tag="v0.25.8",
                sha=SHA_A,
                channel="release",
                tag_commit_sha=SHA_A,
                existing_release=foreign,
            )
        wrong_sha_draft = {
            "id": 5,
            "draft": True,
            "body": rg.flow_marker("release", SHA_B),
            "assets": [{"id": 91}],
        }
        with self.assertRaises(rg.GateError):
            rg.evaluate_existing_release(
                version="0.25.8",
                tag="v0.25.8",
                sha=SHA_A,
                channel="release",
                tag_commit_sha=SHA_A,
                existing_release=wrong_sha_draft,
            )

        class DraftApi(FakeClient):
            def __init__(self, release):
                super().__init__([])
                self.release = release
                self.deleted = []
                self.created_payloads = []
                self.updated = []

            def delete_release_asset(self, asset_id):
                self.deleted.append(asset_id)

            def create_draft_release(self, payload):
                self.created_payloads.append(payload)
                return {"id": 100, **payload}

            def update_release(self, release_id, fields):
                self.updated.append((release_id, fields))
                return {"id": release_id, **fields}

        owned = {
            "id": 5,
            "draft": True,
            "body": rg.flow_marker("release", SHA_A),
            "assets": [{"id": 91, "name": "partial.dmg"}],
        }
        api = DraftApi(owned)
        api.tag_sha = SHA_A
        rg.draft_ensure(
            api,
            version="0.25.8",
            tag="v0.25.8",
            sha=SHA_A,
            channel="release",
            title="Dajieguo 0.25.8",
            notes_body="notes",
            prerelease=False,
        )
        self.assertEqual(api.deleted, [91])
        self.assertEqual(api.updated[0][0], 5)
        self.assertTrue(api.updated[0][1]["draft"])
        self.assertEqual(api.created_payloads, [])

        fresh = DraftApi(None)
        fresh.tag_sha = None
        rg.draft_ensure(
            fresh,
            version="0.25.8",
            tag="v0.25.8",
            sha=SHA_A,
            channel="release",
            title="Dajieguo 0.25.8",
            notes_body="notes",
            prerelease=False,
        )
        self.assertEqual(fresh.created_payloads[0]["draft"], True)
        self.assertEqual(fresh.created_payloads[0]["prerelease"], False)

    def test_version_rollback_and_tag_format_rejected(self) -> None:
        with self.assertRaises(rg.GateError):
            rg.evaluate_existing_release(
                version="0.25.6",
                tag="v0.25.6",
                sha=SHA_A,
                channel="release",
                tag_commit_sha=SHA_A,
                existing_release=None,
                latest_release_tag="v0.25.7",
            )
        with self.assertRaises(rg.GateError):
            rg.validate_tag_and_version("0.25.8", "v0.25.8-rc.1", "release")
        rg.validate_tag_and_version("0.25.8", "v0.25.8-manual.abcdef1", "manual")
        with self.assertRaises(rg.GateError):
            rg.validate_tag_and_version("0.25.8", "v0.25.8", "manual")


if __name__ == "__main__":
    unittest.main()
