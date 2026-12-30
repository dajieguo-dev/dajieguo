# Changes · 更新记录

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
