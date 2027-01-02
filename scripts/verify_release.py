#!/usr/bin/env python3
"""大结果发布验收：离线核对构建产物目录（--local-dir）或匿名核对线上源（--online）。

仅用 Python 标准库，不带登录 cookie / token；base URL 可注入以便本地 http.server 测试。
"""

from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import json
import os
from pathlib import Path
import re
import sys
from typing import Any, Dict, List, Optional
from urllib.error import HTTPError, URLError
from urllib.parse import unquote, urlsplit
from urllib.request import (
    HTTPRedirectHandler,
    Request,
    build_opener,
)
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
USER_AGENT = "Dajieguo-Release-Verifier/1.0"
SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"

TARGET_META: Dict[str, tuple[str, str, List[tuple[str, str]]]] = {
    "macos-arm64": (
        "macos",
        "arm64",
        [("dmg", "dmg"), ("zip", "zip")],
    ),
    "macos-x64": (
        "macos",
        "x64",
        [("dmg", "dmg"), ("zip", "zip")],
    ),
    "windows-x64": (
        "windows",
        "x64",
        [("windows-setup", "exe"), ("zip", "zip")],
    ),
    "linux-x64": (
        "linux",
        "x64",
        [("deb", "deb"), ("tar.gz", "tar.gz")],
    ),
    "linux-arm64": (
        "linux",
        "arm64",
        [("deb", "deb"), ("tar.gz", "tar.gz")],
    ),
}

# 七个正式下载入口：五个 <target> 加 Linux 两个 deb 入口
SEVEN_DOWNLOADS: tuple[str, ...] = (
    "macos-arm64",
    "macos-x64",
    "windows-x64",
    "linux-x64",
    "linux-arm64",
    "linux-x64-deb",
    "linux-arm64-deb",
)


class VerifyError(Exception):
    pass


class TrackingRedirectHandler(HTTPRedirectHandler):
    def __init__(self) -> None:
        super().__init__()
        self.locations: List[str] = []
        self.release_tags: List[str] = []

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        self.locations.append(newurl)
        tag = headers.get("X-Release-Tag")
        if tag:
            self.release_tags.append(tag)
        return super().redirect_request(req, fp, code, msg, headers, newurl)


class HttpFetcher:
    def __init__(self, timeout: float = 30.0) -> None:
        self.timeout = timeout

    def _open(self, url: str, method: str = "GET"):
        handler = TrackingRedirectHandler()
        opener = build_opener(handler)
        req = Request(url, headers={"User-Agent": USER_AGENT}, method=method)
        try:
            resp = opener.open(req, timeout=self.timeout)
        except HTTPError as exc:
            return exc, handler, exc.headers
        except URLError as exc:
            raise VerifyError(f"请求失败 {url}：{exc.reason}") from exc
        return resp, handler, resp.headers

    def get_text(self, url: str) -> tuple[str, str, List[str], Any]:
        resp, handler, headers = self._open(url, "GET")
        try:
            code = resp.getcode()
            if code != 200:
                raise VerifyError(f"GET {url} 返回 HTTP {code}（期望 200）")
            raw = resp.read(32 * 1024 * 1024)
            text = raw.decode("utf-8", errors="strict")
            return text, resp.geturl(), handler.locations, headers
        except UnicodeDecodeError as exc:
            raise VerifyError(f"GET {url} 响应不是有效 UTF-8") from exc
        finally:
            resp.close()

    def check_download_entry(self, url: str) -> tuple[int, str, List[str], List[str], Any]:
        resp, handler, _headers = self._open(url, "GET")
        try:
            code = resp.getcode()
            return code, resp.geturl(), handler.locations, handler.release_tags, resp.headers
        finally:
            resp.close()


# ---------------- RFC 8032 纯 Python Ed25519（用于标准库内验签） ----------------

