<p align="center">
  <img src="assets/icons/png/icon-128.png" width="76" alt="大结果图标">
</p>

<h1 align="center">大结果 · Dajieguo</h1>

<p align="center">
  <strong>本地优先的 Rust Agent 运行时与原生工作台，为无人值守的长时间任务交付而设计。</strong><br>
  一次配好范围、规则、沙箱和预算，Agent 在既定框架内自主跑完长任务，把结果交回来。<br>
  <em>“大结果”（Dajieguo）意为“Big Result”。</em>
</p>

<p align="center">
  <a href="README.md">English</a> ·
  <a href="https://dajieguo.dev/download">下载安装</a> ·
  <a href="https://dajieguo.dev/updates/">版本记录</a> ·
  <a href="docs/design.md#unattended-verification">设计文档</a> ·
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
  <img src="docs/assets/readme-hero.webp" width="880" alt="无人值守交付流水线：从任务书经过规划、代码迭代与自动测试验证，在边界护栏内通宵跑到交付物与成本结算。">
</p>

---

## 为无人值守的长时任务而生

很多编程 Agent 围着“人盯人确认”设计，人一离开任务就卡住。大结果走的是相反的循环：**启动前定好边界，运行中按规则自主执行，结束后看交付物、验证证据和花费。** 这也是我们[无人值守交付设计](docs/design.md#unattended-verification)上的首要方向：提高**无人干预且通过独立验证的任务占比**。

<table>
  <tr>
    <td width="33%" align="center"><img src="docs/assets/feature-autonomy.webp" alt="持续运转数小时的自主执行闭环，向终点推进"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-guardrails.webp" alt="带预算、步数与工具边界的沙箱边界，自动挡回越界操作"></td>
    <td width="33%" align="center"><img src="docs/assets/feature-verification.webp" alt="交付物交由独立验证核对，并附上花费账单"></td>
  </tr>
  <tr>
    <td align="center"><strong>长跑不掉线</strong><br><sub>连续自主迭代数小时，不因等人回答而挂起</sub></td>
    <td align="center"><strong>边界预先定死</strong><br><sub>范围内直接做，越界当场拒绝</sub></td>
    <td align="center"><strong>看证据与花费</strong><br><sub>交付物、验证结论与账本成本，不听自述</sub></td>
  </tr>
</table>

- **全自动模式全程零提问** — `--mode auto` 下允许的操作立即执行，超出权限的操作当场拒绝：不挂起等输入、不模拟用户同意、不自动放宽权限。有合规的替代方案就换路继续，否则带明确原因结束。（交互用的 `plan` / `ask` / `auto_edit` 模式保留给想手动逐步掌控的场景。）
- **为长时间运行设好硬上限** — 纯 Rust 事件溯源循环支持 `max_steps`（步数）、`turn_timeout_secs`（单轮时长）、`idle_timeout_secs`（空闲超时）、`max_model_requests`（模型请求数）、`session_token_budget`（Token 预算）以及受限子任务深度与数量（`subagent_max_depth` / `subagent_max_count`），限制逐层继承。可复用的 **Harness Profile**（内置 `minimal`、`reviewer`、`plan-execute-verify`，也支持自定义 JSON）统一封装驱动器、工具规则与步数/并发上限，运行前可用 `--preview-profile` 只读预览生效规则，不花一个 Token；其中 `plan-execute-verify` 只是写操作与命令确认及步数/并发限制预设，本身不附带独立验证器，需配合宿主 `VerificationSpec` 或 CLI 验证参数，未配置时验证等级为未验证。
- **省上下文的成本账本** — 两阶段压缩（先做零成本本地微压缩，再做结构化摘要）、默认有效上下文软顶（保护 Prompt Cache TTL、减少阶梯计价），加上四档工具模式（`Full`、`Code`、`Minimal` 极简 4 工具 Pi 模式、`Chat` 零工具）减少无效工具 Schema 开销。花费上限写进本地 SQLite（`i128`）账本，超预算就不发模型请求。
- **沙箱隔离与可核对现场** — macOS Seatbelt 与 Linux Bubblewrap 命令沙箱、独立 **Git Worktree**、**多目录工作区**（最多关联 32 个目录，配独立 `workspace.md` 记忆），以及对受支持文件写入的恢复点记录，方便任务结束后核对和还原现场。
- **纯 Rust 原生 Office 与 PDF 套件** — 切到办公模式即可在 Rust 内直接读写编辑 `.docx`、`.xlsx`、`.pptx` 并读取 `.pdf`，无需安装 Microsoft Office、LibreOffice 或 Python。
- **自带模型与加固版 MCP** — 原生适配 **OpenAI Chat**、**OpenAI Responses**、**Anthropic** 与 **Gemini** 四大协议（支持 DeepSeek、OpenRouter、Ollama、LM Studio 等）。MCP 默认关闭，启用前经过 SHA-256 指纹校验，并对工具说明做哈希绑定防投毒、超阈值自动延迟加载。
- **纯本地优先，可选零知识端到端同步** — 不注册账号、无遥测即可使用全部核心能力。可选自托管 Cloudflare Worker（`account/`）跨设备同步非敏感配置；API Key 默认留在本机，开启同步时在客户端以 **Argon2id + XChaCha20-Poly1305** 端到端加密。权限规则、沙箱、MCP 命令、电脑操作与本机路径永不同步。

---

## 第一次使用

1. [下载安装](https://dajieguo.dev/download)桌面应用。打开「离线演示」，无需密钥即可体验文件编辑和还原。
2. 处理真实项目时，先添加模型服务，再点「测试连接」。这一步会向选定模型发送一条短消息，可能产生少量费用。
3. 打开一个临时项目，从小修复开始。合入前查看改动并运行项目测试。

### 从源码运行离线演示

准备好 Rust 1.100+ 和[本机编译环境](CONTRIBUTING.md)，在仓库根目录执行：

```sh
cargo run --locked -p djg-cli -- demo --auto
```

首次编译需要下载依赖；演示本身用脚本模拟模型，在临时目录里对 `message.txt` 做真实文件操作。实测一两秒内即可跑完三步：

1. **工作区可写** — 自动修正文件，全程没有向人发起提问。
2. **恢复点还原** — 从恢复点恢复原文件，逐字节核对通过。
3. **只读沙箱拒绝** — 同样的写入操作被策略当场拒绝，文件保持原样。

演示过程中一旦出现任何等待人工输入的请求即判定失败，也不会触碰你的正式项目或配置。

---

## 用命令行或你自己的程序跑无人值守

从当前仓库本地安装命令行：

```sh
cargo install --locked --path crates/djg-cli
```

常用无人值守命令：

```sh
# 指定全自动模式、沙箱与精简工具集，无头跑完一条任务
djg run --mode auto --sandbox workspace-write --tools code \
  "修好 shipping.py 的边界 bug 并跑通测试"

# 运行前只读预览 Profile 与工具规则（不启动模型、不改配置）
djg run --profile plan-execute-verify --preview-profile

# 进一步收窄工具范围（作用于本次进程及其子任务，禁止规则优先）
djg run --mode auto --sandbox read-only \
  --allow-tool read --allow-tool glob --allow-tool grep \
  "追踪命令行入口"

# 面向脚本 / CI 的单次非交互执行，输出 JSON Lines 事件
djg exec run --mode auto --sandbox workspace-write --json \
  "为下个版本更新 CHANGELOG"

# 只读审查当前 Git 暂存区改动（规划模式 + 只读沙箱，不改源码）
djg exec review --staged

# 启动 stdio 上的 JSON-RPC 2.0 客户端服务（默认不开网络端口；预览）
djg serve --stdio

# 检查沙箱可用性与精简诊断（不含路径、地址与密钥）
djg doctor
```

| 场景 | 使用方式 |
| --- | --- |
| **可嵌入 Rust SDK 与独立示例** | 通过 `djg-sdk` 把运行时嵌进你自己的程序（最小默认依赖不带 GPUI、Office 或电脑操作）。直接运行离线独立示例：`cargo run --manifest-path examples/unattended-shipping/Cargo.toml`；也可按 [examples/README.md](examples/README.md) 在仓库外固定提交引用复现（免账号、免密钥、零审批回调）。 |
| **多目录工作区** | 在侧栏点击 **工作区 → 管理工作区**，或使用 `djg workspace`。关联后端、前端与文档目录并保留独立的 `workspaces/<项目 ID>/workspace.md` 记忆，用 `djg run --workspace ID` 发起运行。 |
| **独立 Git Worktree** | 并行跑多个自主任务时隔离到各自 Git 工作树，核对结果后再合回主分支。 |
| **成本中心与预算** | 基于本地 SQLite 请求账本设置预算上限，查看单次请求的用量与估算费用。 |
| **办公模式（Office 与 PDF）** | 用纯 Rust 读写、编辑 Word、Excel、PowerPoint 或阅读 PDF。二进制文档请保留原件。 |
| **技能中心与软链接同步** | 统一管理可复用技能并通过软链接同步给多个 AI 工具，支持 `skill_search` 按需检索。 |
| **可组合 Rust 插件** | 在**设置 → 插件中心**查看随包附加的 `evidence`、`no-exec`、`tdd` 与 `concise` 插件。`djg plugins list` 列出附加插件，`djg plugins` 查看宿主依赖图。参阅[插件开发指南](docs/plugin-development.md)和[社区 Rust 插件库](https://github.com/dajieguo-dev/dajieguo-plugins)。 |

> **状态说明：** 上文标为*预览*的能力——Rust SDK、stdio 服务、Harness Profile 与运行监控——都是 [v0.24.0](packaging/release-notes/0.24.0.html) 之后开发分支上的新增项，现有桌面与普通 CLI 的默认权限行为保持不变。「预设边界 → 无人值守执行 → 独立验证 → 结果与花费」的端到端验收是我们当前工程主线，详见[无人值守交付设计](docs/design.md#unattended-verification)与[预览边界说明](docs/design.md#runtime-preview)。

---

## 平台支持与使用边界

| 能力 | macOS（11+） | Linux（glibc ≥ 2.35） | Windows（10+ x64） |
| --- | :---: | :---: | :---: |
| GPUI 桌面端（`dajieguo`）与 CLI（`djg`） | ✅ | ✅ | ✅ |
| 操作系统命令沙箱 | Seatbelt（`sandbox-exec`） | Bubblewrap（`bwrap`，用 `djg doctor` 检测） | 暂无（无沙箱时拒绝无人值守定时 `bash`） |
| 纯 Rust Office 与 PDF 套件 | ✅ | ✅ | ✅ |
| 关窗后定时任务继续运行 | 支持，需启用后台常驻 | 关窗退出 | 关窗退出 |
| 独立 Chrome / Edge 自动化（实验） | 需安装浏览器 | 需安装浏览器 | — |
| 原生电脑操作 | macOS 13+（`djg-computer-helper`） | — | — |
| 应用更新 | Sparkle（EdDSA） | 应用内更新源提示 | 应用内更新源提示 |

**使用边界：**

- **本地存储不等同于本地推理。** 会话与账本保存在本机，但请求与所读上下文会发往你选择的模型服务，已启用的 MCP 工具也会收到相应参数。详见[隐私说明](https://dajieguo.dev/privacy)。
- **工具名单不等于系统隔离。** 允许名单只过滤工具名，管不到命令内部能访问哪些文件或网络地址，需配合操作系统沙箱一起使用。可用 `djg doctor` 查看沙箱探测结果；定时任务的 Shell 命令必须在可用沙箱中运行。缺少沙箱、旧任务选择「无沙箱」或请求脱离沙箱时，都会拒绝命令。
- **副作用与现场恢复范围。** 恢复点只覆盖受支持的文件编辑；Shell 命令、外部服务和二进制办公文档可能产生无法撤销的副作用。长时间任务建议在一次性 Worktree / 分支中运行，二进制文档请提前备份原件。
- **验证看证据，不看自述。** 模型自称成功不等于测试通过。独立验证与「运行状态 ≠ 验证结论」属于我们的路线图目标与预览能力，关键交付物请用自己的测试再确认一次。
- **可选同步范围严格受限。** 无需登录即可使用全部核心功能。目录路径会随请求发送给模型；`workspace.md` 仅在启用记忆且接收方允许时发送。

---

## 架构总览

| 目录 | 职责 |
| --- | --- |
| [`crates/djg-protocol`](crates/djg-protocol) | 独立版本化的驱动器与客户端协议类型（预览）。 |
| [`crates/djg-sdk`](crates/djg-sdk) | 可嵌入的轻量 Rust SDK：内存会话、运行控制、限额与诊断（预览）。 |
| [`crates/djg-core`](crates/djg-core) | 纯逻辑引擎：事件溯源会话、Turn/Step 循环、工具管线、上下文压缩、权限、Profile 与定时任务规则（无 UI 与网络依赖）。 |
| [`crates/djg-plugins`](crates/djg-plugins) | 默认插件：四大 LLM 协议、内置工具、Seatbelt/Bubblewrap 沙箱、恢复点、SQLite 工作台与成本账本、纯 Rust Office 套件及 E2EE 同步。 |
| [`crates/djg-app`](crates/djg-app) | GPUI 原生桌面工作台（`dajieguo`）。 |
| [`crates/djg-cli`](crates/djg-cli) | 共享同一引擎的命令行（`djg`）：交互会话、无头 `run` / `exec`、`demo --auto` 与 `serve` stdio 服务。 |
| [`crates/djg-computer`](crates/djg-computer) & [`crates/djg-computer-helper`](crates/djg-computer-helper) | 电脑操作协议/客户端与独立签名的 macOS 辅助进程。 |
| [`crates/djg-l10n`](crates/djg-l10n) | 10 语言编译期 `t!` 宏、系统语言检测与单位格式化。 |
| [`account/`](account/README.md) | 可选自托管的 Cloudflare Worker + D1 + Durable Objects 同步服务。 |

更完整的模块边界与设计说明见 [docs/design.md](docs/design.md)。

---

## 参与贡献、安全与许可

- **参与贡献** — 阅读 [CONTRIBUTING.md](CONTRIBUTING.md)，浏览 [examples/README.md](examples/README.md)，并查看[无人值守交付设计](docs/design.md#unattended-verification)。
- **社区准则** — 请遵守 [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md)。
- **安全反馈** — 敏感问题请通过 [SECURITY.md](SECURITY.md) 私下报告。
- **更新记录** — 近期变更见 [CHANGELOG.md](CHANGELOG.md)。
- **开源许可** — [MIT](LICENSE) · [第三方署名与许可](NOTICE)
