#!/usr/bin/env python3
"""从已构建的安装包目录生成各平台更新源 JSON（<target>.json）与 Sparkle appcast XML。

仅使用 Python 3 标准库，供 .github/workflows/release.yml 或本机发版时调用。
"""

from __future__ import annotations

import argparse
import base64
import binascii
from datetime import datetime, timezone
from email.utils import format_datetime
import hashlib
import json
from pathlib import Path
import re
import sys
from urllib.parse import quote
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape as xml_escape

ROOT = Path(__file__).resolve().parents[1]
SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"
MAX_APPCAST_ITEMS = 20


def parse_macos_min_version() -> str:
    common_sh = ROOT / "scripts" / "lib" / "common.sh"
    if common_sh.is_file():
        text = common_sh.read_text(encoding="utf-8")
        m = re.search(r'MACOS_MIN_VERSION="\$\{MACOS_MIN_VERSION:-([^}]+)\}"', text)
        if m:
            return m.group(1).strip()
    return "11.0"


def parse_published_at(raw: str | None) -> datetime:
    if not raw:
        return datetime.now(timezone.utc).replace(microsecond=0)
    normalized = raw.strip()
    if normalized.endswith("Z"):
        normalized = normalized[:-1] + "+00:00"
    dt = datetime.fromisoformat(normalized)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt.astimezone(timezone.utc).replace(microsecond=0)


def sha256_and_size(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def load_languages(path: Path) -> list[str]:
    if not path.is_file():
        return ["zh-CN", "en"]
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, list) or not all(isinstance(item, str) for item in data):
        raise SystemExit(f"error: {path} 必须是字符串数组")
    return data


def load_notes_html(version: str, notes_path: Path | None) -> str:
    candidate = notes_path if notes_path is not None else ROOT / "packaging" / "release-notes" / f"{version}.html"
    if candidate.is_file():
        return candidate.read_text(encoding="utf-8").strip()
    return f"<h2>大结果（Dajieguo）{xml_escape(version)}</h2>"


def cdata(text: str) -> str:
    return "<![CDATA[" + text.replace("]]>", "]]]]><![CDATA[>") + "]]>"


def extract_previous_items(appcast_path: Path, current_version: str) -> list[str]:
    if not appcast_path.is_file():
        return []
    raw = appcast_path.read_text(encoding="utf-8")
    try:
        ET.fromstring(raw)
    except ET.ParseError as exc:
        print(f"warning: 忽略无法解析的历史 appcast {appcast_path}: {exc}", file=sys.stderr)
        return []

    items: list[str] = []
    seen: set[str] = {current_version}
    for match in re.finditer(r"<item\b[\s\S]*?</item>", raw):
        block = match.group(0).strip()
        ver_match = re.search(r"<sparkle:version>([^<]+)</sparkle:version>", block)
        ver = ver_match.group(1).strip() if ver_match else ""
        if ver and ver in seen:
            continue
        if ver:
            seen.add(ver)
        # 统一缩进为 8 个空格，保持生成的 XML 格式整洁一致
        lines = block.splitlines()
        indented = "\n".join(
            ("        " + line) if idx == 0 else line
            for idx, line in enumerate(lines)
        )
        items.append(indented)
    return items


