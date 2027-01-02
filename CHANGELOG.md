# Changes · 更新记录

## Unreleased · 尚未发布

- Initialize the native browser context when a WebView is mounted. Require successful main-branch CI for the release commit and run offline release smoke tests. 原生浏览器在挂载时初始化。发布核对同一提交的主分支 CI，并运行离线冒烟。
- Require an available OS sandbox for scheduled shell commands, including commands started by child agents. 定时任务及其子任务只能在可用命令沙箱中执行 Shell 命令。
- Report model replies, dispatched requests, retries and confirmed request failures separately in CLI JSON and stdio. CLI JSON 和 stdio 分开统计回复步数、已派发请求、重试和明确失败。
- Report truncated stdio backfill, allow paged history reads, and order backfill before live session events. stdio 显示历史截断、支持分页补读，并按序切换到实时事件。

## 0.25.8 source tag · 源码标签

- Bind browser approvals to the target document and control state, improve browser profile cleanup, and make automation checkpoints reviewable. 浏览器审批绑定目标文档与控制权，改进独立浏览器身份清理，并支持复核自动化检查点。 [Source notes · 源码版本说明](packaging/release-notes/0.25.8.html)

## 0.25.7

- Add isolated Chrome and Edge automation and improve desktop target binding and recovery records. 增加隔离的 Chrome／Edge 自动化，改进桌面操作的目标绑定和恢复记录。
- Default to the workspace-write sandbox when Bubblewrap is available on Linux. Open all ten translations. Improve storage statistics and cancellation handling. Linux 支持在 Bubblewrap 可用时默认启用工作区可写沙箱。开放全部十种语言，改善存储统计及取消处理。 [Release notes · 版本说明](packaging/release-notes/0.25.7.html)

## 0.25.3

- Add configurable retention for archived conversations, tool attachments, restore points, and rotated logs. Preview cleanup and browse local storage by conversation. 新增归档会话、工具附件、恢复版本和轮换日志的保留规则，支持清理预览和按会话查看占用。
- Add local stdio clients for Python, TypeScript/JavaScript, and Go. 新增 Python、TypeScript／JavaScript 和 Go 本机 stdio 客户端。
- Bind unattended verification and interactions to the originating run, strengthen the delivery verifier, and test the standalone Rust SDK example in CI. 将无人值守验证与交互绑定到发起运行，加强交付验证器，并在 CI 中运行独立 Rust SDK 示例。

## 0.25.2

- Includes 0.25.0–0.25.1 changes; gate the worktree `free_bytes` test assertion on `#[cfg(unix)]` to match the platform design (Windows intentionally does not pre-check free space). 包含 0.25.0–0.25.1 全部内容；按平台设计将 worktree 剩余空间断言限定在 Unix（Windows 不预查剩余空间）。

## 0.25.1

- Includes all 0.25.0 changes (model-agnostic presets with no default provider/model, Harness Monitor, portable `djg-protocol`, configurable main-loop strategies). 包含 0.25.0 全部内容（模型无关预设、无默认服务商或模型、Harness Monitor、可移植 `djg-protocol`、可配置主循环策略）。
- Make cancelled `complete_request` calls return `Cancelled` before issuing a model request by checking cancellation upfront and using biased `select!`. 修复已取消请求与模型流随机竞争偶发不返回 `Cancelled` 的问题，前置取消时不再发出模型请求。
- Fix `/usr/bin` trusted-directory detection on Windows Git Bash and cross-platform locale/path test assertions. 修复 Windows Git Bash 下 `/usr/bin` 可信目录误判及多平台语言/路径测试断言。

## 0.25.0

- Be a model-agnostic framework with no default provider or model: presets only describe protocol, base URL, key env and compatibility flags (no hardcoded model lists), Add Provider opens on a blank custom OpenAI-compatible form, and model lists are fetched uniformly after adding or importing. 成为模型无关的通用框架：不预置默认服务商或模型，预设不再硬编码模型列表，添加服务商默认打开自定义空白表单，模型列表在添加或导入后统一拉取。
- Add Harness Monitor (H01-H10) for live agent-run diagnostics, with client protocol, `djg-sdk`, stdio server, and profiles. 新增 Harness Monitor（H01–H10）实时诊断 Agent 运行，配套客户端协议、`djg-sdk`、stdio 服务端与执行配置。
- Extract portable versioned harness messages into `djg-protocol`, bind tool effects and versioned identities to model requests and approvals, and expose stream resets in CLI JSON. 抽取带版本的 `djg-protocol`，绑定工具副作用与版本化身份到模型请求和审批，并在 CLI JSON 中暴露流重置事件。
- Make main-loop strategies configurable with benchmarks, retire pseudo-harness plugins, and let model adapters declare compaction prefix reuse and cost behavior. 主循环策略可配置并附基准测试，移除伪 harness 插件，模型适配器支持声明压缩前缀复用与成本行为。
- Isolate dynamic tool schemas, cancel pending hooks, reject singleton collisions, translate tool and agent driver diagnostics for all locales, and auto-clean build artifacts. 隔离动态工具 schema、取消挂起钩子、拒绝单例冲突，补全工具与驱动诊断多语言，并新增构建产物自动清理。

## 0.24.0

- Add a plugin center with turn-scoped Rust Wasm workflow updates, rollback, kernel scheduling/recovery drivers, and upstream Git tag verification. 新增插件中心（设置页与 `djg plugins`）、回合级 Rust Wasm 工作流热更新与回滚、版本化 Wasm 插件驱动内核调度与恢复，以及上游 Git tag 校验。
- Serve update feeds (`<target>.json`, `SHA256SUMS.txt`, optional Sparkle appcast) and five-platform installers from GitHub Releases, forwarded through the `dajieguo-releases` Cloudflare Worker to preserve `dajieguo.dev` and `download.dajieguo.dev`. 软件更新源与五平台安装包迁移至 GitHub Releases，并通过 Cloudflare Worker 保持原域名平滑转发。
- Upgrade Rust toolchain to `1.101.0` and workspace dependencies; fix locale-dependent assertions in `export` and `file_parse` tests. 升级 Rust 工具链至 `1.101.0` 并更新工作区依赖，修复英文环境下导出与文档预览测试断言问题。

## 0.23.0

- Link folders in one workspace with its own `workspace.md`. 新增多目录工作区、跨目录文件树和补全、独立记忆及命令行管理。
- Optional account and end-to-end encrypted settings sync. 新增可选账号与端到端加密配置同步（权限规则、沙箱、电脑操作与本机路径永不同步）。
- Skills manager with symlink sync, `skill_search`, and sharded `config/*.toml`. 新增技能中心与多工具软链接同步、按需检索工具及配置自动分片。
- Compose Rust plugins and narrow tool permissions per invocation. 支持具名插件、工具名单和逐次确认。
- Run `djg demo` to exercise approvals and restore a file offline. The desktop demo now guides you through restoration too. 离线演示支持命令行，桌面端新增恢复引导。
- Get limited JSON diagnostics with `djg doctor`. Command and option descriptions now follow the system language. 新增精简诊断，命令与参数说明支持中英文。
- Try an approval in the website simulation in ten languages. 官网新增十语言审批模拟。
- Security and stability hardening for helper lifecycle, browser/SSRF/sandbox boundaries, approval policy re-checks, and account sync error handling. 加强电脑操作辅助进程、浏览器/网络/沙箱边界、审批策略重检及账号同步异常处理。

## Releases · 已发布版本

[Release archive / 版本记录](https://dajieguo.dev/updates/) · [Source notes / 版本说明源文件](packaging/release-notes/)
