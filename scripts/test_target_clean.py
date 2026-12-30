#!/usr/bin/env python3
"""target_clean 单元测试（用合成小目录，不触碰真实 target）。"""

from __future__ import annotations

import argparse
import json
import os
import tempfile
import time
import unittest
from pathlib import Path

import target_clean as tc


def make_args(**overrides) -> argparse.Namespace:
    base = dict(
        target_dir="",
        max_gb=30.0,
        low_watermark=0.85,
        keep_hours=4.0,
        protect_minutes=60.0,
        keep_variants=2,
        legacy_min_age_hours=6.0,
        incremental_max_gb=8.0,
        incremental_keep_variants=3,
        incremental_max_age_hours=72.0,
        live_json=None,
        protect=[],
        evict_live_over_cap=False,
        dry_run=False,
        auto=True,
    )
    base.update(overrides)
    return argparse.Namespace(**base)


def set_tree_mtime(path: Path, mtime: float) -> None:
    for dp, dns, fns in os.walk(path):
        for f in fns:
            os.utime(os.path.join(dp, f), (mtime, mtime))
        for d in dns:
            os.utime(os.path.join(dp, d), (mtime, mtime))
    os.utime(path, (mtime, mtime))


def make_unit(target: Path, group: str, h: str, stem: str, size: int, age_h: float) -> Path:
    udir = target / "debug" / "build" / group / h
    (udir / "out").mkdir(parents=True)
    (udir / "fingerprint").mkdir(parents=True)
    (udir / "out" / f"lib-{h}.rlib").write_bytes(b"a" * size)
    (udir / "fingerprint" / f"{stem}.json").write_text("{}")
    set_tree_mtime(udir, time.time() - age_h * 3600)
    return udir


class TargetCleanTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="djg-clean-test-")
        self.target = Path(self.tmp.name) / "target"
        self.target.mkdir(parents=True)
        self._old_tmpdir = os.environ.get("TMPDIR")
        os.environ["TMPDIR"] = self.tmp.name

    def tearDown(self):
        if self._old_tmpdir is None:
            os.environ.pop("TMPDIR", None)
        else:
            os.environ["TMPDIR"] = self._old_tmpdir
        self.tmp.cleanup()

    def write_live_json(self, paths: list[str], out_dirs: list[str] | None = None) -> str:
        p = Path(self.tmp.name) / "live.json"
        lines = []
        for path in paths:
            lines.append(json.dumps({"reason": "compiler-artifact", "filenames": [path], "executable": None}))
        for od in out_dirs or []:
            lines.append(json.dumps({"reason": "build-script-executed", "out_dir": od}))
        p.write_text("\n".join(lines))
        return str(p)

    def test_parse_live_json_maps_units_build_scripts_and_deps_hashes(self):
        h1 = "a" * 16
        u1 = self.target / "debug" / "build" / "foo" / "0123456789abcdef"
        u1_out = u1 / "out"
        u2 = self.target / "debug" / "build" / "foo" / "fedcba9876543210"
        bs = self.target / "debug" / "build" / "bar" / "bbbbbbbbbbbbbbbb" / "out"
        legacy = self.target / "debug" / "deps" / f"libfoo-{h1}.rlib"
        lines = [
            json.dumps({"reason": "compiler-artifact", "filenames": [str(u1_out / f"libfoo-{h1}.rlib")], "executable": str(u2 / "out" / "foo")}),
            json.dumps({"reason": "build-script-executed", "out_dir": str(bs)}),
            json.dumps({"reason": "compiler-artifact", "filenames": [str(legacy)]}),
            "非 JSON 行忽略",
        ]
        live = tc.parse_live_json(lines, self.target)
        self.assertIn(tc.norm(str(u1)), live.unit_dirs)
        self.assertIn(tc.norm(str(u2)), live.unit_dirs)
        self.assertIn(tc.norm(str(bs.parent)), live.unit_dirs)
        self.assertIn(h1, live.hashes)

    def test_live_unit_never_deleted_even_over_cap_and_old(self):
        live_u = make_unit(self.target, "foo", "h_live", "lib-foo", 50_000, 500)
        stale_u = make_unit(self.target, "foo", "h_stale", "lib-foo", 50_000, 500)
        # 新目录 h_stale 修改时间设旧，live 也旧但写入 live json
        lj = self.write_live_json([str(live_u / "out" / "lib-h_live.rlib")])
        # max_gb 设为 20KB（小于两者之和），live 必须保留
        max_gb = 20_000 / tc.GiB
        args = make_args(target_dir=str(self.target), live_json=lj, max_gb=max_gb, protect_minutes=0, keep_hours=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue(live_u.exists())
        self.assertFalse(stale_u.exists())

    def test_keep_variants_and_keep_hours(self):
        # 同一 stem 5 个旧变体：保留最新 keep_variants=2 个，其余删除；live 额外保留
        newest = make_unit(self.target, "foo", "v0", "lib-foo", 1000, 10)
        second = make_unit(self.target, "foo", "v1", "lib-foo", 1000, 20)
        third = make_unit(self.target, "foo", "v2", "lib-foo", 1000, 30)
        fourth = make_unit(self.target, "foo", "v3", "lib-foo", 1000, 40)
        other_stem = make_unit(self.target, "foo", "t0", "test-a", 1000, 50)
        # rank=0 的 other_stem 应受 keep_variants=2 保护
        args = make_args(target_dir=str(self.target), keep_variants=2, keep_hours=4, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue(newest.exists())
        self.assertTrue(second.exists())
        self.assertFalse(third.exists())
        self.assertFalse(fourth.exists())
        self.assertTrue(other_stem.exists())

    def test_recent_unit_within_keep_hours_survives_even_if_rank_high(self):
        # 6 个近期（2 小时前）变体，keep_hours=4：即使 rank>=2 也保留
        units = [make_unit(self.target, "foo", f"h{i}", "lib-foo", 100, i * 0.01) for i in range(6)]
        # 一个 2 小时前、一个 10 小时前 rank 2：10 小时前的删掉
        make_unit(self.target, "bar", "old0", "lib-bar", 100, 10)
        make_unit(self.target, "bar", "old1", "lib-bar", 100, 11)
        make_unit(self.target, "bar", "old2", "lib-bar", 100, 12)
        args = make_args(target_dir=str(self.target), keep_hours=4, keep_variants=2, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue(all(u.exists() for u in units))
        self.assertFalse((self.target / "debug/build/bar/old2").exists())

    def test_protect_minutes_hard_floor_overrides_everything(self):
        fresh = make_unit(self.target, "foo", "fresh", "lib-foo", 50_000, 0.05)  # 3 分钟前
        args = make_args(target_dir=str(self.target), keep_hours=0, keep_variants=0, legacy_min_age_hours=0, protect_minutes=10, max_gb=1e-9)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue(fresh.exists())

    def test_legacy_deps_fingerprint_grouped_and_live_hash_kept(self):
        keep_h = "1" * 16
        drop_h = "2" * 16
        for h in (keep_h, drop_h):
            deps = self.target / "debug" / "deps"
            fp = self.target / "debug" / ".fingerprint" / f"foo-{h}"
            deps.mkdir(parents=True, exist_ok=True)
            fp.mkdir(parents=True, exist_ok=True)
            rlib = deps / f"libfoo-{h}.rlib"
            rcgu = deps / f"foo-{h}.abc.rcgu.o"
            rlib.write_bytes(b"x" * 1000)
            rcgu.write_bytes(b"y" * 1000)
            (fp / "lib-foo.json").write_text("{}")
            set_tree_mtime(fp, time.time() - 20 * 3600)
            for p in (rlib, rcgu):
                os.utime(p, (time.time() - 20 * 3600, time.time() - 20 * 3600))
            os.utime(deps, (time.time() - 20 * 3600, time.time() - 20 * 3600))
        lj = self.write_live_json([str(self.target / "debug" / "deps" / f"libfoo-{keep_h}.rlib")])
        args = make_args(target_dir=str(self.target), live_json=lj, legacy_min_age_hours=6, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue((self.target / "debug/deps" / f"libfoo-{keep_h}.rlib").exists())
        self.assertTrue((self.target / "debug/.fingerprint" / f"foo-{keep_h}").exists())
        self.assertFalse((self.target / "debug/deps" / f"libfoo-{drop_h}.rlib").exists())
        self.assertFalse((self.target / "debug/.fingerprint" / f"foo-{drop_h}").exists())

    def test_legacy_build_script_dir_removed_when_old_kept_when_recent_or_live(self):
        b = self.target / "debug" / "build"
        old_bs = b / "serde-1111111111111111"
        recent_bs = b / "serde-2222222222222222"
        live_bs = b / "serde-3333333333333333"
        for d in (old_bs, recent_bs, live_bs):
            (d / "out").mkdir(parents=True)
            (d / "output").write_text("cargo:rustc-cfg=x")
            set_tree_mtime(d, time.time() - 20 * 3600)
        set_tree_mtime(recent_bs, time.time() - 1 * 3600)
        lj = self.write_live_json([], [str(live_bs / "out")])
        args = make_args(target_dir=str(self.target), live_json=lj, legacy_min_age_hours=6, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertFalse(old_bs.exists())
        self.assertTrue(recent_bs.exists())
        self.assertTrue(live_bs.exists())

    def test_incremental_budget_and_keep_variants(self):
        inc = self.target / "debug" / "incremental"
        dirs = []
        for i in range(5):
            d = inc / f"foo-{i:02d}"
            d.mkdir(parents=True)
            (d / "work").write_bytes(b"z" * 30_000)
            set_tree_mtime(d, time.time() - (10 + i) * 3600)
            dirs.append(d)
        # 最旧 age=14h 是 dirs[4]，最新 age=10h 是 dirs[0]
        inc_budget_bytes = 70_000
        args = make_args(
            target_dir=str(self.target),
            incremental_max_gb=inc_budget_bytes / tc.GiB,
            incremental_keep_variants=1,
            incremental_max_age_hours=1000,
            keep_hours=4,
            protect_minutes=0,
        )
        self.assertEqual(tc.run_clean(args), 0)
        self.assertTrue(dirs[0].exists())  # rank 0 最新必留
        self.assertFalse(dirs[4].exists())
        self.assertLessEqual(tc.tree_size(str(inc)), inc_budget_bytes)

    def test_global_cap_evicts_lru_and_respects_low_watermark(self):
        # 10 个非活跃候选，每个约 40KB，总 ~400KB；上限 200KB，低水位 0.5 -> 100KB
        us = [make_unit(self.target, "foo", f"v{i}", "lib-foo", 40_000, 100 + i) for i in range(10)]
        args = make_args(
            target_dir=str(self.target),
            max_gb=200_000 / tc.GiB,
            low_watermark=0.5,
            keep_variants=1,
            protect_minutes=0,
            keep_hours=1000,
        )
        self.assertEqual(tc.run_clean(args), 0)
        self.assertLessEqual(tc.tree_size(str(self.target)), 100_000 + 20_000)  # 容许单块粒度误差
        self.assertTrue(us[0].exists())  # 最新的保留

    def test_hardlink_shared_with_live_unit_survives_stale_deletion(self):
        live_u = make_unit(self.target, "foo", "liveh", "lib-foo", 2000, 100)
        stale_u = make_unit(self.target, "foo", "staleh", "lib-foo", 2000, 200)
        shared = stale_u / "out" / "shared.o"
        shared.write_bytes(b"important-bytes")
        os.link(shared, live_u / "out" / "shared.o")
        set_tree_mtime(stale_u, time.time() - 200 * 3600)
        set_tree_mtime(live_u, time.time() - 100 * 3600)
        lj = self.write_live_json([str(live_u / "out" / f"lib-liveh.rlib")])
        args = make_args(target_dir=str(self.target), live_json=lj, keep_hours=0, keep_variants=0, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertFalse(stale_u.exists())
        self.assertEqual((live_u / "out" / "shared.o").read_bytes(), b"important-bytes")

    def test_cross_target_profile_dirs_are_cleaned(self):
        cross = self.target / "x86_64-apple-darwin" / "release"
        old_u = cross / "build" / "foo" / "oldhash"
        (old_u / "out").mkdir(parents=True)
        (old_u / "fingerprint").mkdir(parents=True)
        (old_u / "out" / "libfoo.rlib").write_bytes(b"z" * 500)
        (old_u / "fingerprint" / "lib-foo.json").write_text("{}")
        set_tree_mtime(old_u, time.time() - 100 * 3600)
        (self.target / "package").mkdir(exist_ok=True)
        (self.target / "package" / "keep.txt").write_text("keep")
        profiles = tc.find_profile_dirs(self.target)
        self.assertIn(cross, profiles)
        self.assertNotIn(self.target / "package", profiles)
        args = make_args(target_dir=str(self.target), keep_hours=1, keep_variants=0, protect_minutes=0)
        self.assertEqual(tc.run_clean(args), 0)
        self.assertFalse(old_u.exists())
        self.assertTrue((self.target / "package" / "keep.txt").exists())

    def test_nonblocking_lock_skips_second_cleaner(self):
        lock_path = Path(self.tmp.name) / ("djg-target-clean-" + __import__("hashlib").sha256(str(self.target.resolve()).encode()).hexdigest()[:16] + ".lock")
        l1 = tc.FileLock(lock_path)
        self.assertTrue(l1.acquire())
        try:
            u = make_unit(self.target, "foo", "oldh", "lib-foo", 500, 100)
            args = make_args(target_dir=str(self.target), keep_hours=0, keep_variants=0, protect_minutes=0)
            self.assertEqual(tc.run_clean(args), 0)
            self.assertTrue(u.exists())
        finally:
            l1.release()


if __name__ == "__main__":
    unittest.main()
