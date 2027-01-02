#!/usr/bin/env python3
"""发布前置门禁：同提交 CI 检查（major 全量 / daily 日常子集）、凭据 preflight、tag 与草稿 Release 防覆盖保护。

仅使用 Python 标准库。GitHub API 与 sleep/时钟均可注入，便于离线单测。
"""

from __future__ import annotations

import argparse
import base64
import json
import os
from pathlib import Path
import re
import sys
import time
from typing import Any, Callable, Dict, List, Optional
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_REPO = "dajieguo-dev/dajieguo"
FLOW_MARKER_RE = re.compile(r"<!--\s*dajieguo-release-pipeline:channel=([a-z]+):sha=([0-9a-fA-F]{64}|[0-9a-fA-F]{40})\s*-->")
STABLE_VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+$")
SHA_RE = re.compile(r"^(?:[0-9a-fA-F]{64}|[0-9a-fA-F]{40})$")

# ci.yml 中每个必过的叶子 job（名称前缀对应 workflow 里的 name）
REQUIRED_CI_JOB_PREFIXES: tuple[str, ...] = (
    "基础检查与开源合规",
    "macOS (arm64 测试 + x64 类型检查)",
    "Windows (x64)",
    "Linux (x64,",
    "Linux (arm64,",
    "SDK 客户端真实子进程 (ubuntu-",
    "SDK 客户端真实子进程 (macos-",
    "SDK 客户端真实子进程 (windows-",
)

# 日常快速发版（level=daily）必需的非跳过 job：基础检查 + Linux x64/arm64 clippy（跳过 macOS/Windows/SDK 重测试）
DAILY_REQUIRED_CI_JOB_PREFIXES: tuple[str, ...] = (
    "基础检查与开源合规",
    "Linux (x64,",
    "Linux (arm64,",
)

RELEASE_LEVELS: tuple[str, ...] = ("daily", "major")


class GateError(Exception):
    pass


class ApiNotFound(GateError):
    pass


class ApiUnprocessable(GateError):
    pass


def flow_marker(channel: str, sha: str) -> str:
    return f"<!-- dajieguo-release-pipeline:channel={channel}:sha={sha.lower()} -->"


def parse_flow_marker(body: str) -> Optional[tuple[str, str]]:
    match = FLOW_MARKER_RE.search(body or "")
    if not match:
        return None
    return match.group(1), match.group(2).lower()


def version_tuple(version: str) -> tuple[int, int, int]:
    if not STABLE_VERSION_RE.match(version):
        raise GateError(f"版本号 {version!r} 不是稳定的 X.Y.Z 格式")
    return tuple(int(part) for part in version.split("."))  # type: ignore[return-value]


def validate_tag_and_version(version: str, tag: str, channel: str) -> None:
    version_tuple(version)
    if channel not in ("release", "manual"):
        raise GateError(f"未知发布 channel：{channel!r}")
    if channel == "release":
        if tag != f"v{version}":
            raise GateError(f"正式发行 tag 必须为 v{version}，实际为 {tag}")
        return
    pattern = rf"^v{re.escape(version)}-manual\.[0-9a-f]{{7,40}}$"
    if not re.match(pattern, tag):
        raise GateError(f"手动构建 tag 必须形如 v{version}-manual.<commit>，实际为 {tag}")


