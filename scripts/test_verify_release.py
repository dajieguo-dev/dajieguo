#!/usr/bin/env python3
"""verify_release 单元测试：本地 http.server mock 302、陈旧 appcast、串架构与覆盖篡改。"""

from __future__ import annotations

import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import tempfile
import threading
import unittest
from urllib.parse import unquote
import xml.etree.ElementTree as ET

import verify_release as vr

VERSION = "0.25.9"
TAG = f"v{VERSION}"
SEED = bytes(range(32))


def base64_sig(data: bytes) -> str:
    return base64.b64encode(vr._ed25519_sign(SEED, data)).decode("ascii")


def build_bundle(dest: Path, version: str = VERSION) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    sig_dir = dest / "sigs"
    sig_dir.mkdir()
    assets_dir = dest / "assets"
    assets_dir.mkdir()
    for names in vr.expected_filenames(version).values():
        for name in names:
            (assets_dir / name).write_bytes(f"fixture-bytes:{name}\n".encode("utf-8") * 32)
    pub = vr._ed25519_public_from_seed(SEED)
    (sig_dir / "pubkey.txt").write_text(base64.b64encode(pub).decode("ascii") + "\n", encoding="utf-8")

    import importlib.util
    import sys

    gen_path = Path(__file__).resolve().parent / "generate-release-feeds.py"
    spec = importlib.util.spec_from_file_location("generate_release_feeds", gen_path)
    mod = importlib.util.module_from_spec(spec)
    assert spec and spec.loader
    spec.loader.exec_module(mod)

    for arch in ("arm64", "x64"):
        zip_name = f"Dajieguo-{version}-macos-{arch}.zip"
        data = (assets_dir / zip_name).read_bytes()
        (sig_dir / f"Dajieguo-{version}-macos-{arch}.sparkle-ed-sig").write_text(base64_sig(data) + "\n")

    old_argv = sys.argv
    try:
        sys.argv = [
            str(gen_path),
            "--version",
            version,
            "--tag",
            f"v{version}",
            "--assets-dir",
            str(assets_dir),
            "--download-base",
            f"https://download.example.test/dajieguo/{version}",
            "--sparkle-sig-dir",
            str(sig_dir),
            "--macos-min-version",
            "11.0",
        ]
        mod.main()
    finally:
        sys.argv = old_argv
    for f in assets_dir.iterdir():
        shutil.copy(f, dest / f.name)
    refresh_sums(dest)


def refresh_sums(directory: Path) -> None:
    lines = []
    for p in sorted(directory.iterdir()):
        if p.is_file() and p.name != "SHA256SUMS.txt" and p.suffix not in (".xml",):
            if p.name.endswith(".sparkle-ed-sig"):
                continue
            lines.append(f"{vr.sha256_file(p)[0]}  {p.name}")
    for name in sorted(p.name for p in directory.iterdir() if p.is_file() and (p.suffix in (".json", ".xml"))):
        digest, _ = vr.sha256_file(directory / name)
        lines.append(f"{digest}  {name}")
    lines.sort(key=lambda s: s.split("  ", 1)[1])
    (directory / "SHA256SUMS.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")


class MockState:
    def __init__(self, bundle: Path, origin: str, github_base: str) -> None:
        self.bundle = bundle
        self.origin = origin
        self.github_base = github_base
        self.overrides = {}  # path -> (status, headers, body)
        self.asset_overrides = {}  # filename -> bytes
        self.auth_headers = []
        self.manual_release = None


