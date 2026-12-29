#!/usr/bin/env bash
# 每次都用全新的本地 D1 和 DO，开发登录与占位 OAuth 配置只交给本次 wrangler dev。
set -euo pipefail
cd "$(dirname "$0")/.."
work="$(mktemp -d)"
pid=""
cleanup() {
  if [ -n "$pid" ]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT
export DAJIEGUO_HOME="$work/home" WRANGLER_SEND_METRICS=false
port="$(node -e 'const s=require("node:net").createServer().listen(0,"127.0.0.1",()=>{console.log(s.address().port);s.close()})')"
export BASE_URL="http://127.0.0.1:$port"
# 隔离 .env 和 .dev.vars，避免接入本机真实邮件和 OAuth 配置。
wrangler="$PWD/node_modules/.bin/wrangler"
account="$PWD"
cp -R src migrations wrangler.toml "$work/"
cd "$work"
unset RESEND_API_KEY SESSION_SECRET GITHUB_CLIENT_ID GITHUB_CLIENT_SECRET
"$wrangler" d1 migrations apply DB --local --persist-to "$work/state" -y
"$wrangler" dev --local --ip 127.0.0.1 --port "$port" --persist-to "$work/state" \
  --var DEV_AUTH_ENABLED:1 --var GITHUB_CLIENT_ID:dummy --var GITHUB_CLIENT_SECRET:dummy \
  >"$work/worker.log" 2>&1 &
pid=$!
for ((attempt=0; attempt<90; attempt++)); do
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "本地 Worker 提前退出，请检查 Wrangler 版本与端口。" >&2
    exit 1
  fi
  if curl --max-time 2 -fs "$BASE_URL/health" | grep -q 'dajieguo-account'; then
    cd "$account"
    node test/e2e.mjs
    if [ "${1:-}" = --rust ]; then
      DAJIEGUO_ACCOUNT_URL="$BASE_URL" cargo test --locked -p djg-plugins --test sync_live
    fi
    exit 0
  fi
  sleep 0.5
done
echo "本地 Worker 启动超时。" >&2
exit 1
