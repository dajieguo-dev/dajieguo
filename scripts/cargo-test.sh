#!/usr/bin/env bash
# 运行 cargo test 并在结束后清理 target/ 中的过期编译产物（默认上限 30 GiB），保留可复用缓存。
# 用法与 cargo test 完全一致，例如：
#   scripts/cargo-test.sh --workspace
#   scripts/cargo-test.sh -p djg-core --test schedule_extra
# 环境变量：
#   DJG_TARGET_MAX_GB    target 体积上限 GiB（默认 30）
#   DJG_CLEAN_KEEP_HOURS 非活跃变体保留小时数（默认 4）
#   DJG_SKIP_CLEAN=1     本次跳过收尾清理
#   DJG_PRE_CLEAN=0      禁用超限时的预清理（默认启用）
set -uo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
clean_script="$repo_root/scripts/target_clean.py"
max_gb="${DJG_TARGET_MAX_GB:-30}"

target_dir="${CARGO_TARGET_DIR:-}"
if [[ -z "$target_dir" ]]; then
    target_dir="$(python3 -B -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])' \
        < <(cargo metadata --no-deps --format-version 1 2>/dev/null) 2>/dev/null || true)"
fi
target_dir="${target_dir:-$repo_root/target}"

cleanup_tmp=()
cleanup() {
    if ((${#cleanup_tmp[@]})); then
        rm -rf "${cleanup_tmp[@]}"
    fi
}
trap cleanup EXIT

# 测试默认使用临时数据目录，避免误写真实 ~/.dajieguo。
if [[ -z "${DAJIEGUO_HOME:-}" ]]; then
    test_home="$(mktemp -d "${TMPDIR:-/tmp}/djg-test-home-XXXXXX")"
    cleanup_tmp+=("$test_home")
    export DAJIEGUO_HOME="$test_home"
fi

# 预清理：target 已超上限时先清一轮旧产物，避免编译中途撑爆磁盘。
if [[ "${DJG_PRE_CLEAN:-1}" != "0" && -d "$target_dir" ]]; then
    cur_kb="$(du -sk "$target_dir" 2>/dev/null | awk '{print $1}')"
    max_kb="$(python3 -B -c "print(int(float('$max_gb') * 1024 * 1024))")"
    if [[ -n "$cur_kb" && "$cur_kb" -gt "$max_kb" ]]; then
        python3 -B "$clean_script" --target-dir "$target_dir" --max-gb "$max_gb" --auto || true
    fi
fi

cargo test "$@"
test_rc=$?

if [[ "${DJG_SKIP_CLEAN:-0}" != "1" ]]; then
    live_json="$(mktemp "${TMPDIR:-/tmp}/djg-live-units-XXXXXX.json")"
    cleanup_tmp+=("$live_json")
    # 截取 `--` 之前的参数，去掉测试输出格式参数，查询同一份构建图的活跃单元（热缓存下约 1-2 秒，不重编译）。
    query_args=()
    prev=""
    for a in "$@"; do
        [[ "$a" == "--" ]] && break
        if [[ "$prev" == "--message-format" ]]; then
            prev="$a"
            continue
        fi
        case "$a" in
            --message-format|--message-format=*|--quiet|-q|--no-run) ;;
            *) query_args+=("$a") ;;
        esac
        prev="$a"
    done
    live_args=()
    if cargo test "${query_args[@]}" --no-run --message-format=json >"$live_json" 2>/dev/null; then
        live_args=(--live-json "$live_json")
    fi
    python3 -B "$clean_script" --target-dir "$target_dir" --max-gb "$max_gb" --auto "${live_args[@]}" || true
fi

exit "$test_rc"
