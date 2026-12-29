# Account Worker · 可选账号服务

The desktop app and CLI work without this service. To test the Worker locally, use Node 22.6+, pnpm, Bash and curl. From the repository root run the following commands.

桌面和命令行可独立使用。联调账号服务需 Node 22.6+、pnpm、Bash 和 curl。在仓库根目录执行。

```sh
pnpm --dir account install --frozen-lockfile
pnpm --dir account test
pnpm --dir account test:local
```

Add `--rust` to the last command to run the Rust sync client test too. The script uses the project’s Wrangler, a temporary local database, a loopback port, fake OAuth settings and development login codes. It removes the local test state when it exits. No deployment or production credentials are required.

最后一行追加 `--rust` 可同时跑 Rust 客户端联调。脚本使用项目自带的 Wrangler，在临时目录应用本地迁移，启动回环地址服务并使用占位 OAuth 配置和开发登录码，退出时清理测试状态。无需部署或生产凭据。生产配置保留 `DEV_AUTH_ENABLED = "0"`。

## Self-hosting · 自托管部署

Before deploying to your own Cloudflare account, replace `database_id` in [wrangler.toml](wrangler.toml) with your real D1 database ID, either uncomment `[[routes]]` with your own domain or enable `workers_dev = true`, and configure secrets such as `SESSION_SECRET` (32+ characters; optionally `RESEND_API_KEY` for email login and `GITHUB_CLIENT_ID` / `GITHUB_CLIENT_SECRET` for GitHub OAuth). When configuring your own `RESEND_API_KEY` on a self-hosted domain, you must also set `EMAIL_FROM` to a sender address verified in your Resend account (otherwise sending returns a configuration error). For GitHub OAuth, set the callback URL to `https://<your-domain>/auth/github/callback`.

Clients can connect to your self-hosted service from Desktop **Settings → Account & Sync → Sync server URL** (saved locally in `sync/state.json`), or by setting `DAJIEGUO_ACCOUNT_URL=https://<your-domain>` (useful for CLI and scripting; non-loopback addresses require HTTPS).

部署到自己的 Cloudflare 账号前，请将 [wrangler.toml](wrangler.toml) 中的 `database_id` 替换为真实 D1 ID，取消 `[[routes]]` 注释填入自有域名（或将 `workers_dev` 设为 `true`），并通过 Wrangler 配置 `SESSION_SECRET`（至少 32 字符；邮箱登录另需 `RESEND_API_KEY`，GitHub 登录需 `GITHUB_CLIENT_ID` / `GITHUB_CLIENT_SECRET`）。在自托管域名配置 `RESEND_API_KEY` 时，必须同时设置已在 Resend 验证的发件人地址 `EMAIL_FROM`（否则服务会返回配置错误并拒绝发送）。GitHub OAuth 回调地址请设为 `https://<你的域名>/auth/github/callback`。

客户端可在桌面端 **设置 → 账号与同步 → 同步服务地址** 中填入自托管 Worker 地址（仅本地保存在 `sync/state.json`），或通过环境变量 `DAJIEGUO_ACCOUNT_URL=https://<你的域名>` 覆盖（适合 CLI 与脚本；非回环地址强制 HTTPS）。
