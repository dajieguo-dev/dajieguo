<p align="center">
  <img src="assets/icons/png/icon-128.png" width="76" alt="大结果图标">
</p>

<h1 align="center">大结果 · Dajieguo</h1>

<p align="center">
  <strong>基于 Rust + GPUI 的原生本地 AI 编程与办公工作台。</strong><br>
  桌面端与命令行共享同一套事件溯源引擎——先看差异，再决定写入，随时安心回滚。
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="https://dajieguo.dev/download">下载安装</a> ·
  <a href="https://dajieguo.dev/updates/">版本记录</a> ·
  <a href="examples/README.md">实操示例</a> ·
  <a href="CONTRIBUTING.md">参与贡献</a> ·
  <a href="SECURITY.md">安全反馈</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT 许可"></a>
  <a href="https://github.com/dajieguo-dev/dajieguo/actions/workflows/ci.yml"><img src="https://github.com/dajieguo-dev/dajieguo/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Rust_2024-GPUI-orange?style=flat-square" alt="Rust 2024 与 GPUI">
  <img src="https://img.shields.io/badge/platform-macOS_%7C_Linux_%7C_Windows-lightgrey?style=flat-square" alt="macOS、Linux 与 Windows">
  <img src="https://img.shields.io/badge/privacy-纯本地_%C2%B7_无遥测-success?style=flat-square" alt="纯本地，无遥测">
</p>

<p align="center">
  <img src="docs/assets/readme-hero.webp" width="860" alt="大结果工作台插画：差异审查、安全回滚、命令行终端与原生办公文档支持。">
</p>

---

## 为什么是大结果？

很多 AI 编程工具要么是沉重的 Electron 套壳，要么只有命令行，要么强绑定单一云服务。大结果用纯 Rust 打造了一个响应快、边界清晰、完全可控的原生桌面工作台。

<table>
  <tr>
    <td width="33%" align="center"><img src="docs/assets/feature-permissions.webp" alt="差异审查、恢复点与回滚"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-office.webp" alt="纯 Rust 原生 Office 与 PDF 引擎"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-local.webp" alt="本地优先隐私、多模型接入与成本账本"></td>
  </tr>
  <tr>
    <td align="center"><strong>先审差异，安心回滚</strong><br><sub>四档权限模式与文件恢复点</sub></td>
    <td align="center"><strong>原生 Office 与 PDF</strong><br><sub>纯 Rust 处理，无需 Office 或 Python</sub></td>
    <td align="center"><strong>本地优先，多模型自由</strong><br><sub>无遥测、预算熔断、适配主流协议</sub></td>
  </tr>
</table>

- **Rust + GPUI 原生桌面端与共享命令行（`djg`）** — 集成文件树、差异审查、`alacritty_terminal` 内置终端与 `wry` WebView 浏览器。桌面端与命令行共用同一套事件溯源内核、会话记录、工具审批与恢复点，零 Electron / Node.js 运行时。
- **先看差异再写入，改坏随时可退** — 支持四档权限模式（`Plan` / `Ask` / `AutoEdit` / `Auto`）、写前恢复预检与文件级恢复点、整轮 Diff 审查与批量回滚、独立 **Git Worktree** 隔离，以及**多目录工作区**（最多关联 32 个目录，配独立 `workspace.md` 记忆）。
- **Prompt Cache 防御与本地 SQLite 成本账本** — 本地 SQLite（`i128`）请求账本支持原子预算熔断；两阶段压缩（零成本本地微压缩优先于结构化摘要）与四档工具模式（`Full` / `Code` / `Minimal` 极简 4 工具 Pi 模式 / `Chat` 零工具）减少无效上下文与工具 Schema 开销。
- **纯 Rust 原生 Office 与 PDF 套件** — 切到办公模式即可在 Rust 内直接读写编辑 `.docx`、`.xlsx`、`.pptx` 并读取 `.pdf`，无需安装 Microsoft Office、LibreOffice 或 Python。
- **自带模型与加固版 MCP** — 原生适配 **OpenAI Chat**、**OpenAI Responses**、**Anthropic** 与 **Gemini** 四大协议（支持 DeepSeek、OpenAI、Anthropic、Gemini、OpenRouter、Ollama、LM Studio 等）。MCP 默认关闭，启用前经过 SHA-256 指纹校验，并对工具说明做哈希绑定防投毒、超阈值自动延迟加载。
- **纯本地优先，可选零知识端到端同步** — 不注册账号、无遥测即可使用全部核心能力。可选自托管 Cloudflare Worker（`account/`）跨设备同步非敏感配置；API Key 默认留在本机，开启同步时在客户端以 **Argon2id + XChaCha20-Poly1305** 端到端加密。权限规则、沙箱、MCP 命令、电脑操作与本机路径永不同步。

