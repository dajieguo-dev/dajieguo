# 大结果发布源转发 Worker（`dajieguo-releases`）

在保持原有域名不变的前提下，将更新源与安装包下载请求优先转发到 **GitHub Releases**（`dajieguo-dev/dajieguo`），并在 GitHub Release 尚未发布对应版本或资源时平滑回退到现有官网 Worker（`dajieguo-site`）与 R2 桶。

安装包不 302 跳转到 GitHub：由 Cloudflare Worker 在服务端拉取 GitHub 附件后**直接流式回传**（`200` / `206`，支持 `Range` 与 `Content-Disposition` 附件文件名），浏览器与客户端只连接 Cloudflare 域名。回退链也仅指向 `dajieguo.dev` / `download.dajieguo.dev` 与 R2。

## 路由

| 域名 / 路径 | 行为 |
| --- | --- |
| `dajieguo.dev/releases/<file>`（及 `www.`） | 白名单文件（5 个 `<target>.json`、`appcast-arm64.xml`、`appcast-x64.xml`、`SHA256SUMS.txt`）代理自最新 GitHub 正式 Release（`200` 返回，避免浏览器 CORS 问题），并严格核对内容版本与 tag 一致（appcast 还要求 `shortVersionString` 与 `edSignature`）。只要 GitHub latest 存在，缺失/格式异常/版本不一致返回 `503`（不回退旧站旧版清单）；仅在完全解析不到 GitHub latest 时才回退 `dajieguo-site` |
| `dajieguo.dev/download/<target>`（及 `www.`） | Cloudflare 流式代理最新 GitHub Release 对应安装包（`200`/`206`）；已知 tag 但附件缺失时返回 `503`，仅解析不到正式 tag 时回退 `dajieguo-site` |
| `download.dajieguo.dev/dajieguo/<ver>/<file>` | Cloudflare 流式代理 GitHub Release `v<ver>` 对应附件（`200`/`206`），不存在或 GitHub 拉取失败时回退 R2 原站 |
| `download.dajieguo.dev/latest/<file>` | Cloudflare 流式代理最新 GitHub Release 的 `<file>`，不存在返回 `404` |
| `download.dajieguo.dev/` | 302 跳回官网下载页 `https://dajieguo.dev/download`（不跳 GitHub） |

`dajieguo.dev/download`（不带斜杠/子路径）的下载页 HTML 不受本 Worker 影响。

响应头 `X-Release-Source` 用于排查来源：`github`、`origin-fallback` 或 `r2-fallback`；`X-Release-Tag` 标出来源 Release tag。GitHub `releases/latest` 天然排除草稿和 Pre-release，因此 `workflow_dispatch` 的 `channel=manual`（prerelease，且不上传正式 feed 文件名）不会改变上述任何正式指针。

## 测试与部署

```bash
pnpm --dir packaging/release-proxy install
pnpm --dir packaging/release-proxy test
cd packaging/release-proxy && cf build && cf deploy
```
