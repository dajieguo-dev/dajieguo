#!/usr/bin/env python3
"""按体积上限清理 Cargo target 目录，同时保留可复用的编译缓存。

保留优先级从高到低：
1. 当前构建图中活跃的单元（来自 cargo --message-format=json 的产物与 build-script-executed 路径）；
2. 最近 keep_hours 小时内有改动的单元/缓存；
3. 每个 (包目录, 目标指纹名) 分组下最新的 keep_variants 个单元；
4. 其余旧哈希单元、Cargo 旧布局遗留的 deps/.fingerprint/build-<hash>、多余 incremental 会话。

硬保护线：protect_minutes 分钟内修改过的目录绝不删除；并发清理通过非阻塞文件锁去重。
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import sys
import time
from collections import defaultdict
from dataclasses import dataclass, field
from pathlib import Path

GiB = 1024**3
HASH_RE = re.compile(r"-([0-9a-f]{16})(?:\.|$)")
FP_HASH_RE = re.compile(r"-([0-9a-f]{16})$")
SKIP_TOP_DIRS = {"package", "sparkle", "licenses", "tmp", ".git"}


@dataclass
class Candidate:
    paths: list[str]
    kind: str  # unit / legacy_unit / legacy_deps / incremental
    size: int
    mtime: float
    group: str = ""
    stem: str = ""
    rank: int = 0
    is_live: bool = False


@dataclass
class LiveSets:
    unit_dirs: set[str] = field(default_factory=set)
    hashes: set[str] = field(default_factory=set)


def norm(p: str) -> str:
    return os.path.normpath(os.path.realpath(p))


def file_blocks(st: os.stat_result) -> int:
    blocks = getattr(st, "st_blocks", 0)
    return blocks * 512 if blocks else st.st_size


def tree_size(path: str, seen: set[tuple[int, int]] | None = None) -> int:
    """按物理块计算大小，硬链接去重；不跟随目录符号链接。"""
    if seen is None:
        seen = set()
    total = 0
    try:
        st = os.lstat(path)
    except OSError:
        return 0
    key = (st.st_dev, st.st_ino)
    if key in seen:
        return 0
    if not os.path.isdir(path) or os.path.islink(path):
        seen.add(key)
        return file_blocks(st)
    try:
        with os.scandir(path) as it:
            for entry in it:
                fp = entry.path
                try:
                    est = entry.stat(follow_symlinks=False)
                except OSError:
                    continue
                ekey = (est.st_dev, est.st_ino)
                if ekey in seen:
                    continue
                if entry.is_dir(follow_symlinks=False):
                    total += tree_size(fp, seen)
                else:
                    seen.add(ekey)
                    total += file_blocks(est)
    except OSError:
        pass
    return total


def tree_max_mtime(path: str) -> float:
    mx = 0.0
    stack = [path]
    while stack:
        cur = stack.pop()
        try:
            st = os.lstat(cur)
        except OSError:
            continue
        if st.st_mtime > mx:
            mx = st.st_mtime
        if os.path.isdir(cur) and not os.path.islink(cur):
            try:
                with os.scandir(cur) as it:
                    for e in it:
                        try:
                            if e.is_dir(follow_symlinks=False):
                                stack.append(e.path)
                            else:
                                m = e.stat(follow_symlinks=False).st_mtime
                                if m > mx:
                                    mx = m
                        except OSError:
                            pass
            except OSError:
                pass
    return mx


def is_unit_subdir(sub: Path) -> bool:
    return sub.is_dir() and ((sub / "out").is_dir() or (sub / "fingerprint").is_dir())


def find_profile_dirs(target_dir: Path) -> list[Path]:
    """找出 target 下所有 profile 目录（target/debug、target/<triple>/release、自定义 profile）。"""
    profiles: list[Path] = []

    def looks_profile(p: Path) -> bool:
        return any((p / name).is_dir() for name in ("build", "deps", "incremental", ".fingerprint"))

    try:
        top_entries = list(target_dir.iterdir())
    except OSError:
        return profiles
    for p in top_entries:
        if not p.is_dir() or p.is_symlink() or p.name in SKIP_TOP_DIRS:
            continue
        if looks_profile(p):
            profiles.append(p)
            continue
        # 交叉编译目录 target/<triple>/<profile>
        try:
            with os.scandir(p) as it:
                for sub in it:
                    if sub.is_dir(follow_symlinks=False) and looks_profile(Path(sub.path)):
                        profiles.append(Path(sub.path))
        except OSError:
            continue
    return sorted(set(profiles))


def parse_live_json(lines, target_dir: Path) -> LiveSets:
    """从 cargo --message-format=json 输出提取活跃的单元目录与 deps 哈希。"""
    live = LiveSets()
    target_abs = norm(str(target_dir))
    for line in lines:
        if isinstance(line, bytes):
            line = line.decode("utf-8", errors="replace")
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        paths: list[str] = []
        reason = msg.get("reason")
        if reason == "compiler-artifact":
            paths.extend(p for p in msg.get("filenames", []) if isinstance(p, str))
            exe = msg.get("executable")
            if isinstance(exe, str):
                paths.append(exe)
        elif reason == "build-script-executed":
            od = msg.get("out_dir")
            if isinstance(od, str):
                paths.append(od)
        for p in paths:
            ap = norm(p)
            if not ap.startswith(target_abs + os.sep):
                continue
            parts = ap.split(os.sep)
            if "build" in parts:
                bi = len(parts) - 1 - parts[::-1].index("build")
                # 新布局: <...>/build/<group>/<hash>/out/...
                if len(parts) > bi + 3 and parts[bi + 3] == "out":
                    live.unit_dirs.add(norm(os.sep.join(parts[: bi + 3])))
                elif len(parts) > bi + 2 and parts[bi + 2] == "out":
                    # 旧布局 build/<pkg>-<hash>/out
                    live.unit_dirs.add(norm(os.sep.join(parts[: bi + 2])))
            if "deps" in parts:
                di = len(parts) - 1 - parts[::-1].index("deps")
                if len(parts) > di + 1:
                    m = HASH_RE.search(parts[di + 1])
                    if m:
                        live.hashes.add(m.group(1))
    return live


def unit_stem(sub: Path) -> str:
    fdir = sub / "fingerprint"
    if fdir.is_dir():
        try:
            names = sorted(f.name for f in fdir.iterdir() if f.name.endswith(".json"))
        except OSError:
            names = []
        if names:
            return ",".join(n[:-5] for n in names)
    return "other"


def collect_candidates(
    profile: Path, live: LiveSets, seen: set[tuple[int, int]] | None = None
) -> tuple[list[Candidate], set[str]]:
    """收集一个 profile 目录下的可清理候选项，并返回候选根路径集合。"""
    if seen is None:
        seen = set()
    cands: list[Candidate] = []
    cand_roots: set[str] = set()

    build_root = profile / "build"
    if build_root.is_dir():
        try:
            groups = list(build_root.iterdir())
        except OSError:
            groups = []
        for g in groups:
            if not g.is_dir() or g.is_symlink():
                continue
            try:
                subs = list(g.iterdir())
            except OSError:
                continue
            names = {s.name for s in subs}
            # 旧布局 build/<pkg>-<hash>/ 直接含 out/ 或 build_script 可执行文件
            if "out" in names or any(n.startswith("build_script") or n.startswith("build-script") for n in names):
                mtime = tree_max_mtime(str(g))
                is_live = norm(str(g)) in live.unit_dirs
                cands.append(Candidate([str(g)], "legacy_unit", tree_size(str(g), seen), mtime, g.name, "legacy", 0, is_live))
                cand_roots.add(str(g))
                continue
            bucket: list[Candidate] = []
            for h in subs:
                if not is_unit_subdir(h):
                    continue
                mtime = tree_max_mtime(str(h))
                is_live = norm(str(h)) in live.unit_dirs
                bucket.append(Candidate([str(h)], "unit", tree_size(str(h), seen), mtime, g.name, unit_stem(h), 0, is_live))
                cand_roots.add(str(h))
            by_stem: dict[str, list[Candidate]] = defaultdict(list)
            for c in bucket:
                by_stem[c.stem].append(c)
            for group_list in by_stem.values():
                group_list.sort(key=lambda c: c.mtime, reverse=True)
                for idx, c in enumerate(group_list):
                    c.rank = idx
            cands.extend(bucket)

    # legacy deps 与 .fingerprint 按 16 位哈希成组同生共死
    legacy_groups: dict[str, list[str]] = defaultdict(list)
    for sub_name in ("deps", ".fingerprint"):
        sub = profile / sub_name
        if not sub.is_dir():
            continue
        try:
            for entry in sub.iterdir():
                if entry.is_symlink():
                    continue
                m = HASH_RE.search(entry.name) if sub_name == "deps" else FP_HASH_RE.search(entry.name)
                if m:
                    legacy_groups[m.group(1)].append(str(entry))
        except OSError:
            pass
    for hkey, paths in legacy_groups.items():
        sz = 0
        mx = 0.0
        for p in paths:
            sz += tree_size(p, seen)
            mx = max(mx, tree_max_mtime(p))
        is_live = hkey in live.hashes
        cands.append(Candidate(paths, "legacy_deps", sz, mx, "legacy_deps", hkey, 0, is_live))
        cand_roots.update(paths)

    inc_root = profile / "incremental"
    if inc_root.is_dir():
        inc_buckets: dict[str, list[Candidate]] = defaultdict(list)
        try:
            for entry in inc_root.iterdir():
                if not entry.is_dir() or entry.is_symlink():
                    continue
                prefix = entry.name.rsplit("-", 1)[0]
                c = Candidate([str(entry)], "incremental", tree_size(str(entry), seen), tree_max_mtime(str(entry)), "incremental", prefix)
                inc_buckets[prefix].append(c)
                cand_roots.add(str(entry))
        except OSError:
            pass
        for lst in inc_buckets.values():
            lst.sort(key=lambda c: c.mtime, reverse=True)
            for idx, c in enumerate(lst):
                c.rank = idx
                cands.append(c)

    return cands, cand_roots


def remove_paths(paths: list[str]) -> list[str]:
    errors: list[str] = []
    for p in paths:
        try:
            if os.path.isdir(p) and not os.path.islink(p):
                shutil.rmtree(p, ignore_errors=False)
            else:
                os.unlink(p)
        except FileNotFoundError:
            continue
        except OSError as e:
            errors.append(f"{p}: {e}")
    return errors


def fixed_tree_size(target_dir: Path, cand_roots: set[str], seen: set[tuple[int, int]]) -> int:
    """计算所有候选根之外的文件物理大小（与候选共享 seen，避免跨硬链接重复计数）。"""
    total = 0
    stack = [str(target_dir)]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for e in it:
                    p = e.path
                    if p in cand_roots:
                        continue
                    try:
                        st = e.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    key = (st.st_dev, st.st_ino)
                    if key in seen:
                        continue
                    if e.is_dir(follow_symlinks=False):
                        stack.append(p)
                    else:
                        seen.add(key)
                        total += file_blocks(st)
        except OSError:
            continue
    return total


def prune_empty_dirs(target_dir: Path) -> None:
    for profile in find_profile_dirs(target_dir):
        build_root = profile / "build"
        if not build_root.is_dir():
            continue
        try:
            for g in build_root.iterdir():
                if g.is_dir() and not g.is_symlink():
                    try:
                        with os.scandir(g) as it:
                            next(it)
                    except StopIteration:
                        try:
                            g.rmdir()
                        except OSError:
                            pass
                    except OSError:
                        pass
        except OSError:
            pass


class FileLock:
    """非阻塞排他文件锁。"""

    def __init__(self, path: Path):
        self.path = path
        self.fd: int | None = None

    def acquire(self) -> bool:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        try:
            self.fd = os.open(str(self.path), os.O_CREAT | os.O_RDWR, 0o600)
        except OSError:
            return False
        try:
            import fcntl

            fcntl.flock(self.fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return True
        except ImportError:
            return True
        except OSError:
            os.close(self.fd)
            self.fd = None
            return False

    def release(self) -> None:
        if self.fd is None:
            return
        try:
            import fcntl

            fcntl.flock(self.fd, fcntl.LOCK_UN)
        except Exception:
            pass
        try:
            os.close(self.fd)
        except OSError:
            pass
        self.fd = None


def run_clean(args: argparse.Namespace) -> int:
    target_dir = Path(args.target_dir).resolve()
    if not target_dir.is_dir():
        print(f"target 目录不存在，跳过清理：{target_dir}")
        return 0

    lock_dir = Path(os.environ.get("TMPDIR", "/tmp"))
    lock_name = "djg-target-clean-" + hashlib.sha256(str(target_dir).encode()).hexdigest()[:16] + ".lock"
    lock = FileLock(lock_dir / lock_name)
    if not lock.acquire():
        print("另一个 target 清理进程正在运行，本次跳过。")
        return 0

    try:
        started = time.time()
        size_before = tree_size(str(target_dir))
        live = LiveSets()
        if args.live_json:
            try:
                with open(args.live_json, encoding="utf-8", errors="replace") as f:
                    live = parse_live_json(f, target_dir)
            except OSError as e:
                print(f"读取 live-json 失败（继续按时间/变体策略清理）：{e}", file=sys.stderr)

        protect_paths = [norm(p) for p in args.protect if p]
        profiles = find_profile_dirs(target_dir)
        if not profiles:
            print(f"未找到 Cargo profile 缓存目录：{target_dir}")
            return 0

        all_cands: list[Candidate] = []
        all_roots: set[str] = set()
        shared_seen: set[tuple[int, int]] = set()
        for prof in profiles:
            cands, roots = collect_candidates(prof, live, shared_seen)
            all_cands.extend(cands)
            all_roots.update(roots)

        now = time.time()
        protect_sec = max(0.0, args.protect_minutes) * 60.0
        keep_sec = max(0.0, args.keep_hours) * 3600.0
        legacy_sec = max(0.0, args.legacy_min_age_hours) * 3600.0
        inc_max_sec = max(0.0, args.incremental_max_age_hours) * 3600.0

        def hard_protected(c: Candidate, over_cap: bool = False) -> bool:
            if c.is_live and not (over_cap and args.evict_live_over_cap):
                return True
            if now - c.mtime < protect_sec:
                return True
            return any(
                p == pp or p.startswith(pp + os.sep)
                for p in (norm(x) for x in c.paths)
                for pp in protect_paths
            )

        removed_ids: set[int] = set()
        removed_count = 0
        error_msgs: list[str] = []

        def delete_cand(c: Candidate) -> None:
            nonlocal removed_count
            if id(c) in removed_ids:
                return
            removed_ids.add(id(c))
            removed_count += 1
            if not args.dry_run:
                error_msgs.extend(remove_paths(c.paths))

        # 第 1 阶段：策略清理（legacy 遗留、旧单元变体、过期 incremental）
        for c in all_cands:
            age = now - c.mtime
            should = False
            if c.kind in ("legacy_deps", "legacy_unit"):
                should = not c.is_live and age >= legacy_sec and age >= protect_sec
            elif c.kind == "unit":
                should = not hard_protected(c) and age >= keep_sec and c.rank >= args.keep_variants
            elif c.kind == "incremental":
                if age >= protect_sec:
                    should = age >= inc_max_sec or (c.rank >= args.incremental_keep_variants and age >= keep_sec)
            if should and not hard_protected(c):
                delete_cand(c)

        alive = [c for c in all_cands if id(c) not in removed_ids]

        # 第 2 阶段：incremental 独立子预算（LRU，保留各前缀最新 1 个）
        inc_cands = [c for c in alive if c.kind == "incremental"]
        inc_total = sum(c.size for c in inc_cands)
        inc_budget = args.incremental_max_gb * GiB
        if 0 <= inc_budget < inc_total:
            for c in sorted(inc_cands, key=lambda x: x.mtime):
                if inc_total <= inc_budget:
                    break
                if now - c.mtime < protect_sec or c.rank == 0:
                    continue
                delete_cand(c)
                inc_total -= c.size
        alive = [c for c in all_cands if id(c) not in removed_ids]

        # 第 3 阶段：总体积上限，低水位回收到 max_gb * low_watermark（不碰硬保护窗口与 live 单元）。
        # 候选项之间共享同一个 inode 去重集合计算大小，使 projected 等于真实物理占用，不靠估算误差收敛。
        max_bytes = args.max_gb * GiB
        low_bytes = max_bytes * args.low_watermark
        removed_keys: set[str] = set()
        final_size = size_before
        for _round in range(4):
            cur_cands: list[Candidate] = []
            cur_sizes: list[int] = []
            shared: set[tuple[int, int]] = set()
            for c in all_cands:
                if removed_keys.__contains__(c.paths[0]):
                    continue
                sz = sum(tree_size(p, shared) for p in c.paths)
                cur_cands.append(c)
                cur_sizes.append(sz)
            fixed_now = fixed_tree_size(target_dir, all_roots, shared)
            projected = fixed_now + sum(cur_sizes)
            if max_bytes <= 0 or projected <= max_bytes:
                final_size = projected
                break
            victim_idx = [
                i for i, c in enumerate(cur_cands)
                if not hard_protected(c, over_cap=True) and now - c.mtime >= protect_sec
            ]
            victim_idx.sort(key=lambda i: (1 if cur_cands[i].rank == 0 else 0, cur_cands[i].mtime))
            deleted_any = False
            for i in victim_idx:
                if projected <= low_bytes:
                    break
                c = cur_cands[i]
                delete_cand(c)
                removed_keys.add(c.paths[0])
                projected -= cur_sizes[i]
                deleted_any = True
            final_size = projected
            if not deleted_any:
                break
            if not args.dry_run:
                final_size = tree_size(str(target_dir))
                if max_bytes <= 0 or final_size <= max_bytes:
                    break

        if not args.dry_run:
            prune_empty_dirs(target_dir)
            final_size = tree_size(str(target_dir))
        actual_freed = max(0, size_before - final_size)

        elapsed = time.time() - started
        action = "预计释放" if args.dry_run else "已释放"
        print(
            f"target 清理完成（{elapsed:.1f}s）：移除 {removed_count} 项，{action}约 {actual_freed / GiB:.2f} GiB；"
            f"当前/预计占用 {final_size / GiB:.2f} GiB（原 {size_before / GiB:.2f} GiB），上限 {args.max_gb:.2f} GiB，"
            f"保护活跃单元 {len(live.unit_dirs)} 个。"
        )
        if error_msgs:
            for m in error_msgs[:5]:
                print(f"  删除失败：{m}", file=sys.stderr)
            if not args.auto:
                print(f"  共 {len(error_msgs)} 个删除错误（不视为清理失败）。", file=sys.stderr)
        return 0

    finally:
        lock.release()


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="按体积上限清理 Cargo target 并保留可复用缓存")
    p.add_argument("--target-dir", default=os.environ.get("CARGO_TARGET_DIR") or str(Path(__file__).resolve().parent.parent / "target"))
    p.add_argument("--max-gb", type=float, default=float(os.environ.get("DJG_TARGET_MAX_GB", "30")), help="target 总体积上限（GiB），0 表示不限")
    p.add_argument("--low-watermark", type=float, default=0.85, help="超限回收到的低水位比例（默认 0.85）")
    p.add_argument("--keep-hours", type=float, default=float(os.environ.get("DJG_CLEAN_KEEP_HOURS", "4")), help="非活跃单元保留时长（小时）")
    p.add_argument("--protect-minutes", type=float, default=60, help="硬保护窗口（分钟），窗口内修改过的目录不删")
    p.add_argument("--keep-variants", type=int, default=2, help="每个目标指纹分组至少保留的最新变体数")
    p.add_argument("--legacy-min-age-hours", type=float, default=6, help="旧布局 deps/.fingerprint/build-<hash> 最小清理年龄（小时）")
    p.add_argument("--incremental-max-gb", type=float, default=float(os.environ.get("DJG_INCREMENTAL_MAX_GB", "8")), help="incremental 子预算（GiB），负数表示不限")
    p.add_argument("--incremental-keep-variants", type=int, default=3, help="incremental 每个目标前缀保留的最新会话数")
    p.add_argument("--incremental-max-age-hours", type=float, default=72, help="incremental 超过该小时数且非保护期则清理")
    p.add_argument("--live-json", help="cargo --message-format=json 输出文件，用于精确保护活跃单元与 build-script out_dir")
    p.add_argument("--protect", action="append", default=[], help="额外强制保护的目录路径（可多次传入）")
    p.add_argument("--evict-live-over-cap", action="store_true", help="超出硬上限且无可清理项时允许驱逐活跃单元（慎用）")
    p.add_argument("--dry-run", action="store_true", help="只模拟统计，不实际删除")
    p.add_argument("--auto", action="store_true", help="自动模式：错误不中断主流程，始终以退出码 0 结束")
    return p


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        return run_clean(args)
    except Exception as e:
        print(f"target 清理异常：{e}", file=sys.stderr)
        return 0 if args.auto else 1


if __name__ == "__main__":
    sys.exit(main())