def check_required_secrets(channel: str, env: Dict[str, str], root: Path = ROOT, version: str = "") -> None:
    if channel != "release":
        return

    def present(key: str) -> bool:
        return bool((env.get(key) or "").strip())

    missing: List[str] = []
    for key in ("APPLE_CERTIFICATE", "APPLE_CERTIFICATE_PASSWORD", "SPARKLE_PRIVATE_KEY"):
        if not present(key):
            missing.append(key)
    api_notary = present("APPLE_API_KEY") and present("APPLE_API_ISSUER") and (
        present("APPLE_API_KEY_BASE64") or present("APPLE_API_KEY_PATH")
    )
    id_notary = present("APPLE_ID") and present("APPLE_PASSWORD") and present("APPLE_TEAM_ID")
    if not (api_notary or id_notary):
        missing.append("Apple 公证凭据（APPLE_API_KEY/APPLE_API_ISSUER/APPLE_API_KEY_BASE64 或 APPLE_ID/APPLE_PASSWORD/APPLE_TEAM_ID）")
    if missing:
        raise GateError("正式发行缺少必需签名/公证/Sparkle 凭据，已在构建前拒绝：" + "、".join(missing))

    if version:
        notes = root / "packaging" / "release-notes" / f"{version}.html"
        if not notes.is_file() or not notes.read_text(encoding="utf-8").strip():
            raise GateError(f"正式发行缺少更新说明：{notes}")
    pubkey = root / "packaging" / "macos" / "sparkle-public-key.txt"
    if not pubkey.is_file():
        raise GateError(f"缺少 Sparkle 公钥文件：{pubkey}")
    try:
        raw_key = base64.b64decode(pubkey.read_text(encoding="utf-8").strip(), validate=True)
    except Exception as exc:
        raise GateError(f"Sparkle 公钥不是合法 base64：{exc}") from exc
    if len(raw_key) != 32:
        raise GateError(f"Sparkle Ed25519 公钥解码后应为 32 字节，实际 {len(raw_key)} 字节")

    # Sparkle 新版私钥文件是 32 字节种子的 base64；能在 Linux 上直接派生公钥并与仓库公钥比对
    secret_clean = "".join((env.get("SPARKLE_PRIVATE_KEY") or "").split())
    try:
        seed = base64.b64decode(secret_clean, validate=True)
    except Exception:
        seed = None
    if seed is not None and len(seed) == 32:
        from verify_release import _ed25519_public_from_seed

        derived_pub = _ed25519_public_from_seed(seed)
        if derived_pub != raw_key:
            raise GateError("SPARKLE_PRIVATE_KEY 与仓库 packaging/macos/sparkle-public-key.txt 公钥不匹配")


def jobs_satisfy_ci(run: Dict[str, Any], jobs: List[Dict[str, Any]], level: str = "major") -> tuple[bool, str]:
    if level not in RELEASE_LEVELS:
        raise GateError(f"未知发版档位 level={level!r}（可选 {RELEASE_LEVELS}）")
    if run.get("status") != "completed" or run.get("conclusion") != "success":
        return False, f"run status={run.get('status')} conclusion={run.get('conclusion')}"
    if not jobs:
        return False, "run 没有任何 job"
    checked_jobs = (
        [j for j in jobs if j.get("conclusion") != "skipped"] if level == "daily" else list(jobs)
    )
    if not checked_jobs:
        return False, "run 内没有实际执行的非跳过 job"
    bad = [
        f"{job.get('name', '?')}({job.get('status')}/{job.get('conclusion')})"
        for job in checked_jobs
        if job.get("status") != "completed" or job.get("conclusion") != "success"
    ]
    if bad:
        return False, "存在未成功 job：" + "、".join(bad[:8])
    names = [str(job.get("name") or "") for job in checked_jobs]
    prefixes = DAILY_REQUIRED_CI_JOB_PREFIXES if level == "daily" else REQUIRED_CI_JOB_PREFIXES
    for prefix in prefixes:
        if not any(name.startswith(prefix) for name in names):
            return False, f"缺少必需 CI job（level={level}）：{prefix}"
    return True, ""


