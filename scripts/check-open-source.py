#!/usr/bin/env python3
"""检查开源入口、敏感文件名与已发布语言译文。--history 另用 Gitleaks 扫描本地全部引用。"""

import argparse
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]


def check_files():
    files = set(subprocess.check_output(["git", "ls-files", "-z"]).decode().split("\0"))
    sensitive = re.compile(
        r"(?:^|/)(?:(?:\.env|\.dev\.vars)(?!\.example$)(?:\..*)?|credentials\.json|id_rsa|id_ed25519|"
        r"[^/]+\.(?:p8|p12|pfx|pem|key|cer|certSigningRequest|keystore|mobileprovision|provisionprofile|"
        r"sqlite|sqlite3|db)(?:-(?:wal|shm))?)$",
        re.I,
    )
    if any(sensitive.search(name) for name in files):
        raise SystemExit("发现可能含凭据的跟踪文件，请在本地核对 git ls-files。")
    for name in ("README.md", "README.zh-CN.md", "CONTRIBUTING.md", "SECURITY.md", "CODE_OF_CONDUCT.md",
                 "CHANGELOG.md", "examples/README.md", "account/README.md", "LICENSE", "NOTICE", "LICENSES/Apache-2.0.txt"):
        if name not in files or not Path(name).is_file():
            raise SystemExit(f"缺少已跟踪文件 {name}")
        source = Path(name).read_text(encoding="utf-8")
        for target in re.findall(r'\]\(([^)]+)\)|<img [^>]*src="([^"]+)"', source):
            link = (target[0] or target[1]).split("#")[0]
            if not link or link.startswith(("http:", "https:", "mailto:")):
                continue
            # 先折叠示例页中 ../ 这样的目录段，再与 git ls-files 的仓库相对路径比较。
            path = Path(os.path.normpath(Path(name).parent / link))
            if (not path.resolve().is_relative_to(ROOT) or not path.exists()
                    or (path.is_file() and path.as_posix() not in files)):
                raise SystemExit(f"{name} 链接失效或文件未提交：{link}")
    if not re.search(r'^DEV_AUTH_ENABLED\s*=\s*"0"\s*$', Path("account/wrangler.toml").read_text(), re.M):
        raise SystemExit("账号服务的开发登录开关应默认关闭。")


def main():
    os.chdir(ROOT)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--history", action="store_true", help="要求干净的完整检出和 Gitleaks 8.24.3")
    args = parser.parse_args()
    check_files()
    subprocess.run([sys.executable, "-B", "scripts/l10n.py", "check", "--released"], check=True)
    if args.history:
        if not shutil.which("gitleaks"):
            raise SystemExit("请先安装 Gitleaks。")
        if subprocess.check_output(["git", "rev-parse", "--is-shallow-repository"]).strip() != b"false":
            raise SystemExit("请使用完整历史的检出。")
        if subprocess.check_output(["git", "status", "--porcelain"]):
            raise SystemExit("工作区尚有改动，历史扫描只检查提交，请先核对。")
        subprocess.run(["gitleaks", "git", "--redact=100", "--log-opts=--all", "--no-banner", "."], check=True)
    print("开源入口检查通过" + ("，已扫描本地历史。" if args.history else "，未扫描历史（可加 --history）。"))


if __name__ == "__main__":
    main()
