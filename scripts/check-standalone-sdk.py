#!/usr/bin/env python3
"""在仓库外构建并运行运费 SDK 示例。"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

REPO = Path(__file__).resolve().parents[1]
EXAMPLE = "examples/unattended-shipping"


def git(repo, *command):
    return subprocess.check_output(["git", "-C", str(repo), *command], text=True, timeout=120).strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--git-url", help="克隆 Git 仓库来验证固定的公开提交")
    parser.add_argument("--rev", help="Git 模式下的完整提交号")
    parser.add_argument("--offline", action="store_true", help="准备 Cargo 依赖时也只使用本地缓存")
    args = parser.parse_args()
    if args.git_url and not re.fullmatch(r"(?:[0-9a-f]{40}|[0-9a-f]{64})", args.rev or ""):
        parser.error("--git-url requires a full commit hash in --rev")
    if args.rev and not args.git_url:
        parser.error("--rev requires --git-url")

    with tempfile.TemporaryDirectory(prefix="djg-standalone-") as tmp:
        root = Path(tmp).resolve()
        source = REPO
        if args.git_url:
            source = root / "source"
            # 仓库使用 SHA-256。先让 Git 协商对象格式，再从固定检出引用两个包。
            git(root, "clone", "--quiet", "--no-checkout", "--", args.git_url, str(source))
            git(source, "checkout", "--quiet", "--detach", args.rev)
        rev = git(source, "rev-parse", "HEAD")
        if args.rev and rev != args.rev:
            raise RuntimeError(f"expected source {args.rev}, got {rev}")

        example = source / EXAMPLE
        manifest = (example / "Cargo.toml").read_text(encoding="utf-8")
        for crate in ("djg-sdk", "djg-plugins"):
            path = (source / "crates" / crate).as_posix()
            manifest, count = re.subn(
                rf"^{crate}\s*=.*$",
                lambda _: f"{crate} = {{ path = {json.dumps(path, ensure_ascii=False)} }}",
                manifest,
                flags=re.MULTILINE,
            )
            if count != 1:
                raise ValueError(f"missing or duplicate standalone dependency {crate}")

        project = root / "project"
        (project / "src").mkdir(parents=True)
        (project / "Cargo.toml").write_text(manifest, encoding="utf-8")
        (project / "src/main.rs").write_bytes((example / "src/main.rs").read_bytes())
        env = dict(os.environ, CARGO_TARGET_DIR=str(root / "target"), DAJIEGUO_HOME=str(root / "data"))

        def cargo(*command):
            subprocess.run(["cargo", *command], cwd=project, env=env, check=True, timeout=600)

        offline = ["--offline"] if args.offline else []
        print(f"Standalone SDK source {rev}", flush=True)
        cargo("generate-lockfile", *offline)
        cargo("fetch", "--locked", *offline)

        started = time.monotonic()
        cargo("run", "--locked", "--offline")
        print(f"Standalone SDK build and run passed in {time.monotonic() - started:.1f}s", flush=True)


if __name__ == "__main__":
    main()