---

## 30 秒体验一次真实改动（无需 API Key）

**桌面端** — [下载 macOS、Windows 或 Linux 版](https://dajieguo.dev/download)，打开 **设置 → 关于 → 离线演示**。发送示例请求，先拒绝第一次编辑，再重试并允许一次，最后体验从恢复点还原。

**从源码运行（命令行）** — 准备好 Rust 1.100+ 和[本机编译环境](CONTRIBUTING.md)，在仓库根目录执行：

```sh
cargo run --locked -p djg-cli -- demo
```

首次编译需要下载依赖，演示本身完全离线运行在独立临时目录中：脚本模型请求修改文件，真实权限引擎依次执行拒绝与批准，最后从恢复点还原并逐字节校验、自动清理，不会触碰你的正式项目或配置。

<p align="center">
  <img src="docs/assets/approval-zh.gif" width="760" alt="网页模拟：修改 message.txt 时拒绝保持原样，允许一次修正拼写，再从恢复点还原。">
</p>
<p align="center">
  <sub><em>交互式网页模拟：拒绝后文件保持原样，允许一次后写入修改，再点击还原从恢复点撤销。</em></sub>
</p>

---

## 快速上手与常用工作流

从当前仓库本地安装命令行：

```sh
cargo install --locked --path crates/djg-cli
```

常用命令：

```sh
# 只读审查当前 Git 暂存区改动
djg exec review --staged

# 按次收窄工具权限（允许名单不会跳过审批）
djg run --allow-tool read --allow-tool glob --allow-tool grep "追踪命令行入口"
djg run --deny-tool bash --confirm-tool edit "修正 README.md 中的拼写"

# 创建独立的多目录工作区及独立 workspace.md 记忆
djg workspace create --name shop ../api ../docs

# 查看默认 Rust 插件列表与精简诊断（不含路径、地址与密钥）
djg plugins
djg plugins list
djg doctor
```

| 场景 | 使用方式 |
| --- | --- |
| **多目录工作区** | 在侧栏点击 **工作区 → 管理工作区**，或使用 `djg workspace`。关联后端、前端与文档目录后即可在文件树与 `@` 补全中跨目录选文件；每个工作区享有独立的 `workspaces/<项目 ID>/workspace.md`。 |
| **多模型同题对比** | 在不污染主会话的前提下并排比较多个模型的回答，随后在成本中心对照用量与估算价格。 |
| **独立 Git Worktree** | 用独立 Git 工作树隔离并行任务，各自审查差异后再合入主分支。 |
| **成本中心与预算** | 基于本地 SQLite 请求账本设置预算上限，查看单次请求的用量与估算费用。 |
| **办公模式（Office 与 PDF）** | 切到办公模式直接编辑 Word、Excel、PowerPoint 或阅读 PDF。二进制文档请保留原件。 |
| **技能中心与软链接同步** | 统一管理可复用技能并通过软链接同步给多个 AI 工具，支持 `skill_search` 按需检索。 |
| **可组合 Rust 插件** | 在**设置 → 插件中心**查看并启用 Codex、DSH 或 Pi 工作流。输入区工具菜单可切换已安装的工作流，下一轮生效。用 `djg plugins` 查看默认插件依赖顺序，或在 Rust 中按名替换/移除插件。参阅[插件开发指南](docs/plugin-development.md)和[社区 Rust 插件库](https://github.com/dajieguo-dev/dajieguo-plugins)。 |

---

## 平台支持与使用边界

| 能力 | macOS（11+） | Linux（glibc ≥ 2.35） | Windows（10+ x64） |
| --- | :---: | :---: | :---: |
| GPUI 桌面端（`dajieguo`）与 CLI（`djg`） | ✅ | ✅ | ✅ |
| 操作系统命令沙箱 | Seatbelt（`sandbox-exec`） | Bubblewrap（`bwrap`，用 `djg doctor` 检测） | 暂无（无沙箱时拒绝无人值守定时 `bash`） |
| 纯 Rust Office 与 PDF 套件 | ✅ | ✅ | ✅ |
| 原生电脑操作 | macOS 13+（`djg-computer-helper`） | — | — |
| 应用更新 | Sparkle（EdDSA） | 应用内更新源提示 | 应用内更新源提示 |

**使用边界：**

- **本地存储不等同于本地推理。** 会话与账本保存在本机，但请求与所读上下文会发往你选择的模型服务，已启用的 MCP 工具也会收到相应参数。详见[隐私说明](https://dajieguo.dev/privacy)。
- **命令隔离取决于宿主机。** 可用 `djg doctor` 查看沙箱探测结果；在无 OS 沙箱的环境下，定时任务会拒绝执行 Shell 命令。
- **恢复点仅覆盖受支持的文件编辑。** Shell 命令、外部服务和二进制办公文档可能产生无法撤销的副作用，实验性操作建议在临时分支进行，二进制文档请提前备份原件。
- **可选同步范围严格受限。** 无需登录即可使用全部核心功能。目录路径会随请求发送给模型；`workspace.md` 仅在启用记忆且接收方允许时发送。

---

## 架构总览（7 个 Crate 的 Rust Workspace）

| 目录 | 职责 |
| --- | --- |
| [`crates/djg-core`](crates/djg-core) | 纯逻辑引擎：事件溯源会话、Turn/Step 循环、工具管线、上下文压缩、权限与定时任务规则（无 UI 与网络依赖）。 |
| [`crates/djg-plugins`](crates/djg-plugins) | 默认插件：四大 LLM 协议、内置工具、Seatbelt/Bubblewrap 沙箱、恢复点、SQLite 工作台与成本账本、纯 Rust Office 套件及 E2EE 同步。 |
| [`crates/djg-app`](crates/djg-app) | GPUI 原生桌面工作台（`dajieguo`）。 |
| [`crates/djg-cli`](crates/djg-cli) | 命令行前端（`djg`），共享同一引擎与会话。 |
| [`crates/djg-computer`](crates/djg-computer) & [`crates/djg-computer-helper`](crates/djg-computer-helper) | 电脑操作协议/客户端与独立签名的 macOS 辅助进程。 |
| [`crates/djg-l10n`](crates/djg-l10n) | 10 语言编译期 `t!` 宏、系统语言检测与单位格式化。 |
| [`account/`](account/README.md) | 可选自托管的 Cloudflare Worker + D1 + Durable Objects 同步服务。 |

更完整的模块边界与设计说明见 [docs/design.md](docs/design.md)。

---

## 参与贡献、安全与许可

- **参与贡献** — 阅读 [CONTRIBUTING.md](CONTRIBUTING.md) 并浏览 [examples/README.md](examples/README.md)。
- **社区准则** — 请遵守 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。
- **安全反馈** — 敏感问题请通过 [SECURITY.md](SECURITY.md) 私下报告。
- **更新记录** — 近期变更见 [CHANGELOG.md](CHANGELOG.md)。
- **开源许可** — [MIT](LICENSE) · [第三方署名与许可](NOTICE)