def build_appcast_xml(
    *,
    version: str,
    arch: str,
    published_at: datetime,
    homepage: str,
    macos_min_version: str,
    notes_html: str,
    zip_url: str,
    zip_size: int,
    ed_signature: str,
    previous_items: list[str],
) -> str:
    pub_date = format_datetime(published_at, usegmt=False)
    # 保持与既有 Sparkle appcast 一致的 RFC 2822 UTC 格式
    new_item = "\n".join(
        [
            "        <item>",
            f"            <title>{xml_escape(version)}</title>",
            f"            <pubDate>{xml_escape(pub_date)}</pubDate>",
            f"            <link>{xml_escape(homepage)}</link>",
            f"            <sparkle:version>{xml_escape(version)}</sparkle:version>",
            f"            <sparkle:shortVersionString>{xml_escape(version)}</sparkle:shortVersionString>",
            f"            <sparkle:minimumSystemVersion>{xml_escape(macos_min_version)}</sparkle:minimumSystemVersion>",
            f"            <sparkle:hardwareRequirements>{xml_escape('arm64' if arch == 'arm64' else 'x86_64')}</sparkle:hardwareRequirements>",
            f"            <description>{cdata(notes_html)}</description>",
            (
                f'            <enclosure url="{xml_escape(zip_url)}" '
                f'length="{zip_size}" type="application/octet-stream" '
                f'sparkle:edSignature="{xml_escape(ed_signature)}"/>'
            ),
            "        </item>",
        ]
    )
    # x64 在 Sparkle 硬件需求里用机器硬件名 x86_64，文件名仍保持仓库的 macos-x64.zip
    all_items = [new_item, *previous_items][:MAX_APPCAST_ITEMS]
    body = "\n".join(all_items)
    return (
        '<?xml version="1.0" standalone="yes"?>\n'
        f'<rss xmlns:sparkle="{SPARKLE_NS}" version="2.0">\n'
        "    <channel>\n"
        "        <title>Dajieguo</title>\n"
        f"{body}\n"
        "    </channel>\n"
        "</rss>\n"
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="版本号，例如 0.23.0")
    parser.add_argument("--tag", required=True, help="Git tag，例如 v0.23.0")
    parser.add_argument("--assets-dir", required=True, type=Path, help="安装包所在目录")
    parser.add_argument("--out-dir", type=Path, default=None, help="输出目录（默认与 --assets-dir 相同）")
    parser.add_argument("--download-base", required=True, help="下载 URL 前缀（不含结尾斜杠）")
    parser.add_argument("--homepage", default="https://dajieguo.dev", help="官网首页 URL")
    parser.add_argument("--notes-html", type=Path, default=None, help="更新说明 HTML 文件路径")
    parser.add_argument(
        "--languages-json",
        type=Path,
        default=ROOT / "l10n" / "released.json",
        help="已发布语言列表 JSON",
    )
    parser.add_argument("--sparkle-sig-dir", type=Path, default=None, help="Sparkle EdDSA 签名文件目录")
    parser.add_argument("--existing-appcast-dir", type=Path, default=None, help="历史 appcast-*.xml 所在目录")
    parser.add_argument("--published-at", default=None, help="ISO-8601 UTC 发布时间")
    parser.add_argument("--macos-min-version", default=None, help="macOS 最低系统版本")
    parser.add_argument("--package-name", default="Dajieguo", help="安装包文件名前缀（默认 Dajieguo）")
    parser.add_argument(
        "--require-complete",
        action="store_true",
        help="正式发行模式：五个 <target>.json、两份 appcast、全部安装包及有效 edSignature 缺一不可",
    )
    args = parser.parse_args()

    assets_dir: Path = args.assets_dir
    out_dir: Path = args.out_dir if args.out_dir is not None else assets_dir
    if not assets_dir.is_dir():
        raise SystemExit(f"error: assets 目录不存在: {assets_dir}")
    out_dir.mkdir(parents=True, exist_ok=True)

    version = args.version.strip()
    download_base = args.download_base.strip().rstrip("/")
    homepage = args.homepage.strip().rstrip("/")
    package_name = args.package_name.strip()
    macos_min_version = (args.macos_min_version or parse_macos_min_version()).strip()
    published_dt = parse_published_at(args.published_at)
    published_at_iso = published_dt.strftime("%Y-%m-%dT%H:%M:%SZ")
    notes_html = load_notes_html(version, args.notes_html)
    app_languages = load_languages(args.languages_json)

    targets: list[tuple[str, str, str, str, list[tuple[str, str]]]] = [
        (
            "macos-arm64",
            "macos",
            "arm64",
            macos_min_version,
            [
                (f"{package_name}-{version}-macos-arm64.dmg", "dmg"),
                (f"{package_name}-{version}-macos-arm64.zip", "zip"),
            ],
        ),
        (
            "macos-x64",
            "macos",
            "x64",
            macos_min_version,
            [
                (f"{package_name}-{version}-macos-x64.dmg", "dmg"),
                (f"{package_name}-{version}-macos-x64.zip", "zip"),
            ],
        ),
        (
            "windows-x64",
            "windows",
            "x64",
            "10",
            [
                (f"{package_name}-{version}-windows-x64-setup.exe", "exe"),
                (f"{package_name}-{version}-windows-x64.zip", "zip"),
            ],
        ),
        (
            "linux-x64",
            "linux",
            "x64",
            "2.35",
            [
                (f"{package_name}-{version}-linux-x64.deb", "deb"),
                (f"{package_name}-{version}-linux-x64.tar.gz", "tar.gz"),
            ],
        ),
        (
            "linux-arm64",
            "linux",
            "arm64",
            "2.35",
            [
                (f"{package_name}-{version}-linux-arm64.deb", "deb"),
                (f"{package_name}-{version}-linux-arm64.tar.gz", "tar.gz"),
            ],
        ),
    ]

    generated: list[str] = []
    macos_zips: dict[str, tuple[str, int]] = {}

    for target, platform, arch, min_sys, candidates in targets:
        packages: list[dict[str, object]] = []
        for filename, fmt in candidates:
            path = assets_dir / filename
            if not path.is_file():
                continue
            digest, size = sha256_and_size(path)
            url = f"{download_base}/{quote(filename)}"
            packages.append(
                {
                    "name": filename,
                    "arch": arch,
                    "format": fmt,
                    "size": size,
                    "sha256": digest,
                    "url": url,
                }
            )
            if platform == "macos" and fmt == "zip":
                macos_zips[arch] = (url, size)
        if not packages:
            continue
        feed = {
            "version": version,
            "platform": platform,
            "arch": arch,
            "published_at": published_at_iso,
            "min_system_version": min_sys,
            "release_notes_html": notes_html,
            "packages": packages,
            "app_languages": app_languages,
        }
        out_path = out_dir / f"{target}.json"
        out_path.write_text(json.dumps(feed, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        generated.append(out_path.name)

    if args.sparkle_sig_dir is not None:
        for arch in ("arm64", "x64"):
            zip_info = macos_zips.get(arch)
            sig_path = args.sparkle_sig_dir / f"{package_name}-{version}-macos-{arch}.sparkle-ed-sig"
            if not zip_info or not sig_path.is_file():
                continue
            ed_sig = sig_path.read_text(encoding="utf-8").strip()
            if not ed_sig:
                if args.require_complete:
                    raise SystemExit(f"error: {sig_path} 内容为空（--require-complete）")
                continue
            try:
                sig_bytes = base64.b64decode(ed_sig, validate=True)
            except (binascii.Error, ValueError) as exc:
                raise SystemExit(f"error: {sig_path} 不是合法 base64：{exc}") from exc
            if len(sig_bytes) != 64:
                raise SystemExit(f"error: {sig_path} 解码后应为 64 字节 Ed25519 签名，实际 {len(sig_bytes)} 字节")
            previous_items: list[str] = []
            if args.existing_appcast_dir is not None:
                previous_items = extract_previous_items(args.existing_appcast_dir / f"appcast-{arch}.xml", version)
            zip_url, zip_size = zip_info
            xml_text = build_appcast_xml(
                version=version,
                arch=arch,
                published_at=published_dt,
                homepage=homepage,
                macos_min_version=macos_min_version,
                notes_html=notes_html,
                zip_url=zip_url,
                zip_size=zip_size,
                ed_signature=ed_sig,
                previous_items=previous_items,
            )
            # 确认输出 XML 语法正确
            ET.fromstring(xml_text)
            out_path = out_dir / f"appcast-{arch}.xml"
            out_path.write_text(xml_text, encoding="utf-8")
            generated.append(out_path.name)

    if not generated:
        raise SystemExit(f"error: 在 {assets_dir} 中未找到匹配 {version} 的安装包产物")

    if args.require_complete:
        required = [f"{target}.json" for target, *_ in targets] + ["appcast-arm64.xml", "appcast-x64.xml"]
        missing = [name for name in required if name not in generated]
        if missing:
            raise SystemExit(
                f"error: 正式发行更新源不完整，缺少 {missing}；请检查各平台安装包与两份 Sparkle edSignature 是否齐全"
            )

    print(f"已生成更新源（tag={args.tag}）：{', '.join(generated)}")


if __name__ == "__main__":
    main()