_ED_Q = 2**255 - 19
_ED_L = 2**252 + 27742317777372353535851937790883648493
_ED_D = (-121665 * pow(121666, _ED_Q - 2, _ED_Q)) % _ED_Q
_ED_I = pow(2, (_ED_Q - 1) // 4, _ED_Q)


def _ed_xrecover(y: int, sign: int) -> int:
    xx = (y * y - 1) * pow(_ED_D * y * y + 1, _ED_Q - 2, _ED_Q) % _ED_Q
    x = pow(xx, (_ED_Q + 3) // 8, _ED_Q)
    if (x * x - xx) % _ED_Q != 0:
        x = x * _ED_I % _ED_Q
    if (x * x - xx) % _ED_Q != 0:
        raise VerifyError("Ed25519 点编码不在曲线上")
    if (x & 1) != sign:
        x = _ED_Q - x
    return x


_ED_B_Y = (4 * pow(5, _ED_Q - 2, _ED_Q)) % _ED_Q
_ED_B_X = _ed_xrecover(_ED_B_Y, 0)
_ED_B = (_ED_B_X, _ED_B_Y, 1, _ED_B_X * _ED_B_Y % _ED_Q)


def _ed_add(p, q):
    a = (p[1] - p[0]) * (q[1] - q[0]) % _ED_Q
    b = (p[1] + p[0]) * (q[1] + q[0]) % _ED_Q
    c = 2 * p[3] * q[3] * _ED_D % _ED_Q
    d = 2 * p[2] * q[2] % _ED_Q
    e = b - a
    f = d - c
    g = d + c
    h = b + a
    return (e * f % _ED_Q, g * h % _ED_Q, f * g % _ED_Q, e * h % _ED_Q)


def _ed_mul(p, e: int):
    q = (0, 1, 1, 0)
    while e > 0:
        if e & 1:
            q = _ed_add(q, p)
        p = _ed_add(p, p)
        e >>= 1
    return q


def _ed_encode(p) -> bytes:
    zinv = pow(p[2], _ED_Q - 2, _ED_Q)
    x = p[0] * zinv % _ED_Q
    y = p[1] * zinv % _ED_Q
    return (y | ((x & 1) << 255)).to_bytes(32, "little")


def _ed_decode(data: bytes):
    if len(data) != 32:
        raise VerifyError("Ed25519 压缩点必须是 32 字节")
    n = int.from_bytes(data, "little")
    y = n & ((1 << 255) - 1)
    if y >= _ED_Q:
        raise VerifyError("Ed25519 点 y 坐标超出范围")
    x = _ed_xrecover(y, n >> 255)
    return (x, y, 1, x * y % _ED_Q)


def ed25519_verify(pub_key: bytes, msg: bytes, signature: bytes) -> bool:
    if len(pub_key) != 32 or len(signature) != 64:
        return False
    r_bytes = signature[:32]
    s = int.from_bytes(signature[32:], "little")
    if s >= _ED_L:
        return False
    try:
        a_point = _ed_decode(pub_key)
        r_point = _ed_decode(r_bytes)
    except VerifyError:
        return False
    h = int.from_bytes(hashlib.sha512(r_bytes + pub_key + msg).digest(), "little") % _ED_L
    left = _ed_mul(_ED_B, s)
    right = _ed_add(r_point, _ed_mul(a_point, h))
    return _ed_encode(left) == _ed_encode(right)


def _ed25519_public_from_seed(seed: bytes) -> bytes:
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    return _ed_encode(_ed_mul(_ED_B, a))


def _ed25519_sign(seed: bytes, msg: bytes) -> bytes:
    h = hashlib.sha512(seed).digest()
    a = int.from_bytes(h[:32], "little")
    a &= (1 << 254) - 8
    a |= 1 << 254
    prefix = h[32:]
    pub = _ed_encode(_ed_mul(_ED_B, a))
    r = int.from_bytes(hashlib.sha512(prefix + msg).digest(), "little") % _ED_L
    r_bytes = _ed_encode(_ed_mul(_ED_B, r))
    k = int.from_bytes(hashlib.sha512(r_bytes + pub + msg).digest(), "little") % _ED_L
    s = (r + k * a) % _ED_L
    return r_bytes + s.to_bytes(32, "little")


# ---------------- 通用结构与本地核对 ----------------


def sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def local_name(tag: str) -> str:
    if "}" in tag:
        return tag.rsplit("}", 1)[1]
    if ":" in tag:
        return tag.rsplit(":", 1)[1]
    return tag


def child_text(elem: ET.Element, name: str) -> str:
    for child in list(elem):
        if local_name(child.tag) == name and child.text:
            return child.text.strip()
    return ""


def attr_value(elem: ET.Element, name: str) -> str:
    for key, value in elem.attrib.items():
        if local_name(key) == name:
            return value
    return ""


def expected_filenames(version: str) -> Dict[str, List[str]]:
    result: Dict[str, List[str]] = {}
    for target, (_platform, _arch, formats) in TARGET_META.items():
        names = []
        for tag_fmt, _fmt in formats:
            if tag_fmt == "dmg":
                names.append(f"Dajieguo-{version}-macos-{'arm64' if target == 'macos-arm64' else 'x64'}.dmg")
            elif tag_fmt == "zip":
                names.append(f"Dajieguo-{version}-{target}.zip")
            elif tag_fmt == "windows-setup":
                names.append(f"Dajieguo-{version}-windows-x64-setup.exe")
            elif tag_fmt == "deb":
                names.append(f"Dajieguo-{version}-{target}.deb")
            elif tag_fmt == "tar.gz":
                names.append(f"Dajieguo-{version}-{target}.tar.gz")
        result[target] = names
    return result


def download_entry_filename(target_entry: str, version: str) -> str:
    base = {
        "macos-arm64": f"Dajieguo-{version}-macos-arm64.dmg",
        "macos-x64": f"Dajieguo-{version}-macos-x64.dmg",
        "windows-x64": f"Dajieguo-{version}-windows-x64-setup.exe",
        "linux-x64": f"Dajieguo-{version}-linux-x64.tar.gz",
        "linux-arm64": f"Dajieguo-{version}-linux-arm64.tar.gz",
        "linux-x64-deb": f"Dajieguo-{version}-linux-x64.deb",
        "linux-arm64-deb": f"Dajieguo-{version}-linux-arm64.deb",
    }
    if target_entry not in base:
        raise VerifyError(f"未知下载入口：{target_entry}")
    return base[target_entry]


def decode_ed_signature(raw: str) -> bytes:
    if not raw or not raw.strip():
        raise VerifyError("Sparkle edSignature 为空")
    try:
        decoded = base64.b64decode(raw.strip(), validate=True)
    except (binascii.Error, ValueError) as exc:
        raise VerifyError(f"Sparkle edSignature 不是合法 base64：{exc}") from exc
    if len(decoded) != 64:
        raise VerifyError(f"Sparkle Ed25519 签名解码后应为 64 字节，实际 {len(decoded)} 字节")
    return decoded


def check_url_for_version(url: str, version: str, tag: str, expected_name: str) -> None:
    parts = urlsplit(url)
    name = unquote(Path(parts.path).name)
    if name != expected_name:
        raise VerifyError(f"下载/enclosure URL 文件名不匹配：期望 {expected_name}，实际 {name}（{url}）")
    if f"/{tag}/" not in parts.path and f"/{version}/" not in parts.path:
        raise VerifyError(f"下载/enclosure URL 未指向版本 {version} / tag {tag} 路径：{url}")


def parse_appcast_items(xml_text: str) -> List[ET.Element]:
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as exc:
        raise VerifyError(f"appcast XML 无法被解析（Sparkle 将拒绝该 feed）：{exc}") from exc
    if local_name(root.tag) != "rss":
        raise VerifyError(f"appcast 根元素应为 rss，实际 {root.tag}")
    channels = [c for c in list(root) if local_name(c.tag) == "channel"]
    if len(channels) != 1:
        raise VerifyError("appcast 必须恰好包含一个 channel")
    items = [c for c in list(channels[0]) if local_name(c.tag) == "item"]
    if not items:
        raise VerifyError("appcast channel 内没有 item")
    return items


def validate_appcast(
    xml_text: str,
    *,
    version: str,
    tag: str,
    arch: str,
    zip_size: int,
    zip_bytes: Optional[bytes],
    public_key: Optional[bytes],
) -> Dict[str, Any]:
    items = parse_appcast_items(xml_text)
    first = items[0]
    sv = child_text(first, "version")
    short_v = child_text(first, "shortVersionString")
    if sv != version or short_v != version:
        raise VerifyError(
            f"appcast-{arch}.xml 最新条目版本不一致：sparkle:version={sv!r} shortVersionString={short_v!r}，期望 {version}"
        )

    min_sys = child_text(first, "minimumSystemVersion")
    if not re.match(r"^[0-9]+(\.[0-9]+){0,2}$", min_sys):
        raise VerifyError(f"appcast-{arch}.xml minimumSystemVersion 缺失或格式非法：{min_sys!r}")
    min_parts = tuple(int(x) for x in min_sys.split(".")) + (0,) * (3 - min_sys.count(".") - 1)
    if min_parts < (11, 0, 0):
        raise VerifyError(f"appcast-{arch}.xml minimumSystemVersion 低于项目最低 macOS 11：{min_sys}")

    enclosures = [c for c in list(first) if local_name(c.tag) == "enclosure"]
    if len(enclosures) != 1:
        raise VerifyError(f"appcast-{arch}.xml 最新条目必须恰有一个 enclosure，实际 {len(enclosures)}")
    enc = enclosures[0]
    url = enc.attrib.get("url", "")
    length_raw = enc.attrib.get("length", "")
    expected_zip_name = f"Dajieguo-{version}-macos-{arch}.zip"
    check_url_for_version(url, version, tag, expected_zip_name)
    try:
        length = int(length_raw)
    except ValueError as exc:
        raise VerifyError(f"appcast-{arch}.xml enclosure length 非法：{length_raw!r}") from exc
    if length != zip_size:
        raise VerifyError(f"appcast-{arch}.xml length={length} 与实际 zip 大小 {zip_size} 不一致")

    hw_req = child_text(first, "hardwareRequirements")
    arch_aliases = {"arm64", "aarch64"} if arch == "arm64" else {"x64", "x86_64"}
    if hw_req:
        hw_tokens = set(hw_req.replace(",", " ").split())
        if not (hw_tokens & arch_aliases):
            raise VerifyError(f"appcast-{arch}.xml hardwareRequirements={hw_req!r} 与架构 {arch} 不符")
    for elem in [first, enc]:
        spark_arch = attr_value(elem, "arch") if elem is enc else child_text(first, "arch")
        if spark_arch and spark_arch not in arch_aliases:
            raise VerifyError(f"appcast-{arch}.xml sparkle:arch={spark_arch!r} 与架构 {arch} 不符")

    sig_raw = attr_value(enc, "edSignature")
    sig_bytes = decode_ed_signature(sig_raw)

    # 所有历史条目也不得串到另一架构的安装包
    other_arch = "x64" if arch == "arm64" else "arm64"
    for item in items:
        for enc_el in [c for c in list(item) if local_name(c.tag) == "enclosure"]:
            item_url = unquote(urlsplit(enc_el.attrib.get("url", "")).path)
            if f"-macos-{other_arch}." in item_url:
                raise VerifyError(f"appcast-{arch}.xml 中混入 {other_arch} 架构更新包：{item_url}")

    if public_key is not None:
        if zip_bytes is None:
            raise VerifyError(f"缺少 {arch} zip 内容，无法验证 Ed25519 签名")
        if not ed25519_verify(public_key, zip_bytes, sig_bytes):
            raise VerifyError(f"appcast-{arch}.xml 的 edSignature 与公钥/zip 内容验签失败")
    return {"url": url, "length": length, "version": sv, "edSignature": sig_raw}


def load_public_key(path: Optional[Path]) -> Optional[bytes]:
    candidate = path if path is not None else ROOT / "packaging" / "macos" / "sparkle-public-key.txt"
    if not candidate.is_file():
        if path is not None:
            raise VerifyError(f"指定的 Sparkle 公钥文件不存在：{candidate}")
        return None
    try:
        raw = base64.b64decode(candidate.read_text(encoding="utf-8").strip(), validate=True)
    except Exception as exc:
        raise VerifyError(f"Sparkle 公钥 base64 非法：{exc}") from exc
    if len(raw) != 32:
        raise VerifyError(f"Sparkle 公钥应为 32 字节，实际 {len(raw)} 字节")
    return raw


def check_json_structure(
    target: str,
    data: Any,
    version: str,
    tag: str,
    expected_names: List[str],
    require_all_candidates: bool,
) -> None:
    if not isinstance(data, dict):
        raise VerifyError(f"{target}.json 顶层不是对象")
    if data.get("version") != version:
        raise VerifyError(f"{target}.json version={data.get('version')!r}，期望 {version}")
    platform, arch = TARGET_META[target][0], TARGET_META[target][1]
    if data.get("platform") != platform or data.get("arch") != arch:
        raise VerifyError(f"{target}.json platform/arch={data.get('platform')}/{data.get('arch')} 与 {target} 不符")
    packages = data.get("packages")
    if not isinstance(packages, list) or not packages:
        raise VerifyError(f"{target}.json packages 为空")
    seen: set[str] = set()
    for pkg in packages:
        if not isinstance(pkg, dict):
            raise VerifyError(f"{target}.json package 条目不是对象")
        name = str(pkg.get("name") or "")
        if name not in expected_names or name in seen:
            raise VerifyError(f"{target}.json 含意外或重复文件名：{name!r}")
        seen.add(name)
        if pkg.get("arch") != arch or pkg.get("size", 0) <= 0:
            raise VerifyError(f"{target}.json 包 {name} arch/size 非法")
        sha = str(pkg.get("sha256") or "")
        if not re.match(r"^[0-9a-f]{64}$", sha):
            raise VerifyError(f"{target}.json 包 {name} sha256 格式非法")
        check_url_for_version(str(pkg.get("url") or ""), version, tag, name)
    if require_all_candidates:
        missing = set(expected_names) - seen
        if missing:
            raise VerifyError(f"{target}.json 缺少候选安装包条目：{sorted(missing)}")


def parse_sha256sums(text: str) -> Dict[str, str]:
    result: Dict[str, str] = {}
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        m = re.match(r"^([0-9a-fA-F]{64})\s+\*?(.+)$", line)
        if not m:
            raise VerifyError(f"SHA256SUMS.txt 行格式非法：{line!r}")
        result[m.group(2)] = m.group(1).lower()
    return result


def verify_packages_only(directory: Path, version: str) -> List[str]:
    if not directory.is_dir():
        raise VerifyError(f"本地产物目录不存在：{directory}")
    actual_files = {p.name for p in directory.iterdir() if p.is_file()}
    forbidden = sorted(n for n in actual_files if n.endswith(".json") or n.startswith("appcast-") or n.endswith(".sparkle-ed-sig"))
    if forbidden:
        raise VerifyError(f"manual 构建目录不得包含正式 feed 或签名辅助文件：{forbidden}")
    expected_pkgs = {n for names in expected_filenames(version).values() for n in names}
    missing = sorted(expected_pkgs - actual_files)
    if missing:
        raise VerifyError(f"manual 构建缺少安装包：{missing}")
    sums_path = directory / "SHA256SUMS.txt"
    if not sums_path.is_file():
        raise VerifyError("缺少 SHA256SUMS.txt")
    sums = parse_sha256sums(sums_path.read_text(encoding="utf-8"))
    for name in sorted(actual_files - {"SHA256SUMS.txt"}):
        digest, _ = sha256_file(directory / name)
        if sums.get(name) != digest:
            raise VerifyError(f"SHA256SUMS.txt 中 {name} 摘要与实际文件不一致")
    return [f"manual 本地安装包核对通过：{len(expected_pkgs)} 个安装包且无正式 feed（{version}）"]


def verify_local_dir(
    directory: Path,
    version: str,
    tag: Optional[str] = None,
    public_key_path: Optional[Path] = None,
    require_all_candidates: bool = True,
) -> List[str]:
    tag = tag or f"v{version}"
    if not directory.is_dir():
        raise VerifyError(f"本地产物目录不存在：{directory}")
    public_key = load_public_key(public_key_path)
    names_by_target = expected_filenames(version)
    messages: List[str] = []

    feed_files = {f"{t}.json" for t in TARGET_META} | {f"appcast-{a}.xml" for a in ("arm64", "x64")}
    expected_all = set().union(*(set(v) for v in names_by_target.values())) | feed_files | {"SHA256SUMS.txt"}
    actual_files = {p.name for p in directory.iterdir() if p.is_file()}
    stray_aux = [n for n in actual_files if n.endswith(".sparkle-ed-sig")]
    if stray_aux:
        raise VerifyError(f"产物目录仍残留未分离的签名辅助文件：{stray_aux}")
    if require_all_candidates:
        missing = sorted(expected_all - actual_files)
        if missing:
            raise VerifyError(f"本地产物缺少必需文件：{missing}")

    sums_path = directory / "SHA256SUMS.txt"
    if not sums_path.is_file():
        raise VerifyError("缺少 SHA256SUMS.txt")
    sums = parse_sha256sums(sums_path.read_text(encoding="utf-8"))
    local_sha: Dict[str, str] = {}
    for name in sorted(actual_files - {"SHA256SUMS.txt"}):
        digest, size = sha256_file(directory / name)
        local_sha[name] = digest
        if sums.get(name) != digest:
            raise VerifyError(f"SHA256SUMS.txt 中 {name} 摘要与实际文件不一致")

    mac_zips: Dict[str, tuple[int, bytes, str]] = {}
    for arch in ("arm64", "x64"):
        zip_name = f"Dajieguo-{version}-macos-{arch}.zip"
        zip_path = directory / zip_name
        if zip_path.is_file():
            data = zip_path.read_bytes()
            mac_zips[arch] = (len(data), data, hashlib.sha256(data).hexdigest())

    for target in TARGET_META:
        json_path = directory / f"{target}.json"
        if not json_path.is_file():
            raise VerifyError(f"缺少 {json_path.name}")
        data = json.loads(json_path.read_text(encoding="utf-8"))
        check_json_structure(target, data, version, tag, names_by_target[target], require_all_candidates)
        for pkg in data["packages"]:
            name = pkg["name"]
            fpath = directory / name
            if not fpath.is_file():
                raise VerifyError(f"{target}.json 引用的包不存在：{name}")
            digest, size = sha256_file(fpath)
            if size != int(pkg["size"]):
                raise VerifyError(f"{target}.json 包 {name} size={pkg['size']} 与实际 {size} 不符")
            if pkg["sha256"].lower() != digest:
                raise VerifyError(f"{target}.json 包 {name} SHA-256 与实际文件不符")

    for arch in ("arm64", "x64"):
        xml_path = directory / f"appcast-{arch}.xml"
        if not xml_path.is_file():
            raise VerifyError(f"缺少 {xml_path.name}")
        if arch not in mac_zips:
            raise VerifyError(f"缺少 {arch} Sparkle zip 更新包")
        zip_size, zip_bytes, zip_sha = mac_zips[arch]
        validate_appcast(
            xml_path.read_text(encoding="utf-8"),
            version=version,
            tag=tag,
            arch=arch,
            zip_size=zip_size,
            zip_bytes=zip_bytes,
            public_key=public_key,
        )
        messages.append(f"appcast-{arch}.xml OK（{version}，zip sha256={zip_sha[:12]}…）")
    messages.append(f"本地目录核对通过：{directory}（{len(actual_files)} 个文件，{version}）")
    return messages


# ---------------- 匿名线上核对 ----------------


def extract_tag_from_urls(urls: List[str]) -> Optional[str]:
    for u in urls:
        m = re.search(r"/releases/tag/([^/?#]+)", u)
        if m:
            return unquote(m.group(1))
    return None


def assert_chain_release_consistency(urls: List[str], release_tags: List[str], tag: str) -> None:
    for seen_tag in release_tags:
        if seen_tag != tag:
            raise VerifyError(f"响应 X-Release-Tag={seen_tag} 与期望 {tag} 不一致（代理回退或指向其它 Release）")
    for u in urls:
        m = re.search(r"/releases/download/([^/]+)/", u)
        if m and unquote(m.group(1)) != tag:
            raise VerifyError(f"下载链指向了其它 tag {unquote(m.group(1))}（期望 {tag}）：{u}")


def verify_online(
    *,
    version: str,
    tag: Optional[str] = None,
    channel: str = "release",
    site_base: str = "https://dajieguo.dev",
    github_base: str = "https://github.com/dajieguo-dev/dajieguo",
    api_base: str = "https://api.github.com",
    repo: str = "dajieguo-dev/dajieguo",
    public_key_path: Optional[Path] = None,
    timeout: float = 60.0,
) -> List[str]:
    tag = tag or f"v{version}"
    site_base = site_base.rstrip("/")
    github_base = github_base.rstrip("/")
    fetcher = HttpFetcher(timeout=timeout)
    public_key = load_public_key(public_key_path)
    messages: List[str] = []

    # GitHub 正式 latest（GitHub 自动忽略 draft 与 prerelease）
    latest_resp, latest_handler, _headers = fetcher._open(f"{github_base}/releases/latest", "GET")
    try:
        latest_urls = list(latest_handler.locations) + [latest_resp.geturl()]
        latest_code = latest_resp.getcode()
        latest_tag = extract_tag_from_urls(latest_urls)
    finally:
        latest_resp.close()

    if channel == "manual":
        data, _final, _locs, _h = fetcher.get_text(f"{api_base}/repos/{repo}/releases/tags/{tag}")
        rel = json.loads(data)
        if rel.get("tag_name") != tag or rel.get("draft") is not False or rel.get("prerelease") is not True:
            raise VerifyError(f"manual Release {tag} 状态不符（draft/prerelease/tag_name）：{rel.get('draft')}/{rel.get('prerelease')}")
        assets = rel.get("assets") or []
        if not assets:
            raise VerifyError(f"manual Release {tag} 没有可下载附件")
        if latest_tag == tag:
            raise VerifyError(f"manual 构建 {tag} 竟成为 GitHub releases/latest")
        for arch in ("arm64", "x64"):
            xml_text, _f, _l, headers = fetcher.get_text(f"{site_base}/releases/appcast-{arch}.xml")
            first = parse_appcast_items(xml_text)[0]
            tag_hdr = headers.get("X-Release-Tag")
            if tag_hdr and tag_hdr == tag:
                raise VerifyError(f"manual 构建泄漏到了正式 appcast-{arch}.xml（X-Release-Tag={tag_hdr}）")
            for item in parse_appcast_items(xml_text):
                for el in list(item):
                    if local_name(el.tag) == "enclosure":
                        m = re.search(r"/releases/download/([^/]+)/", el.attrib.get("url", ""))
                        if m and unquote(m.group(1)) == tag:
                            raise VerifyError(f"manual 构建更新包 URL 泄漏到了正式 appcast-{arch}.xml")
        messages.append(f"manual prerelease 线上核对通过：{tag} 已公开且未影响 GitHub latest（{latest_tag}）与正式 appcast")
        return messages

    if latest_code != 200 or latest_tag != tag:
        raise VerifyError(f"GitHub releases/latest 指向 {latest_tag}（HTTP {latest_code}），期望 {tag}")

    sums_text, _sum_final, _sum_locs, _sum_headers = fetcher.get_text(f"{site_base}/releases/SHA256SUMS.txt")
    sums = parse_sha256sums(sums_text)
    names_by_target = expected_filenames(version)
    meta_cache: Dict[str, tuple[int, str]] = {}
    bytes_cache: Dict[str, bytes] = {}

    def fetch_package(url: str, name: str, keep_bytes: bool = False) -> tuple[int, str]:
        if url in meta_cache and (not keep_bytes or url in bytes_cache):
            return meta_cache[url]
        resp, handler, _rh = fetcher._open(url, "GET")
        digest = hashlib.sha256()
        size = 0
        buf = bytearray() if keep_bytes else None
        try:
            if resp.getcode() != 200:
                raise VerifyError(f"资产 {name} 下载返回 HTTP {resp.getcode()}")
            while True:
                chunk = resp.read(1024 * 1024)
                if not chunk:
                    break
                digest.update(chunk)
                size += len(chunk)
                if buf is not None:
                    buf.extend(chunk)
            chain = list(handler.locations) + [resp.geturl()]
            rel_tags = list(handler.release_tags)
        finally:
            resp.close()
        assert_chain_release_consistency(chain, rel_tags, tag)
        result = (size, digest.hexdigest())
        meta_cache[url] = result
        if buf is not None:
            bytes_cache[url] = bytes(buf)
        return result

    # 先核对全部元数据（秒级暴露陈旧 appcast / 错版本 JSON），再下载大文件核对流摘要
    json_data: Dict[str, dict] = {}
    for target in TARGET_META:
        text, _final, _locs, headers = fetcher.get_text(f"{site_base}/releases/{target}.json")
        tag_header = headers.get("X-Release-Tag")
        if tag_header and tag_header != tag:
            raise VerifyError(f"{target}.json 来自错误 Release tag：{tag_header}（期望 {tag}）")
        data = json.loads(text)
        check_json_structure(target, data, version, tag, names_by_target[target], require_all_candidates=False)
        json_data[target] = data

    appcast_xmls: Dict[str, str] = {}
    for arch in ("arm64", "x64"):
        text, _final, _locs, headers = fetcher.get_text(f"{site_base}/releases/appcast-{arch}.xml")
        tag_header = headers.get("X-Release-Tag")
        if tag_header and tag_header != tag:
            raise VerifyError(f"appcast-{arch}.xml 来自错误 Release tag：{tag_header}（期望 {tag}）")
        first = parse_appcast_items(text)[0]
        sv = child_text(first, "version")
        short_v = child_text(first, "shortVersionString")
        if sv != version or short_v != version:
            raise VerifyError(
                f"appcast-{arch}.xml 最新条目版本不一致：sparkle:version={sv!r} shortVersionString={short_v!r}，期望 {version}"
            )
        appcast_xmls[arch] = text

    for target, data in json_data.items():
        for pkg in data["packages"]:
            name = pkg["name"]
            keep = name.endswith(".zip") and "-macos-" in name
            size, digest_hex = fetch_package(pkg["url"], name, keep_bytes=keep)
            if size != int(pkg["size"]):
                raise VerifyError(f"线上包 {name} 大小 {size} 与 {target}.json 的 {pkg['size']} 不符")
            if digest_hex != pkg["sha256"].lower():
                raise VerifyError(f"线上包 {name} SHA-256 与 {target}.json 不符（可能被覆盖或摘要错误）")
            if sums.get(name) != digest_hex:
                raise VerifyError(f"线上包 {name} SHA-256 与 SHA256SUMS.txt 不一致")

    for arch in ("arm64", "x64"):
        text = appcast_xmls[arch]
        first = parse_appcast_items(text)[0]
        enclosures = [c for c in list(first) if local_name(c.tag) == "enclosure"]
        if len(enclosures) != 1:
            raise VerifyError(f"appcast-{arch}.xml 最新条目 enclosure 数量异常")
        enc_url = enclosures[0].attrib.get("url", "")
        expected_zip = f"Dajieguo-{version}-macos-{arch}.zip"
        check_url_for_version(enc_url, version, tag, expected_zip)
        zip_size, zip_sha = fetch_package(enc_url, expected_zip, keep_bytes=True)
        if sums.get(expected_zip) != zip_sha:
            raise VerifyError(f"appcast enclosure zip {expected_zip} SHA-256 与 SHA256SUMS.txt 不一致")
        validate_appcast(
            text,
            version=version,
            tag=tag,
            arch=arch,
            zip_size=zip_size,
            zip_bytes=bytes_cache[enc_url],
            public_key=public_key,
        )
        messages.append(f"appcast-{arch}.xml OK（最新 {version}、length、架构、Ed25519 签名均通过）")

    for entry in SEVEN_DOWNLOADS:
        url = f"{site_base}/download/{entry}"
        code, final_url, locs, rel_tags, resp_headers = fetcher.check_download_entry(url)
        if code != 200:
            raise VerifyError(f"/download/{entry} 返回 HTTP {code}，期望 200")
        expected_name = download_entry_filename(entry, version)
        chain = locs + [final_url]
        assert_chain_release_consistency(chain, rel_tags, tag)
        if not locs:
            # Worker 直接回传安装包时，最终 URL 不含版本或文件名。用来源 tag 和附件头核对。
            matched = (
                resp_headers.get("X-Release-Source") == "github"
                and resp_headers.get("X-Release-Tag") == tag
                and resp_headers.get_filename() == expected_name
            )
        else:
            matched = any(
                unquote(Path(urlsplit(candidate).path).name) == expected_name
                and (f"/{tag}/" in urlsplit(candidate).path or f"/{version}/" in urlsplit(candidate).path)
                for candidate in chain
            )
        if not matched:
            raise VerifyError(f"/download/{entry} 未落到版本 {tag} 的 {expected_name}，链路：{chain}")
        messages.append(f"/download/{entry} OK -> {expected_name}")

    return messages


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--local-dir", type=Path, help="离线核对本地产物目录")
    mode.add_argument("--online", action="store_true", help="匿名核对线上源")
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", default=None)
    parser.add_argument("--channel", choices=["release", "manual"], default="release")
    parser.add_argument("--public-key", type=Path, default=None)
    parser.add_argument("--packages-only", action="store_true", help="manual 模式：只核对安装包与 SHA256SUMS，拒绝正式 feed")
    parser.add_argument("--compare-dir", type=Path, default=None, help="与另一目录逐文件比对 SHA-256（防上传内容漂移）")
    parser.add_argument("--site-base", default=os.environ.get("DJG_SITE_BASE", "https://dajieguo.dev"))
    parser.add_argument("--github-base", default=None)
    parser.add_argument("--api-base", default="https://api.github.com")
    parser.add_argument("--repo", default="dajieguo-dev/dajieguo")
    parser.add_argument("--timeout", type=float, default=60.0)
    args = parser.parse_args(argv)
    tag = args.tag or f"v{args.version}"
    github_base = args.github_base or f"https://github.com/{args.repo}"

    try:
        if args.local_dir is not None:
            if args.packages_only:
                messages = verify_packages_only(args.local_dir, args.version)
            else:
                messages = verify_local_dir(args.local_dir, args.version, tag=tag, public_key_path=args.public_key)
            if args.compare_dir is not None:
                other = args.compare_dir
                left = {p.name: sha256_file(p)[0] for p in args.local_dir.iterdir() if p.is_file()}
                right = {p.name: sha256_file(p)[0] for p in other.iterdir() if p.is_file()}
                if left != right:
                    diff_keys = sorted(k for k in set(left) | set(right) if left.get(k) != right.get(k))
                    raise VerifyError(f"目录间文件清单或哈希不一致，差异文件：{diff_keys[:10]}")
                messages.append("目录间文件清单与逐字节哈希一致")
        else:
            messages = verify_online(
                version=args.version,
                tag=tag,
                channel=args.channel,
                site_base=args.site_base,
                github_base=github_base,
                api_base=args.api_base,
                repo=args.repo,
                public_key_path=args.public_key,
                timeout=args.timeout,
            )
    except (VerifyError, ValueError, KeyError, json.JSONDecodeError, ET.ParseError) as exc:
        print(f"error: 发布验收失败：{exc}", file=sys.stderr)
        return 1
    for line in messages:
        print(f"==> {line}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