class MockHandler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        state: MockState = self.server.state  # type: ignore[attr-defined]
        path = unquote(self.path.split("?", 1)[0])
        for key in ("Cookie", "Authorization"):
            if self.headers.get(key):
                state.auth_headers.append((key, self.headers.get(key)))

        override_key = "/releases/latest" if path.endswith("/releases/latest") else path
        if override_key in state.overrides:
            status, headers, body = state.overrides[override_key]
            self.send_response(status)
            for k, v in headers.items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        def reply(status, body=b"", headers=None):
            self.send_response(status)
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

        if path.endswith("/releases/latest"):
            reply(302, headers={"Location": f"{state.github_base}/releases/tag/{TAG}"})
            return
        if path.startswith("/gh/") and "/releases/tag/" in path:
            reply(200, b"release page")
            return
        if "/releases/download/" in path:
            filename = path.rsplit("/", 1)[-1]
            tag_part = path.split("/releases/download/", 1)[1].split("/", 1)[0]
            if tag_part != TAG:
                # 模拟旧 tag 也有同名格式文件，大小可能与新版不同
                old_name = filename.replace(VERSION, "0.25.7")
                reply(200, f"old-asset:{old_name}".encode())
                return
            asset = state.asset_overrides.get(filename, (state.bundle / filename).read_bytes() if (state.bundle / filename).is_file() else b"missing")
            reply(200, asset, {"Content-Type": "application/octet-stream"})
            return
        if path.startswith("/dajieguo/"):
            parts = path.strip("/").split("/")
            if len(parts) == 3:
                reply(302, headers={"Location": f"{state.github_base}/releases/download/v{parts[1]}/{parts[2]}"})
                return
        if path.startswith("/releases/") and path != "/releases/latest":
            fname = path[len("/releases/"):]
            fpath = state.bundle / fname
            if fpath.is_file():
                headers = {"Content-Type": "application/xml" if fname.endswith(".xml") else "application/json"}
                if fname.endswith(".txt"):
                    headers["Content-Type"] = "text/plain"
                headers["X-Release-Tag"] = TAG
                reply(200, fpath.read_bytes(), headers)
            else:
                # 模拟旧站回退内容
                reply(200, b'{"version":"0.23.0"}', {"Content-Type": "application/json", "X-Release-Source": "origin-fallback"})
            return
        if path.startswith("/download/"):
            entry = path[len("/download/"):]
            if entry in vr.SEVEN_DOWNLOADS:
                fname = vr.download_entry_filename(entry, VERSION)
                reply(302, headers={"Location": f"{state.github_base}/releases/download/{TAG}/{fname}", "X-Release-Tag": TAG})
            else:
                reply(404)
            return
        if path.startswith("/api/repos/") and "/releases/tags/" in path:
            if state.manual_release is not None:
                reply(200, json.dumps(state.manual_release).encode(), {"Content-Type": "application/json"})
            else:
                reply(404)
            return
        reply(404)


class VerifyReleaseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.tmp_root = tempfile.TemporaryDirectory()
        cls.bundle = Path(cls.tmp_root.name) / "bundle"
        build_bundle(cls.bundle)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.tmp_root.cleanup()

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.work = Path(self.tmp.name) / "assets"
        shutil.copytree(self.bundle, self.work)
        self.origin_holder = {}
        self.state = MockState(self.work, "", "")
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), MockHandler)
        origin = f"http://127.0.0.1:{self.server.server_port}"
        self.state.origin = origin
        self.state.github_base = f"{origin}/gh/dajieguo-dev/dajieguo"
        self.server.state = self.state  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.origin = origin
        for f in self.work.iterdir():
            if f.suffix in (".json", ".xml"):
                f.write_text(f.read_text(encoding="utf-8").replace("https://download.example.test", self.origin), encoding="utf-8")
        refresh_sums(self.work)
        self.external_pubkey = Path(self.tmp.name) / "sparkle-pubkey.txt"
        shutil.copy(self.bundle / "sigs" / "pubkey.txt", self.external_pubkey)

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        self.tmp.cleanup()

    def local_verify(self):
        return vr.verify_local_dir(self.work, VERSION, tag=TAG, public_key_path=self.external_pubkey)

    def online_verify(self, **kw):
        params = dict(
            version=VERSION,
            tag=TAG,
            site_base=self.origin,
            github_base=self.state.github_base,
            api_base=f"{self.origin}/api",
            repo="dajieguo-dev/dajieguo",
            public_key_path=self.external_pubkey,
            timeout=5,
        )
        params.update(kw)
        return vr.verify_online(**params)

    def rewrite_xml(self, name: str, fn) -> None:
        p = self.work / name
        text = p.read_text(encoding="utf-8")
        ET.register_namespace("sparkle", vr.SPARKLE_NS)
        root = ET.fromstring(text)
        fn(root)
        p.write_text(ET.tostring(root, encoding="unicode", xml_declaration=True), encoding="utf-8")
        refresh_sums(self.work)

    def test_happy_path_local_and_online_302_and_anonymous(self) -> None:
        msgs = self.local_verify()
        self.assertTrue(any("本地目录核对通过" in m for m in msgs))
        online = self.online_verify()
        self.assertTrue(any("/download/linux-arm64-deb OK" in m for m in online))
        self.assertEqual(self.state.auth_headers, [])

    def test_download_entry_accepts_direct_worker_response_for_current_tag(self) -> None:
        path = "/download/macos-arm64"
        name = vr.download_entry_filename("macos-arm64", VERSION)
        headers = {
            "Content-Disposition": f'attachment; filename="{name}"',
            "X-Release-Source": "github",
            "X-Release-Tag": TAG,
        }
        self.state.overrides[path] = (200, headers, b"package")
        self.assertTrue(any(f"{path} OK" in m for m in self.online_verify()))
        self.state.overrides[path] = (200, dict(headers, **{"X-Release-Tag": "v0.25.7"}), b"old package")
        with self.assertRaises(vr.VerifyError):
            self.online_verify()

    def test_download_302_chain_is_followed(self) -> None:
        code, final, locs, _tags, _h = vr.HttpFetcher().check_download_entry(f"{self.origin}/download/macos-arm64")
        self.assertEqual(code, 200)
        self.assertTrue(locs and "/releases/download/v0.25.9/" in locs[0])

    def test_stale_appcast_0_23_0_rejected_online_and_local(self) -> None:
        old_dir = Path(self.tmp.name) / "old"
        build_bundle(old_dir, "0.23.0")
        (self.work / "appcast-arm64.xml").write_text((old_dir / "appcast-arm64.xml").read_text(encoding="utf-8"))
        refresh_sums(self.work)
        with self.assertRaises(vr.VerifyError) as ctx:
            self.local_verify()
        self.assertIn("0.23.0", str(ctx.exception))
        with self.assertRaises(vr.VerifyError) as ctx2:
            self.online_verify()
        self.assertIn("0.23.0", str(ctx2.exception))

    def test_missing_or_wrong_length_ed_signature(self) -> None:
        self.rewrite_xml("appcast-x64.xml", lambda r: [e.attrib.pop(next(k for k in e.attrib if k.endswith("edSignature"))) for item in r.iter() if item.tag.endswith("item") for e in item if e.tag.endswith("enclosure")])
        with self.assertRaises(vr.VerifyError) as ctx:
            self.local_verify()
        self.assertIn("edSignature", str(ctx.exception))

        self.setUp_fresh_dir()
        short_sig = base64.b64encode(b"short").decode()
        self.rewrite_xml("appcast-arm64.xml", lambda r: [e.set(next(k for k in e.attrib if k.endswith("edSignature")), short_sig) for item in r.iter() if item.tag.endswith("item") for e in item if e.tag.endswith("enclosure")])
        with self.assertRaises(vr.VerifyError) as ctx2:
            self.local_verify()
        self.assertIn("64", str(ctx2.exception))

    def setUp_fresh_dir(self) -> None:
        shutil.rmtree(self.work)
        shutil.copytree(self.bundle, self.work)
        for f in self.work.iterdir():
            if f.suffix in (".json", ".xml"):
                f.write_text(f.read_text(encoding="utf-8").replace("https://download.example.test", self.origin), encoding="utf-8")
        refresh_sums(self.work)

    def test_tampered_but_wellformed_signature_rejected_by_crypto(self) -> None:
        bogus = base64.b64encode(bytes([1]) * 64).decode()
        self.rewrite_xml("appcast-arm64.xml", lambda r: [e.set(next(k for k in e.attrib if k.endswith("edSignature")), bogus) for item in r.iter() if item.tag.endswith("item") for e in item if e.tag.endswith("enclosure")])
        with self.assertRaises(vr.VerifyError) as ctx:
            self.local_verify()
        self.assertIn("验签失败", str(ctx.exception))

    def test_cross_arch_enclosure_and_hardware_requirements(self) -> None:
        def cross_enc(root):
            for item in root.iter():
                if item.tag.endswith("item"):
                    for e in item:
                        if e.tag.endswith("enclosure"):
                            e.set("url", e.attrib["url"].replace("macos-arm64.zip", "macos-x64.zip"))
                    break

        self.rewrite_xml("appcast-arm64.xml", cross_enc)
        with self.assertRaises(vr.VerifyError):
            self.local_verify()

        self.setUp_fresh_dir()
        self.rewrite_xml("appcast-arm64.xml", lambda r: [setattr(c, "text", "x86_64") for i in r.iter() if i.tag.endswith("item") for c in i if c.tag.endswith("hardwareRequirements")])
        with self.assertRaises(vr.VerifyError) as ctx:
            self.local_verify()
        self.assertIn("hardwareRequirements", str(ctx.exception))
        with self.assertRaises(vr.VerifyError) as ctx2:
            self.online_verify()
        self.assertIn("hardwareRequirements", str(ctx2.exception))

    def test_minimum_system_version_missing(self) -> None:
        self.rewrite_xml("appcast-x64.xml", lambda r: [i.remove(c) for i in r.iter() if i.tag.endswith("item") for c in list(i) if c.tag.endswith("minimumSystemVersion")])
        with self.assertRaises(vr.VerifyError) as ctx:
            self.local_verify()
        self.assertIn("minimumSystemVersion", str(ctx.exception))

    def test_json_version_and_sha256_mismatch(self) -> None:
        p = self.work / "linux-x64.json"
        data = json.loads(p.read_text(encoding="utf-8"))
        data["version"] = "0.25.8"
        p.write_text(json.dumps(data), encoding="utf-8")
        refresh_sums(self.work)
        with self.assertRaises(vr.VerifyError) as ctx:
            self.online_verify()
        self.assertIn("version", str(ctx.exception))

        self.setUp_fresh_dir()
        p = self.work / "linux-x64.json"
        data = json.loads(p.read_text(encoding="utf-8"))
        data["packages"][0]["sha256"] = "0" * 64
        p.write_text(json.dumps(data), encoding="utf-8")
        refresh_sums(self.work)
        with self.assertRaises(vr.VerifyError) as ctx2:
            self.online_verify()
        self.assertIn("SHA-256", str(ctx2.exception))

    def test_remote_asset_overwritten_same_size_different_bytes(self) -> None:
        name = f"Dajieguo-{VERSION}-linux-x64.deb"
        original = (self.work / name).read_bytes()
        self.state.asset_overrides[name] = bytes([b ^ 0xFF for b in original])
        with self.assertRaises(vr.VerifyError) as ctx:
            self.online_verify()
        self.assertIn("SHA-256", str(ctx.exception))

    def test_download_entry_redirects_to_old_version_or_fails(self) -> None:
        self.state.overrides["/download/linux-x64-deb"] = (
            302,
            {"Location": f"{self.state.github_base}/releases/download/v0.25.7/Dajieguo-{VERSION}-linux-x64.deb", "X-Release-Tag": "v0.25.7"},
            b"",
        )
        with self.assertRaises(vr.VerifyError):
            self.online_verify()

        self.state.overrides["/download/windows-x64"] = (200, {"Content-Type": "text/html"}, b"<html>old page</html>")
        with self.assertRaises(vr.VerifyError):
            self.online_verify()

    def test_wrong_latest_tag_rejected(self) -> None:
        self.state.overrides["/releases/latest"] = (302, {"Location": f"{self.state.github_base}/releases/tag/v0.25.8"}, b"")
        with self.assertRaises(vr.VerifyError) as ctx:
            self.online_verify()
        self.assertIn("releases/latest", str(ctx.exception))

    def test_packages_only_manual_local_mode(self) -> None:
        manual_dir = Path(self.tmp.name) / "manual-pkgs"
        manual_dir.mkdir()
        for names in vr.expected_filenames(VERSION).values():
            for name in names:
                shutil.copy(self.work / name, manual_dir / name)
        refresh_sums(manual_dir)
        msgs = vr.verify_packages_only(manual_dir, VERSION)
        self.assertTrue(msgs)
        rc = vr.main(["--local-dir", str(manual_dir), "--version", VERSION, "--packages-only"])
        self.assertEqual(rc, 0)
        # 放入正式 JSON 或缺安装包时必须失败
        (manual_dir / "macos-arm64.json").write_text("{}", encoding="utf-8")
        with self.assertRaises(vr.VerifyError):
            vr.verify_packages_only(manual_dir, VERSION)

    def test_compare_dir_catches_overwrite_before_publish(self) -> None:
        copy_dir = Path(self.tmp.name) / "copy"
        shutil.copytree(self.work, copy_dir)
        rc = vr.main(["--local-dir", str(self.work), "--compare-dir", str(copy_dir), "--version", VERSION, "--public-key", str(self.external_pubkey)])
        self.assertEqual(rc, 0)
        (copy_dir / f"Dajieguo-{VERSION}-macos-x64.zip").write_bytes(b"tampered")
        rc2 = vr.main(["--local-dir", str(self.work), "--compare-dir", str(copy_dir), "--version", VERSION, "--public-key", str(self.external_pubkey)])
        self.assertEqual(rc2, 1)

    def test_manual_online_mode_does_not_touch_latest_or_appcasts(self) -> None:
        manual_tag = "v0.25.10-manual.abcdef1"
        self.state.manual_release = {"tag_name": manual_tag, "draft": False, "prerelease": True, "assets": [{"name": "pkg.dmg"}]}
        msgs = vr.verify_online(
            version="0.25.10",
            tag=manual_tag,
            channel="manual",
            site_base=self.origin,
            github_base=self.state.github_base,
            api_base=f"{self.origin}/api",
            public_key_path=self.external_pubkey,
            timeout=5,
        )
        self.assertTrue(msgs)
        self.state.overrides["/releases/latest"] = (302, {"Location": f"{self.state.github_base}/releases/tag/{manual_tag}"}, b"")
        with self.assertRaises(vr.VerifyError):
            vr.verify_online(
                version="0.25.10",
                tag=manual_tag,
                channel="manual",
                site_base=self.origin,
                github_base=self.state.github_base,
                api_base=f"{self.origin}/api",
                public_key_path=self.external_pubkey,
                timeout=5,
            )


if __name__ == "__main__":
    unittest.main()
