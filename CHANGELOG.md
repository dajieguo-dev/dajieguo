# Changes · 更新记录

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