class GitHubClient:
    def __init__(self, repo: str, token: Optional[str] = None, api_base: str = "https://api.github.com") -> None:
        self.repo = repo
        self.token = token if token is not None else (os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN"))
        self.api_base = api_base.rstrip("/")

    def request(self, method: str, path: str, body: Optional[dict] = None, query: Optional[dict] = None) -> Any:
        url = f"{self.api_base}{path}"
        if query:
            url += "?" + urlencode(query)
        headers = {
            "Accept": "application/vnd.github+json",
            "User-Agent": "dajieguo-release-gate",
            "X-GitHub-Api-Version": "2022-11-28",
        }
        data = None
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        req = Request(url, data=data, headers=headers, method=method)
        try:
            with urlopen(req, timeout=60) as resp:
                raw = resp.read()
                if not raw:
                    return None
                return json.loads(raw.decode("utf-8"))
        except HTTPError as exc:
            detail = exc.read().decode("utf-8", errors="replace")[:400]
            if exc.code == 404:
                raise ApiNotFound(f"GitHub API 404：{path}") from exc
            if exc.code == 422:
                raise ApiUnprocessable(f"GitHub API 422：{path}") from exc
            raise GateError(f"GitHub API {method} {path} 失败（HTTP {exc.code}）：{detail}") from exc

    def list_workflow_runs(self, workflow: str, head_sha: str) -> List[dict]:
        runs: List[dict] = []
        page = 1
        while True:
            data = self.request(
                "GET",
                f"/repos/{self.repo}/actions/workflows/{quote(workflow, safe='')}/runs",
                query={"head_sha": head_sha, "per_page": 100, "page": page},
            )
            batch = (data or {}).get("workflow_runs", [])
            runs.extend(batch)
            total = (data or {}).get("total_count", len(runs))
            if not batch or len(runs) >= total or len(batch) < 100:
                break
            page += 1
        return runs

    def list_run_jobs(self, run_id: int) -> List[dict]:
        jobs: List[dict] = []
        page = 1
        while True:
            data = self.request(
                "GET",
                f"/repos/{self.repo}/actions/runs/{run_id}/jobs",
                query={"per_page": 100, "page": page},
            )
            batch = (data or {}).get("jobs", [])
            jobs.extend(batch)
            total = (data or {}).get("total_count", len(jobs))
            if not batch or len(jobs) >= total or len(batch) < 100:
                break
            page += 1
        return jobs

    def get_commit_sha(self, ref: str) -> Optional[str]:
        try:
            data = self.request("GET", f"/repos/{self.repo}/commits/{quote(ref, safe='')}")
            return data.get("sha") if data else None
        except (ApiNotFound, ApiUnprocessable):
            # GitHub 对不存在的 commit/tag ref 可能返回 404 或 422（No commit found for SHA）
            return None

    def get_release_by_tag(self, tag: str) -> Optional[dict]:
        try:
            return self.request("GET", f"/repos/{self.repo}/releases/tags/{quote(tag, safe='')}")
        except ApiNotFound:
            # GitHub REST 的 /releases/tags/{tag} 不返回 draft（草稿固定返回 404），
            # 需要回退到 /releases 列表接口按 tag_name 查找未公开草稿，避免 draft-ensure 误判重复创建。
            page = 1
            while page <= 10:
                batch = self.request(
                    "GET",
                    f"/repos/{self.repo}/releases",
                    query={"per_page": 100, "page": page},
                ) or []
                for item in batch:
                    if isinstance(item, dict) and item.get("tag_name") == tag:
                        return item
                if len(batch) < 100:
                    break
                page += 1
            return None

    def get_latest_release(self) -> Optional[dict]:
        try:
            return self.request("GET", f"/repos/{self.repo}/releases/latest")
        except ApiNotFound:
            return None

    def create_draft_release(self, payload: dict) -> dict:
        return self.request("POST", f"/repos/{self.repo}/releases", body=payload)

    def update_release(self, release_id: int, fields: dict) -> dict:
        return self.request("PATCH", f"/repos/{self.repo}/releases/{release_id}", body=fields)

    def delete_release_asset(self, asset_id: int) -> None:
        self.request("DELETE", f"/repos/{self.repo}/releases/assets/{asset_id}")


def check_ci_gate(
    client: Any,
    sha: str,
    workflow: str = "ci.yml",
    timeout_seconds: float = 3600.0,
    interval_seconds: float = 30.0,
    sleep_fn: Callable[[float], None] = time.sleep,
    monotonic: Callable[[], float] = time.monotonic,
    level: str = "major",
    event: Optional[str] = None,
) -> dict:
    if level not in RELEASE_LEVELS:
        raise GateError(f"未知发版档位 level={level!r}")
    sha = sha.strip().lower()
    if not SHA_RE.match(sha):
        raise GateError(f"目标提交不是完整 Git SHA（40 或 64 位十六进制）：{sha!r}")
    if timeout_seconds < 0 or interval_seconds <= 0:
        raise GateError("timeout_seconds 必须 >= 0 且 interval_seconds 必须 > 0")

    started = monotonic()
    last_reason = "尚无该提交的同 SHA CI run（不会用旧提交或其它提交的绿灯顶替）"
    while True:
        runs = client.list_workflow_runs(workflow, sha)
        matching = [
            r for r in runs
            if str(r.get("head_sha") or "").lower() == sha and (event is None or r.get("event") == event)
        ]
        matching.sort(key=lambda r: int(r.get("id") or 0), reverse=True)

        invalid_success: List[str] = []
        for run in matching:
            if run.get("status") == "completed" and run.get("conclusion") == "success":
                jobs = client.list_run_jobs(int(run["id"]))
                ok, reason = jobs_satisfy_ci(run, jobs, level=level)
                if ok:
                    print(f"同提交 CI 门禁通过（level={level}）：sha={sha} run_id={run['id']}", file=sys.stderr)
                    return run
                invalid_success.append(f"run {run.get('id')}: {reason}")

        active = [r for r in matching if r.get("status") != "completed"]
        if invalid_success and not active:
            raise GateError("同 SHA CI run 标记 success 但 job 不完整或未成功：" + "；".join(invalid_success))
        if matching and not active:
            conclusions = ", ".join(f"{r.get('id')}:{r.get('conclusion')}" for r in matching)
            raise GateError(f"目标提交 {sha} 的 CI 全部已完成且非成功，立即拒绝：{conclusions}")

        if active:
            last_reason = "该提交 CI 仍在进行：" + ", ".join(
                f"{r.get('id')}:{r.get('status')}" for r in active
            )
        elif not matching:
            last_reason = f"尚未发现 head_sha={sha} 的 {workflow} run"
        if invalid_success:
            last_reason += "；" + "；".join(invalid_success)

        elapsed = monotonic() - started
        if elapsed >= timeout_seconds:
            raise GateError(f"等待同提交 CI 超过有界超时（{timeout_seconds:g}s）后失败：{last_reason}")
        sleep_for = min(interval_seconds, max(0.0, timeout_seconds - elapsed))
        if sleep_for <= 0:
            raise GateError(f"等待同提交 CI 超时：{last_reason}")
        sleep_fn(sleep_for)


def evaluate_existing_release(
    *,
    version: str,
    tag: str,
    sha: str,
    channel: str,
    tag_commit_sha: Optional[str],
    existing_release: Optional[dict],
    latest_release_tag: Optional[str] = None,
) -> None:
    sha = sha.lower()
    validate_tag_and_version(version, tag, channel)
    if tag_commit_sha is not None and tag_commit_sha.lower() != sha:
        raise GateError(f"tag {tag} 已指向提交 {tag_commit_sha}，与本次目标 {sha} 不一致，拒绝同版本不同内容")

    if existing_release is not None:
        if not existing_release.get("draft"):
            raise GateError(
                f"Release {tag} 已公开（非 draft，附件数 {len(existing_release.get('assets') or [])}），"
                "拒绝原地覆盖资产或重跑覆盖；请发新版本，或仅运行 verify_release.py 做验收"
            )
        marker = parse_flow_marker(existing_release.get("body") or "")
        if marker != (channel, sha):
            raise GateError(
                f"草稿 Release {tag} 不是本流程为当前提交创建的（标记 {marker}，期望 {(channel, sha)}），安全拒绝接管"
            )

    if channel == "release" and latest_release_tag:
        m = re.match(r"^v([0-9]+\.[0-9]+\.[0-9]+)$", latest_release_tag.strip())
        if m and version_tuple(version) < version_tuple(m.group(1)):
            raise GateError(f"版本回退被拒绝：目标 {version} 低于当前公开发行版 {latest_release_tag}")


def preflight(
    client: Any,
    *,
    version: str,
    tag: str,
    sha: str,
    channel: str,
    env: Dict[str, str],
    root: Path = ROOT,
) -> None:
    check_required_secrets(channel, env, root=root, version=version)
    tag_commit_sha = client.get_commit_sha(tag) if hasattr(client, "get_commit_sha") else None
    existing = client.get_release_by_tag(tag) if hasattr(client, "get_release_by_tag") else None
    latest = client.get_latest_release() if hasattr(client, "get_latest_release") else None
    latest_tag = latest.get("tag_name") if latest else None
    evaluate_existing_release(
        version=version,
        tag=tag,
        sha=sha,
        channel=channel,
        tag_commit_sha=tag_commit_sha,
        existing_release=existing,
        latest_release_tag=latest_tag,
    )
    print(f"发布 preflight 通过：channel={channel} version={version} tag={tag} sha={sha}", file=sys.stderr)


def draft_ensure(
    client: Any,
    *,
    version: str,
    tag: str,
    sha: str,
    channel: str,
    title: str,
    notes_body: str,
    prerelease: bool,
) -> dict:
    tag_commit_sha = client.get_commit_sha(tag)
    existing = client.get_release_by_tag(tag)
    latest = client.get_latest_release() if channel == "release" else None
    evaluate_existing_release(
        version=version,
        tag=tag,
        sha=sha,
        channel=channel,
        tag_commit_sha=tag_commit_sha,
        existing_release=existing,
        latest_release_tag=latest.get("tag_name") if latest else None,
    )
    marker = flow_marker(channel, sha)
    body = notes_body.rstrip() + "\n\n" + marker + "\n"
    if existing is not None:
        for asset in existing.get("assets") or []:
            # 只允许删除已验证归属（marker 匹配 sha+channel）的未公开草稿附件；绝不调用 --clobber
            client.delete_release_asset(int(asset["id"]))
        updated = client.update_release(
            int(existing["id"]),
            {
                "name": title,
                "body": body,
                "draft": True,
                "prerelease": prerelease,
            },
        )
        print(f"复用并清理本流程草稿 Release：{tag}（已清理 {len(existing.get('assets') or [])} 个草稿残留附件）", file=sys.stderr)
        return updated

    created = client.create_draft_release(
        {
            "tag_name": tag,
            "target_commitish": sha,
            "name": title,
            "body": body,
            "draft": True,
            "prerelease": prerelease,
            "generate_release_notes": False,
        }
    )
    print(f"已创建草稿 Release：{tag}（draft=true，prerelease={str(prerelease).lower()}）", file=sys.stderr)
    return created


class FixtureClient:
    """离线 JSON fixture 客户端；fixture 顶层包含 workflow_runs/jobs_by_run/tag_commit_sha/release/latest_release。"""

    def __init__(self, path: Path) -> None:
        self.data = json.loads(path.read_text(encoding="utf-8"))

    def list_workflow_runs(self, workflow: str, head_sha: str) -> List[dict]:
        return self.data.get("workflow_runs", [])

    def list_run_jobs(self, run_id: int) -> List[dict]:
        return self.data.get("jobs_by_run", {}).get(str(run_id), [])

    def get_commit_sha(self, ref: str) -> Optional[str]:
        return self.data.get("tag_commit_sha")

    def get_release_by_tag(self, tag: str) -> Optional[dict]:
        return self.data.get("release")

    def get_latest_release(self) -> Optional[dict]:
        return self.data.get("latest_release")


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", DEFAULT_REPO))
    parser.add_argument("--api-base", default="https://api.github.com")
    parser.add_argument("--fixture", type=Path, default=None, help="离线 fixture JSON（只读子命令可用）")
    sub = parser.add_subparsers(dest="command", required=True)

    p_ci = sub.add_parser("ci", help="同提交 CI 门禁")
    p_ci.add_argument("--sha", required=True)
    p_ci.add_argument("--workflow", default="ci.yml")
    p_ci.add_argument("--timeout-seconds", type=float, default=3600.0)
    p_ci.add_argument("--interval-seconds", type=float, default=30.0)
    p_ci.add_argument("--level", choices=list(RELEASE_LEVELS), default="major", help="CI 档位：major=全量 8 job；daily=基础检查+Linux clippy")
    p_ci.add_argument("--event", default="", help="只匹配指定 event 的 run（如 workflow_dispatch）；留空不限")

    p_pre = sub.add_parser("preflight", help="凭据、tag 与 Release 防覆盖 preflight")
    p_pre.add_argument("--version", required=True)
    p_pre.add_argument("--tag", required=True)
    p_pre.add_argument("--sha", required=True)
    p_pre.add_argument("--channel", choices=["release", "manual"], required=True)

    p_draft = sub.add_parser("draft-ensure", help="安全创建或接管本流程草稿并清理草稿残留附件（绝不 --clobber）")
    p_draft.add_argument("--version", required=True)
    p_draft.add_argument("--tag", required=True)
    p_draft.add_argument("--sha", required=True)
    p_draft.add_argument("--channel", choices=["release", "manual"], required=True)
    p_draft.add_argument("--title", required=True)
    p_draft.add_argument("--notes-file", type=Path, default=None)
    p_draft.add_argument("--prerelease", action="store_true")

    args = parser.parse_args(argv)
    try:
        if args.fixture is not None:
            if args.command == "draft-ensure":
                raise GateError("draft-ensure 会修改远端状态，不支持 --fixture")
            client = FixtureClient(args.fixture)
        else:
            client = GitHubClient(args.repo, api_base=args.api_base)

        if args.command == "ci":
            check_ci_gate(
                client,
                args.sha,
                workflow=args.workflow,
                timeout_seconds=args.timeout_seconds,
                interval_seconds=args.interval_seconds,
                level=args.level,
                event=args.event or None,
            )
        elif args.command == "preflight":
            preflight(
                client,
                version=args.version,
                tag=args.tag,
                sha=args.sha,
                channel=args.channel,
                env=dict(os.environ),
            )
        elif args.command == "draft-ensure":
            notes = ""
            if args.notes_file is not None and args.notes_file.is_file():
                notes = args.notes_file.read_text(encoding="utf-8")
            draft_ensure(
                client,
                version=args.version,
                tag=args.tag,
                sha=args.sha,
                channel=args.channel,
                title=args.title,
                notes_body=notes,
                prerelease=args.prerelease,
            )
    except GateError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
