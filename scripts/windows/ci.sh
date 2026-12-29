#!/usr/bin/env bash
# 取回 Windows 安装包：Windows 版只能在 GitHub Actions 上编译（见 .github/workflows/windows.yml），
# 这个脚本找到「当前提交」已经成功的那次运行（没有就触发一次，等它跑完），把产物下载到 dist/。
#
#   scripts/windows/ci.sh [--out <目录>]
#
# 前提：gh 已登录（gh auth login），当前提交就是 origin/main 的最新提交（工作流编译的是推上去的代码）。
# 产物是 Dajieguo-<版本>-windows-x64-setup.exe 和 Dajieguo-<版本>-windows-x64.zip。
set -euo pipefail
# shellcheck source=../lib/common.sh
source "$(dirname "$0")/../lib/common.sh"

out="$(dist_dir)"
while [ $# -gt 0 ]; do
  case "$1" in
    --out)
      out="${2:-}"
      shift 2
      ;;
    -h | --help)
      sed -n '2,9p' "$0"
      exit 0
      ;;
    *) die "用法：scripts/windows/ci.sh [--out <目录>]" ;;
  esac
done
need gh "brew install gh，然后 gh auth login"

workflow="windows.yml"
sha="$(git -C "$ROOT" rev-parse HEAD)"
git -C "$ROOT" fetch -q origin main
[ "$sha" = "$(git -C "$ROOT" rev-parse origin/main)" ] \
  || die "当前提交不是 origin/main 的最新提交：先 git push origin main（Windows 工作流编译的是推上去的代码）"

# 这个提交已经有成功的运行就直接用（免得重编二三十分钟）；已经在跑的就等它；都没有才触发一次
commit_runs() {
  (cd "$ROOT" && gh run list --workflow "$workflow" --commit "$sha" --limit 20 --json databaseId,status,conclusion --jq "$1")
}
run_id="$(commit_runs '[.[] | select(.conclusion == "success")][0].databaseId // empty')"
if [ -n "$run_id" ]; then
  log "复用 GitHub Actions 上已经成功的 Windows 构建（运行 ${run_id}，提交 ${sha:0:7}）"
else
  run_id="$(commit_runs '[.[] | select(.status != "completed")][0].databaseId // empty')"
  if [ -n "$run_id" ]; then
    log "这个提交（${sha:0:7}）的 Windows 构建已经在 GitHub Actions 上跑着了，等它"
  else
    before="$(cd "$ROOT" && gh run list --workflow "$workflow" --limit 1 --json databaseId --jq '.[0].databaseId // 0')"
    log "触发 GitHub Actions 的 Windows 构建（提交 ${sha:0:7}）"
    (cd "$ROOT" && gh workflow run "$workflow" --ref main)
    # 触发之后要过几秒才看得到新的运行：找一个比触发前更新、编的是这个提交的
    for _ in $(seq 1 30); do
      sleep 4
      run_id="$(cd "$ROOT" && gh run list --workflow "$workflow" --limit 5 --json databaseId,headSha \
        --jq "[.[] | select(.databaseId > ${before} and .headSha == \"${sha}\")][0].databaseId // empty")"
      [ -z "$run_id" ] || break
    done
    [ -n "$run_id" ] || die "触发了 Windows 工作流，但一直没有看到新的运行"
  fi
  origin_url="$(git -C "$ROOT" remote get-url origin 2> /dev/null || true)"
  repo_url="https://github.com/dajieguo-dev/dajieguo"
  case "$origin_url" in
    git@github.com:*) repo_url="https://github.com/${origin_url#git@github.com:}" ;;
    https://github.com/*) repo_url="$origin_url" ;;
  esac
  repo_url="${repo_url%.git}"
  log "等待运行 ${run_id}（${repo_url}/actions/runs/${run_id}）"
  # gh run watch 在网络抖动时会失败：失败了就回头看运行本身的结果
  gh run watch "$run_id" --interval 30 > /dev/null 2>&1 || true
  conclusion="$(gh run view "$run_id" --json conclusion --jq '.conclusion')"
  [ "$conclusion" = success ] || die "Windows 构建没有成功（${conclusion:-未结束}）：gh run view ${run_id} --log-failed"
fi

mkdir -p "$out"
rm -rf "${out:?}/.windows-artifact"
gh run download "$run_id" -n windows-x64 -D "$out/.windows-artifact"
version="$(app_version)"
base="$(windows_package_base "$version" x64)"
for file in "${base}-setup.exe" "${base}.zip"; do
  [ -s "$out/.windows-artifact/$file" ] || die "运行 ${run_id} 的产物里没有 ${file}（版本号对得上吗？）"
  mv -f "$out/.windows-artifact/$file" "$out/$file"
done
rm -rf "${out:?}/.windows-artifact"
log "Windows 安装包已下载到 ${out}：${base}-setup.exe、${base}.zip"
