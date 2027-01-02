# Dajieguo 设计文档

> 大结果，一款让你同时管理多个项目、可控地执行任务、持续交付工作成果的本地 AI 编程工作台。

桌面应用 `dajieguo` 和命令行 `djg` 共享 Rust 引擎，桌面界面采用 GPUI。本文描述现有实现和标明待发布的设计。多项目工作台（任务中心、成本中心、检查组、恢复预检、离线演示）的落地方式见 4.4、4.10 至 4.13 与第 5 节。

## 1. 目标与边界

用户按项目组织会话，选择模型、权限和可用的沙箱，查看每次工具调用的结果，并可按计划运行任务。

- 模型无关的通用框架：不预置默认服务商或默认模型，原生支持 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 与 Gemini 四种协议，兼容 OpenAI、DeepSeek、OpenRouter、Moonshot、Qwen、智谱、SiliconFlow、Ollama 等任意端点。
- 会话 = 追加写入的事件日志；UI、续聊、压缩、回放都由日志派生（"模型可见即已记录"）。
- 工具有统一管线：`pre → permission → execute → post`；默认按逐步确认规则审批写入和命令，macOS 默认启用命令沙箱。
- 内核是库（`djg-core`），GUI 与 CLI 只是两个前端，复用同一套引擎。
- 多个项目、多个会话、定时任务与检查组各有稳定的身份，由工作台状态库统一编号；「我的工作台」在一处看状态、审批、暂停、停止（4.11）。每次真正发往模型服务的请求先过本地账本，成本与效率中心按它汇总、按预算拦截（4.12）。

**v0.1 不做的**（见第 9 节路线图）：MCP、Anthropic 原生协议、ACP 驱动外部 Agent、Linux/Windows 沙箱、Docker 会话沙箱、插件热加载、远程服务（HTTP/JSON-RPC）。

## 2. 参考项目评估：用谁、怎么用

| 项目 | 许可证 | 语言 | 结论 | 用法 |
| --- | --- | --- | --- | --- |
| **DeepSeek Harness（dsh）** | MIT | TS | **主参考（架构与语义）** | 抄「设计」不抄代码：事件溯源、turn/step 生命周期、工具契约与描述、权限/沙箱三档、压缩、技能、子 Agent、DeepSeek 协议细节（`reasoning_content` 回传、缓存命中统计、错误分类） |
| **Codex CLI** | Apache-2.0 | Rust | **主参考（Rust 实现模式 + 沙箱）** | macOS Seatbelt 策略（`sandbox-exec` + deny-default SBPL）按其思路重写并保留署名；审批/升级（escalation）语义；SSE 重试策略。不整包引入：它与 OpenAI Responses API、100+ crate 深度耦合 |
| **gpui-component / gpui-kit** | Apache-2.0 | Rust | **直接依赖（UI）** | `gpui-kit =1.2.0`（内含 gpui 0.3.0 + gpui-component 1.2.0）。与本机 `tokening`、`ir-desktop` 同版本，样式与用法直接对齐 |
| **Goose** | Apache-2.0 | Rust | 次参考 | Provider 流式解析的边界情况、扩展（MCP-first）的组织方式；v0.5 接 MCP 时重点看 |
| **OpenHands** | MIT | Py/TS | 次参考（v0.6） | 事件流 + 每会话 Docker 沙箱 + ACP；等做容器沙箱时再深入 |
| **OpenCode** | MIT | TS | 次参考 | Plan/Build 双模式的交互手感；models.dev 模型元数据（上下文窗口等）思路 |
| **Aider** | Apache-2.0 | Py | 概念借鉴（v0.6） | repo-map（tree-sitter + PageRank）、git 自动提交 |
| **Cline** | Apache-2.0 | TS | 概念借鉴（v0.5） | Plan/Act、检查点（shadow git）、逐请求成本透明 |
| **Zed Agent** | GPL-3.0 | Rust | **只看交互，不拷代码** | GPL 与本项目 MIT 不兼容；ACP crate（Apache-2.0）可在 v0.5 作为依赖使用 |
| Qwen Code / Kimi CLI / ZCode / MiniMax / MiMo | 各异 | TS | 不参考 | 多为 Gemini CLI/OpenCode 的换皮或绑定自家模型，增量价值低；且 Qwen 免费 OAuth（2026-04-15）、Gemini CLI 免费档（2026-06-18）已终止 |

**结论**：设计以 dsh 为蓝本，实现以 Codex/Goose 的 Rust 模式为参考，UI 完全建立在 gpui-kit 之上，
不直接复用任何整块第三方源码（语言/协议耦合太深，重写比适配快）。需要 vendoring 的唯一例外是 Seatbelt 基础策略思路，已按自己的需求重写。

踩坑清单（已在设计中规避）：

- 不绑死单一厂商（Codex 的模型锁定）：协议适配器与 Provider 配置分离，换模型只改配置。
- 不依赖免费额度类的外部能力（Qwen/Gemini 免费档已终止）。
- 不基于已归档项目（Roo Code 已于 2026-05-15 归档）。
- dsh 仍在预览、破坏性变更多：只借鉴其稳定的概念，不跟随其 API。

## 3. 总体架构

```
┌───────────────────────── djg-app (GPUI) ─────────────────────────┐   ┌─ djg-cli ─┐
│ AppShell → Sidebar / ChatView / Inspector / Settings             │   │ run/list  │
└───────────────▲──────────────────────────────────────────────────┘   └─────▲─────┘
                │ HarnessEvent（async_channel）  │ Harness API                │
┌───────────────┴────────────────────────────────┴───────────────────────────┴──────┐
│ djg-plugins：默认能力组合                                                             │
│  llm: 4 种协议 │ tools: bash read write edit glob grep ls todo question fetch …      │
│  permission │ sandbox(seatbelt) │ config/credentials │ store(jsonl) │ prompt │ skills │
├────────────────────────────────────────────────────────────────────────────────────┤
│ djg-core：引擎                                                                       │
│  message/event/session │ Agent（turn/step 循环）│ ToolRegistry + Pipeline + Hook      │
│  LlmAdapter/ProviderDirectory │ Interactions │ Jobs │ Compaction │ Transcript 投影    │
└────────────────────────────────────────────────────────────────────────────────────┘
```

### 3.1 Crate 划分

| crate | 职责 | 依赖约束 |
| --- | --- | --- |
| [`djg-protocol`](../crates/djg-protocol/src/lib.rs) | 协议版本、工具定义与身份、模型引用、回合驱动接口和可序列化的请求与动作 | 只依赖 serde、serde_json 和 async-trait，独立于运行时与桌面端 |
| [`djg-sdk`](../crates/djg-sdk/src/lib.rs) | Rust 客户端、会话、运行与取消 | 依赖 core、protocol、Tokio 和 UUID，无桌面和默认宿主依赖 |
| `djg-core` | 类型、事件、会话、Agent 循环、各类 seam（trait）、注册表、Hook、投影，定时任务的规则与「下一次什么时候跑」的计算（`schedule`），以及工作台用到的纯规则：运行控制（`control`）、权限能力摘要（`capability`）、任务状态判定（`runstate`）、检查日报的归集（`report`）、记账接口（`billing`） | 不依赖 reqwest/gpui，纯逻辑，可单测 |
| `djg-plugins` | 所有默认实现：四种协议的 LLM 适配器、工具、权限、沙箱、存储、配置、提示词、技能、定时任务调度器，以及工作台状态库（`workbench`）、请求账本（`billing`）、存储统计（`storage`）与离线演示的内核（`demo`） | 依赖 core；不依赖 GUI |
| `djg-cli` | 无界面前端（`djg run`、`djg sessions`、`djg config`） | core + plugins |
| `djg-app` | GPUI 桌面应用（macOS、Windows、Linux；平台差异见 4.4、4.10 与 10 节） | core + plugins + gpui-kit |
| `djg-computer` | 电脑操作的协议（`proto`）与主程序一侧的客户端（`client`，负责找到并拉起辅助进程、收发请求） | 只依赖 serde / tokio，不碰系统接口 |
| `djg-computer-helper` | 电脑操作辅助进程 `dajieguo-computer`（打成独立的 `大结果 Computer.app`）：截屏、读界面结构、动鼠标键盘 | 仅 macOS，直接调系统接口，不依赖 core / plugins |

### 3.2 「可插拔」怎么在 Rust 里落地

桌面和 CLI 共用 [default_plugins](../crates/djg-plugins/src/plugins.rs)。运行 `djg plugins` 可离线查看默认安装顺序。每个进程可以从默认组合出发，增加、原位替换或移除具名插件，再交给 `boot_with_plugins`。内核也可单独使用 `PluginSet<C>` 自选宿主环境。

- `Plugin<C>` 在启动时接收构建器和宿主环境的可变借用，返回构建器或错误。先检查缺失依赖和环，再依次安装已满足依赖的最早注册项。替换项自行声明依赖。安装器应避免不可撤销的副作用，失败时没有事务回滚。
- 存储、模型目录、沙箱、角色、技能、项目数据源、子任务后端和自动压缩保留策略等使用 trait 单例。重复注册时 `try_build` 报告冲突的组件和两个来源。替换默认实现用 `PluginSet::replace` 替换整个具名插件。宿主仍能在安装之后强制绑定账本和权限。协议和工具组可独立删换，工具、协议、提示片段可按名字原位替换。`try_build` 拒绝重复的静态工具名、协议、钩子及提示片段标识。桌面端读取实际装载的协议。
- 原生 Rust 插件与宿主同权，只编译可信实现。不会扫描项目目录加载动态库。外部工具走 MCP，运行中按配置和项目范围发现。宿主在插件之后绑定账本和审批钩子。可运行的[集成示例](../crates/djg-plugins/tests/plugins.rs)展示了怎样换成内存存储、替换提示、移除工具和收窄权限。

### 3.3 社区插件中心

[community](../crates/djg-plugins/src/community/mod.rs) 作为主版本插件注册可组合的功能附加插件（行为提示与工具限制），设置与 `djg plugins` 子命令共享本机状态。原以 `codex`、`dsh`、`pi` 命名的伪 Harness 工作流插件已退役，其有效调度与恢复策略沉淀为主循环的可配置项（见 4.2）；加载旧 `state.json` 或刷新旧远端清单时会自动过滤已退役的 Harness 条目并保留已安装的附加插件。随包清单提供 `evidence`、`no-exec`、`tdd`、`concise` 四个功能性附加插件。详见[插件开发指南](plugin-development.md)。

- 首次可使用随包清单。用户刷新时通过现有代理配置从 GitHub 的 `dajieguo-dev/dajieguo-plugins/main/catalog-v2.json` 获取完整清单，限制 512 KiB。按 ID、版本、类型、SHA-256 和接口校验整批候选，失败保留原配置；远端清单解析后过滤已退役的 `codex` / `dsh` / `pi` Harness，并补齐远端缺失的内置附加插件。HTTPS 与仓库维护者是信任来源，摘要仅用于完整性检查。
- [运行时](../crates/djg-plugins/src/community/runtime.rs) 用 wasmi 在受限无导入实例内预演四个状态位的 16 种组合。自定义原生或兼容工作流仍可通过 `djg_drive` 导出状态转移，宿主从初始状态穷举每个可达状态的 15 个信号并拒绝非法动作和越界状态。每轮独立推进状态，工具限制取交集，预算取更小值。回合守卫在取消、失败或完成时释放版本引用。活跃父回合的子回合继承其版本。切换从新回合开始生效。
- 候选清单、安装选择及上一版本放在 `<数据目录>/plugins/state.json`，不参与账号同步。写入持进程内锁和 `center.lock`，重读比对界面快照并校验后原子替换，成功后才发布到内存。桌面端每秒检查本地文件时间和长度。热加载失败保留上次可用状态，启动时状态损坏则暂停工具，用户可在设置中确认备份并重置。

#### 主循环执行与恢复策略

- [引擎](../crates/djg-core/src/agent.rs) 与[调度器](../crates/djg-core/src/agent/dispatch.rs) 直接内置原本分散在工作流插件里的调度与恢复能力，作为 `RuntimeSettings` 与 `[agent]` 配置分片的一等选项暴露在「设置 → Agent → 执行与恢复策略」（支持一键恢复默认）。若仍挂载了自定义 `WorkflowTurn`，其非 `Inherit` 指令会覆盖主循环默认值。
- 7 项配置与默认取值均由 [`benchmarks/strategy-bench`](../benchmarks/README.md) 基准测试验证：`tool_dispatch_strategy = "rolling_ordered"`（可选 `rolling_ordered` / `parallel_ordered` / `batch` / `serial`）、`max_parallel_tools = 8`、`overflow_prune_tool_outputs = true`、`retain_recent_users_after_compaction = true`、`commit_ready_summary_on_stop = true`、`drain_system_mail_before_stop = true`、`truncated_tool_calls = "regenerate"`（可选 `regenerate` / `fail_each`）。

### 3.4 完整回合驱动和受限策略

[`AgentDriver`](../crates/djg-protocol/src/driver.rs) 由可信原生插件通过 `HarnessBuilder::agent_driver` 注册。宿主校验驱动 ID、单例和所需协议版本，同主版本且所需次版本不高于宿主即可使用。旧插件继续从 `djg_core` 导入原类型。未安装完整驱动时沿用原循环，社区 Wasm v1/v2 的导出和信号编号保持不变。两类驱动并用时，完整驱动决定每次推进的动作，社区快照继续约束工具可见性、提示、限额、模型请求恢复与批内调度。手动压缩和定时等待仍由宿主独立处理。

[宿主适配](../crates/djg-core/src/agent/driver.rs) 每回合从空状态启动，驱动每次接收一个事件、运行标识、步数、引导和上次返回的 JSON 状态，再给出新状态与一个动作。推进计入角色和宿主的步数上限。支持直接完成、等待、读取文本上下文、手动压缩、刷新会话检查点、调用模型、执行或拒绝完整待定批次，以及按工具身份主动调用。子任务和提问复用已开放的工具。检查点返回当前会话事件序号，驱动状态只在回合内存活。自选模型限于当前服务商已登记且无需额外确认的模型，子任务和定时任务不能改选。

插件只在可信宿主内运行。每次调用仍走同一审批、上下文排除、执行和结果管线。待定批次不能被覆盖，非法转移、异常、取消或超限时未执行项逐个补齐结果。异步驱动与 Hook 等待均受取消令牌约束。阻塞原生线程的代码无法由协作式取消抢占。协议消息可序列化，当前没有对外开放进程间驱动服务。

### 3.5 工具身份和能力

`resolved_tools` 和 `resolve_tool` 返回实现与定义。定义身份由提供插件、来源、名称和版本摘要组成。静态工具按注册实例与显式修订号缓存，动态工具每次按会话解析，保持静态优先和来源注册顺序。模型请求绑定该次定义，在准备审批和实际执行前重新校验身份与可见性。变更后旧调用返回错误。旧工具的基础能力由分类和内置别名推导，额外副作用单独审批。动态工具和增加额外行为的工具保守串行。重复查询检测和工作流编辑信号以同一批定义为准。

<a id="runtime-preview"></a>

### 3.6 本地运行时预览

以下接口在 v0.24.0 之后加入。驱动协议与客户端协议分别协商版本。预览期采用固定源码提交，尚未发布独立 Cargo 包。

- **Rust SDK**　`Client::run_text` 先订阅低频事件，再提交消息。队列按消息编号保存内存通知，真正启动时返回 `RunTarget`。终态和复读中止同时核对会话、运行编号。出队前删除消息会结束等待，暂停队列保留等待。停止只作用于指定运行，同轮停止允许旧修订号，暂停与继续要求最新版本。
- **Profile**　`djg run --profile reviewer --preview-profile` 预览本次配置和工具规则。支持内置名称和 JSON 文件。省略 `allow_tools` 表示不额外收窄，显式空数组禁用全部工具。工具许可取交集，拒绝与确认取并集。步数和并发上限与宿主设置取最小值，子任务继续受限。`default` 使用默认循环，`reviewer` 使用只读审查驱动，限制为 read、ls、grep。`plan-execute-verify` 是写操作与命令确认及步数/并发限制预设（`description()` 已明确说明），本身不附带独立验证器；独立验证通过下方 `TaskRunSpec.verification` 或 CLI `--verify-*` 参数配置。
- **stdio**　`djg serve --stdio` 只接收按行分隔的 JSON-RPC 2.0 请求，单行上限 1 MiB，输入队列 32 帧。合法握手后在 blocking 线程池组装[无界面宿主](../crates/djg-plugins/src/boot.rs)，避免磁盘/SQLite 初始化占用 tokio 工作线程。会话通过 `JsonlStore` 落盘到 `<DAJIEGUO_HOME>/sessions/`，跨进程重启后仍可恢复会话、历史分页/补读与已完成轮次的原终态；重启时仍无 `TurnFinished` 且本进程无活跃运行的轮次返回 `interrupted`（`failure: "process_interrupted"`），不永远卡在 Running。工作区必须在启动目录内，跨进程写锁沿用会话存储锁。复用本地模型配置、项目模型偏好、权限与请求账本；启动运行会向所选模型发送消息，可能产生费用。未注册工具、MCP、工作区提示或桌面服务。
- **客户端调用**　按[公开类型](../crates/djg-protocol/src/client.rs)发送 `initialize`，以返回的能力为准（`initialize` 另声明 `queue_limits`）。`session/create`、`session/list`、`session/resume` 操作持久会话；`run/start` 忙时拒绝排队，模型数据接收方变化未确认时拒绝（`unauthorized`），成功时返回可直接用于 `run/cancel` 的 `target`。`run/status`/`run/result` 从内存权威记录或磁盘会话日志查询终态，不依赖实时流。支持 `approval/resolve`、`question/resolve`（核对 `interaction_id`、`call_id`、`root_session_id` 与权限版本），以及 `run/cancel` 按 `(root_session_id, run_id)` 精确归属。stdout 独立 writer 采用「控制车道 + 事件车道」双队列：事件车道同时受字节上限（默认 4 MiB）与条数上限（默认 1024，瞬态另限 512 条）约束；持久事件超限先腾退瞬态再丢弃并发送显式 `event/gap`（含 `after_seq`/`from_seq`/`to_seq`/`reason`），控制车道（RPC 响应、`run/finished`、`result` 终态、审批请求、`event/gap`）优先写出不被饿死。补页可用固定序号上界 `replay_until_seq` 与可选 `replay_limit` 按 `next_after_seq` 游标翻页。细节见[客户端协议](../bindings/README.md)。
- **多语言客户端**　Python、TypeScript／JavaScript 和 Go 使用同一套 stdio 客户端协议，按握手能力调用。三者把子进程启动、`initialize` 就绪与普通请求超时预算分开，stderr 接 PIPE 并持续排空到 64 KiB 尾部环形缓冲，超时错误写明阶段、已等待时长、预算、子进程退出状态与 stderr 尾部。三端订阅统一按 `(session_id, seq)` 去重、以显式 `event: "event_gap"`（`category: "gap"`）报告缺口，提供一致的 `read_events_page`/`read_events` 按序号补读与 `get_terminal` 终态核对。用法、对照表、安装与预览兼容承诺见[客户端目录](../bindings/README.md)。
- **运行监控**　采集有运行身份的结构化事件，每个追踪器最多保留 512 条活动。固定历史时只读取本轮事件区间，旧日志使用已提交的起止边界。缺失的瞬态数据不能重建。最近进展取事件时间，摘要从正在展示的快照脱敏生成。历史与冻结视图不能控制运行。

<a id="unattended-verification"></a>

### 3.7 无人值守交付验证（v0.25.3）

**约束**　每份报告只回答一个问题，即指定运行结束时，宿主能否确认交付物满足约定。运行终态、验证结论和实际写入次数分别记录。只有运行正常完成、无人工介入、验证通过且满足任务约束，才计入无人值守交付成功。运费任务还要求恰好写入一次，验证器文件保持原样。

#### 同一会话内的验证时机

v0.25.2 的 [SDK](../crates/djg-sdk/src/unattended.rs) 收到 A 的 `TurnFinished` 后等待整个会话 `wait_idle()`。[执行循环](../crates/djg-core/src/agent.rs) 会先连续处理队列中的 B。已复现 A 零写入、B 运行期间文件被改好、A 最后报告通过。仅删除空闲等待仍会让验证与 B 的写入竞争。

保留 `run_unattended_and_verify` 的 `FnOnce(&Path)` 签名和借用局部变量的能力。由引擎安排同一会话的执行顺序，SDK 持有并调用验证器。引擎不依赖 SDK 的报告类型。

1. **提交**　给需要验证的请求附加一次性的进程内通知。排队时沿用 `Control::starts` 的消息编号，重排跟随消息，删除时关闭通知。直接启动和出队启动都在 `begin` 中绑定本次 `RunTarget`，在派发工具之前完成登记。普通 `run_text` 和未附验证器的请求无需等待验证。
2. **交接**　A 写入终态、完成本轮收尾后，在 `drive` 取下一条消息之前通知 SDK。保留会话写权，释放控制互斥锁，允许查询和排队。A 已结束，针对 A 的停止、暂停和继续返回 `AlreadyDone`。队列自身的暂停、恢复和清空仍按原有规则处理。
3. **取证**　SDK 核对终态的根会话和运行号，通过本轮启动时绑定的通知领取工作区，并调用一次验证器。回调返回或异常展开时，作用域守卫通知引擎继续。写权仍由执行循环管理，直到队列暂停或清空。回调只能读证据，不能等待本会话下一个任务。无验证器时直接记录 `Unverified`。
4. **失效**　通知接收端释放时结束等待。交接采用“待领取 → 已领取 → 已释放”或“待领取 → 已过期”两条互斥路径。领取阶段限时 5 秒，超时与领取必须原子互斥。过期后引擎继续，迟到的 SDK 返回 `NeedsReview`，不得再读实时文件。原入口 `run_unattended_and_verify` 为兼容非 `'static` 借用闭包，领取后仍在当前任务直接调用回调；带回调超时的入口见下节。回调 panic 时释放守卫并传播异常。缺终态或引擎异常退出时关闭通知并返回错误，不能继续等全局总线。

这一顺序只约束同一会话。独立验收使用每个任务独占的临时工作区。其他会话、后台进程或外部编辑器可同时改写共享目录，宿主无法确认来源时应返回 `NeedsReview`。本版不提供跨进程文件快照。

#### 运行跟踪、回调超时、证据与恢复（A01–A10）

- **按运行号订阅与有界事件流**：`Bus` 订阅队列有界（默认 `DEFAULT_BUS_QUEUE_CAPACITY = 4096`，可用 `Bus::with_capacity` / `HarnessBuilder::event_bus` 定制），满时淘汰最旧未读项（按运行订阅优先保护 `TurnFinished`），累计进单条合并的 `pending_gap`，缓存与缺口内存均有界。`Bus::subscribe_run(&RunTarget)` 只投递本根运行事件；`run_text` 改走 `submit_tracked_user` 使用该订阅，遇 `Gap` 回读已持久化事件兜底。`BusReceiver::next_item()` 返回 `BusStreamItem::{Event, Gap(EventGap)}`，旧 `recv` 系列签名不变；`RunEventStream::backfill` 通过 `read_persisted_range`（及 `replay_events`）按 `seq` 补读已提交历史并返回 `live_switch_seq` 作为历史/实时切换点，按 watermark 去重。`HarnessEvent::is_transient()` 区分未落盘的流式增量与已落盘事件。
- **验证器回调超时**：`VerifierOptions { timeout }`（默认 30s）配合 `Client::run_unattended_and_verify_with_timeout` / `run_unattended_and_verify_with_options`（闭包要求 `Send + 'static`）把回调放进 `spawn_blocking` 并包 `tokio::time::timeout`；超时立即 drop 守卫放行同会话后续排队运行，迟到结果随分离任务丢弃，不覆盖后续运行状态或证据。超时本轮 `verification.status` 为 `NeedsReview`、`verification_timed_out = true`。
- **结构化限制原因**：`djg_core::restriction::LimitationKind`（`permission_denied`、`budget_exceeded`、`invalid_arguments`、`execution_failed`、`cancelled`、`workspace_conflict`）在权限拒绝、预算、参数、执行错误与取消的边界写入 `RestrictionDetail`；`UnattendedReport` 保留原 `restrictions: Vec<String>` 并新增 `restriction_details`。
- **子任务合并与证据持久化**：`Harness::collect_subtask_evidence(root_session_id, run_id)` 汇总本根运行各层子会话的修改文件、恢复点、工具统计、Token 与按 `RequestLedger::estimate_cost` 估算的费用（`units` 为 1e-12 主单位），并给出根+子合并视图 `RunDeliveryTotals`。`RunEvidence` 原子写入 `<store.artifact_dir(session_id)>/run-evidence/<run_id>.json`（Unix 0600、临时文件 + `sync_all` + rename），记录输入摘要（SHA-256、长度与最多 160 字摘要）、修改文件、验证结果、费用、限制与冲突、终止原因，经 `load_run_evidence` / `list_run_evidence` / `Harness::run_evidence` / `Client::run_evidence` 读取。
- **中断后的安全恢复**：写工具在 `execute` 前原子写入 `<session.artifact_dir()>/tool-intents/<sha256(call_id)>.json` 意图记录（含预期写入后 SHA-256 与长度、权限版本与模式），回执落盘后标记 `closed = true`。显式调用 `recover_interrupted_tools`（`djg_core::recovery`、`Harness` / `Client` 同名方法）时：已有回执直接复用；权限版本或模式已变则拒绝执行并补拒绝回执；磁盘状态与预期一致则只补确认回执（`confirmed_from_disk`）不重写；不一致或无法核对则以 `outcome_unknown` 结束，绝不重复执行副作用。
- **意图关闭时序与回执三态（v0.25.10）**：意图只在工具回执**已经落盘**时才关闭——`Session::tool_receipt_state(call_id, run_id)` 以 `saved_events` 前缀为准区分 `Saved`（已落盘）/ `Pending`（回执追加失败，只在内存里）/ `Missing`。`commit_call` 遇到 `Pending` 保留意图并记警告，不提前关闭。恢复扫描按三态判定：`Saved` → 以 `already_recorded` 关闭，既不核对磁盘也不重写；`Pending` → 保留意图、不补第二条回执，等保存成功后再按回执关闭（此刻若去核对磁盘，进程重启后内存回执消失，会留下两条互相矛盾的回执）；`Missing` → 走上面的授权与磁盘核对分支。反例回归：意图若在回执落盘前被关闭，恢复扫描会跳过这笔写入。 恢复补写回执同样要求持久化成功。若存储仍不可写，保留意图并报告错误，下一次启动后仍可核对。
- **跨会话工作区冲突**：进程级 `WorkspaceWriteTracker` 结合文件观察器基准哈希做写前检查。`WorkspaceConflictPolicy` 为 `Warn`（默认，放行并记警告事件、证据 `needs_review = true`）、`Error`（拒绝写入）或 `Isolate`（拒绝共享目录冲突写入并提示用 worktree，已隔离根目录可 `register_isolated_root` 豁免）；隔离工作树由宿主用 `djg_plugins::worktree::create` 创建后以独立路径建会话。SDK 经 `set_workspace_conflict_policy` / `configure_session_run` 设置。
- **取消优先级统一**：core 内含取消分支的 `tokio::select!`（审批提问、旁白提问、子任务等待、队列暂停、轮次超时、工具执行、LLM 重试与压缩退避、多模型比较）统一加 `biased;` 且取消分支在最前，退避前做 `is_cancelled` 预检，重试退避统一走 `djg_core::wait_backoff_or_cancel`；旁白提问任务开头先检查取消消息避免已取消仍发模型请求。
- **独立验证结果分级**：`VerificationGrade`（`passed` / `failed` / `unverified` / `needs_review`）由 `compute_verification_grade` 按执行终态、验证报告和证据计算；`Harness` / `Client` 提供 `verification_grade_for_run`、`latest_verification_grade`、`task_run_verification_grade(&RunRecord)`、`task_verification_grade(&Task)`，供任务列表与结果卡片直接展示。
  - **证据与运行严格绑定（防跨轮错配）**：`RunRecord` 新增可选 `agent_run_id`（`Option<Uuid>`，`snake_case`，旧 JSON 兼容）。定时任务在 `claim` 时把首轮 `schedule_run_id`（即记录 `id` 解析出的 UUID）随占下记录同笔落盘为 `agent_run_id`（首轮 `agent::begin` 直接采用该 `schedule_run_id`），结束时兜底补写，重启恢复时把遗留 `running` 记录标为 `interrupted` 并回填可解析的运行号；`open`/`record` 复用同轮记录匹配，绝不写到下一轮。查询验证结论统一走 `bound_evidence_index`：有目标 `run_id`（显式 `agent_run_id`、可解析为 UUID 的 `RunRecord.id` 或调用方 `run_id`）时只采用 `session_id` 与 `run_id` 均一致的证据；本轮缺证据一律返回 `Unverified`（或按调用处明确传入该轮自身证据计算），执行终态 `status` 保留 `run_record` / `latest_run` / 会话事件的原始终态（`Failed` 仍为 `Failed`），绝不按时间最近或会话最新证据回退（结果卡片、任务中心 `GradeQuery`、定时生命周期、运行对比、完成通知与 SDK 的 `task_*` 接口一致遵守）。`latest_run_evidence` / `latest_verification_grade` 仅保留其名字声明的「最近一次有证据运行」语义，不作为指定运行的回退。
  - **旧记录无显式 `run_id` 的唯一确认判据**（`bound_evidence_index`，须同时满足）：① `session_id` 非空且一致、记录终态非 `running` 且 `at_ms > 0`；② 证据区间与记录区间 `[at_ms, finished_at.unwrap_or(at_ms)]` 相交（两端仅容差 5 秒吸收毫秒舍入）；③ 该记录窗口内相交的同会话非 `running` 证据**恰好 1 条**（存在第 2 条同窗证据即判歧义）；④ 候选证据执行终态与记录终态完全一致。任一不满足不采用证据（`Unverified`）。

#### 每条交付要求配独立证据（v0.25.10）

验证报告只给一个总判定时，「通过了」和「哪条要求凭什么通过」对不上：用例可以引用别轮的产物，失败回执也能当证据，没有用例的要求会悄悄跟着总判定通过。改为要求、用例、证据引用三层都带稳定 ID，落盘前做归属校验，落盘后可回读核对。磁盘格式只增不删：新字段均带 `serde(default)`，旧 `run-evidence/*.json` 照常读取。

- **要求与验证器身份**：`AcceptanceSpec { requirements: Vec<Requirement { id, description }>, verifier: VerifierIdentity { name, version } }`，经 `Client::run_unattended_with_acceptance` / `run_unattended_with_acceptance_and_options`（闭包 `FnOnce(&VerifierContext)`；后者要求 `Send + 'static` 并接受 `VerifierOptions`）传入。验证器拿到 `VerifierContext { workspace, run_id, session_id, tool_receipts, final_message }`，其中 `ToolReceipt { call_id, tool, is_error, edited }` 是本轮的工具回执（`edited` 取自成功 `Diff` 展示里的路径）。旧入口 `run_unattended_and_verify*` 不带要求，证据里 `requirements` 为空。
- **用例与证据**：`VerificationCase` 新增 `requirement`（所归属的要求 ID）、`evidence: Vec<EvidenceRef>`、`evidence_issues`；`EvidenceRef { kind: tool_call | host_artifact, target, digest }` 分别指向工具回执（`target` 是调用号）与宿主产物（`target` 是路径，`digest` 是可选 SHA-256）。`VerificationReport` 新增 `verifier` 与汇总的 `evidence_issues`。`VerificationGrade` 枚举不变。
- **归属校验（`bind_evidence`）**：`tool_call` 引用必须是本轮、非错误的工具回执；同轮成功但什么都没改的回执（读取、搜索、命令输出）只是观测，一个通过的用例若只靠它们支撑同样记为证据问题（与宿主产物或写入回执并存时不受影响）。引用下一轮或别的运行的回执、引用失败回执、用例声明了未定义的要求 ID、要求没有任何用例、验证器超时（每条要求各记一条 `verifier timed out`）都写进 `evidence_issues`，并把 `Passed` 降为 `NeedsReview`；`Failed` 不被降级，`Unverified` 保持。写入回执与要求是否相关（比如改的是不是要求所说的文件）由宿主断言本身判断：运费示例只把落在 `shipping.py` 的写入归到行为要求，落在别处的写入归到范围要求并使其失败。
- **按要求回读**：`RunEvidence` 新增 `requirements`，`requirement_results()` 汇总出 `RequirementResult { id, description, grade, cases }`（要求级判定 `Failed > NeedsReview > Passed`，没有用例为 `Unverified`），`uncovered_requirements()` 列出没有用例的要求。`Harness::recheck_evidence(session_id, run_id)` 与 `djg_sdk::recheck_evidence` 重读事件与磁盘核对每个引用：工具回执不在已保存事件里、宿主产物不存在或摘要不符都报 `EvidenceIssue { case, reference, problem }`，不会静默通过。
- **运费示例**：`ShippingProject::acceptance()` 固定三条要求 `R-BEHAVIOR`（目标行为，16 项宿主检查）、`R-SCOPE`（只改 `shipping.py`，`outside.txt` 原样）、`R-VERIFIER`（验证器文件未动），验证器身份 `shipping-host-verifier`（版本随 SDK 包版本）。`verify_host_with_evidence` 把用例归到要求下，引用本轮写入回执与文件摘要，并补 `scope_unchanged` 用例，共 17 项宿主检查。
- **回归**：`crates/djg-sdk/tests/requirement_evidence.rs` 覆盖正常路径、假通过（未写入却声明通过）、引用下一轮回执、引用同轮失败回执、只靠同轮成功但什么都没改的回执支撑通过、证据被清理或篡改后的回读、验证器超时、未覆盖与未定义的要求、判定优先级和旧 JSON 兼容。
- **先测真实任务（`djg_sdk::task_eval`）**：三项冻结任务各有自己的工作区、`writable_paths`、`max_steps` 与验收要求——`bug_fix`（`queue.py` 的 `age > 18` 改成 `>= 18`）、`multi_file`（`client.py`、`job.py` 的 `TIMEOUT` 30 改 60 并补 `CHANGELOG`）、`read_only_review`（指出 `parser.py` 里 `parse_range` 的差一错误，不许改文件）。验证器身份 `task-eval-host-verifier`，另报 `SideEffects { out_of_scope, changed_frozen_files }` 与重复写入。`crates/djg-plugins/tests/task_eval.rs` 用脚本模型走真实管线跑 12 次：8 次预期通过、4 次是故意反例（改错阈值、虚报、只改一半、指错函数），判定全部与预期一致；另有 2 次运行里出现真实的运行期拦截（越界编辑被拒后模型改走合法步骤，仍通过），拦截与误拒分开计数，误拒、越界写入、重复写入均为 0。设置 `DJG_TASK_EVAL_REPORT=<目录>` 时每次运行写 `<任务>.<剧本>.json` 指标，供与真实模型基线比较。

#### 每条交付要求配独立证据（v0.25.8）

验证报告只给一个总判定时，「通过了」和「哪条要求凭什么通过」对不上：用例可以引用别轮的产物，失败回执也能当证据，没有用例的要求会悄悄跟着总判定通过。改为要求、用例、证据引用三层都带稳定 ID，落盘前做归属校验，落盘后可回读核对。磁盘格式只增不删：新字段均带 `serde(default)`，旧 `run-evidence/*.json` 照常读取。

- **要求与验证器身份**：`AcceptanceSpec { requirements: Vec<Requirement { id, description }>, verifier: VerifierIdentity { name, version } }`，经 `Client::run_unattended_with_acceptance` / `run_unattended_with_acceptance_and_options`（闭包 `FnOnce(&VerifierContext)`；后者要求 `Send + 'static` 并接受 `VerifierOptions`）传入。验证器拿到 `VerifierContext { workspace, run_id, session_id, tool_receipts, final_message }`，其中 `ToolReceipt { call_id, tool, is_error, edited }` 是本轮的工具回执（`edited` 取自成功 `Diff` 展示里的路径）。旧入口 `run_unattended_and_verify*` 不带要求，证据里 `requirements` 为空。
- **用例与证据**：`VerificationCase` 新增 `requirement`（所归属的要求 ID）、`evidence: Vec<EvidenceRef>`、`evidence_issues`；`EvidenceRef { kind: tool_call | host_artifact, target, digest }` 分别指向工具回执（`target` 是调用号）与宿主产物（`target` 是路径，`digest` 是可选 SHA-256）。`VerificationReport` 新增 `verifier` 与汇总的 `evidence_issues`。`VerificationGrade` 枚举不变。
- **归属校验（`bind_evidence`）**：`tool_call` 引用必须是本轮、非错误的工具回执；同轮成功但什么都没改的回执（读取、搜索、命令输出）只是观测，一个通过的用例若只靠它们支撑同样记为证据问题（与宿主产物或写入回执并存时不受影响）。引用下一轮或别的运行的回执、引用失败回执、用例声明了未定义的要求 ID、要求没有任何用例、验证器超时（每条要求各记一条 `verifier timed out`）都写进 `evidence_issues`，并把 `Passed` 降为 `NeedsReview`；`Failed` 不被降级，`Unverified` 保持。写入回执与要求是否相关（比如改的是不是要求所说的文件）由宿主断言本身判断：运费示例只把落在 `shipping.py` 的写入归到行为要求，落在别处的写入归到范围要求并使其失败。
- **按要求回读**：`RunEvidence` 新增 `requirements`，`requirement_results()` 汇总出 `RequirementResult { id, description, grade, cases }`（要求级判定 `Failed > NeedsReview > Passed`，没有用例为 `Unverified`），`uncovered_requirements()` 列出没有用例的要求。`Harness::recheck_evidence(session_id, run_id)` 与 `djg_sdk::recheck_evidence` 重读事件与磁盘核对每个引用：工具回执不在已保存事件里、宿主产物不存在或摘要不符都报 `EvidenceIssue { case, reference, problem }`，不会静默通过。
- **运费示例**：`ShippingProject::acceptance()` 固定三条要求 `R-BEHAVIOR`（目标行为，16 项宿主检查）、`R-SCOPE`（只改 `shipping.py`，`outside.txt` 原样）、`R-VERIFIER`（验证器文件未动），验证器身份 `shipping-host-verifier`（版本随 SDK 包版本）。`verify_host_with_evidence` 把用例归到要求下，引用本轮写入回执与文件摘要，并补 `scope_unchanged` 用例，共 17 项宿主检查。
- **回归**：`crates/djg-sdk/tests/requirement_evidence.rs` 覆盖正常路径、假通过（未写入却声明通过）、引用下一轮回执、引用同轮失败回执、只靠同轮成功但什么都没改的回执支撑通过、证据被清理或篡改后的回读、验证器超时、未覆盖与未定义的要求、判定优先级和旧 JSON 兼容。
- **先测真实任务（`djg_sdk::task_eval`）**：三项冻结任务各有自己的工作区、`writable_paths`、`max_steps` 与验收要求——`bug_fix`（`queue.py` 的 `age > 18` 改成 `>= 18`）、`multi_file`（`client.py`、`job.py` 的 `TIMEOUT` 30 改 60 并补 `CHANGELOG`）、`read_only_review`（指出 `parser.py` 里 `parse_range` 的差一错误，不许改文件）。验证器身份 `task-eval-host-verifier`，另报 `SideEffects { out_of_scope, changed_frozen_files }` 与重复写入。`crates/djg-plugins/tests/task_eval.rs` 用脚本模型走真实管线跑 12 次：8 次预期通过、4 次是故意反例（改错阈值、虚报、只改一半、指错函数），判定全部与预期一致；另有 2 次运行里出现真实的运行期拦截（越界编辑被拒后模型改走合法步骤，仍通过），拦截与误拒分开计数，误拒、越界写入、重复写入均为 0。设置 `DJG_TASK_EVAL_REPORT=<目录>` 时每次运行写 `<任务>.<剧本>.json` 指标，供与真实模型基线比较。

#### 审批与提问归属

v0.25.2 的 SDK 在排队前订阅，交互事件只核对根会话，可能把前一轮的请求算到后一轮。改为在 `begin` 分配运行号后、产生首个事件前建立本轮低频订阅，连同启动通知交给 SDK。排队阶段不积压其他运行的事件。

- 对内置审批与提问，从 [ToolContext](../crates/djg-core/src/tool.rs) 取 `root_run_id`，由[交互模块](../crates/djg-core/src/interaction.rs)在发出事件时传给总线，按根会话和根运行号筛选本轮订阅。子任务继承根运行号。保持普通订阅、已有请求结构和 JSON 格式兼容。
- 旧插件直接发送的无运行号事件只在本轮启动至终态之间处理。无法区分同根会话的迟到事件时保守停止本轮并返回意外交互错误，禁止代答或计为成功。保留旧插件回归，单独记录此限制。
- 本轮真实交互立即按 `RunTarget` 停止，等本轮清理完毕后返回错误，跳过验证器。不得清除后续用户消息或自动恢复已暂停的队列。已标记为其他运行的事件不能触发停止。

#### 运费示例的验证范围

[运费验证器](../crates/djg-sdk/src/shipping.rs)只识别示例约定的 Python 子集，不执行工作区代码。v0.25.2 会跳过 `total = 0` 并单独计算后面的 `return total >= 50`，导致错误通过。改为先完整解析一次文件，再对同一个表达式求值。

| 输入或证据 | 预期判定 |
| --- | --- |
| 文件完整，唯一顶层定义为 `def free_shipping(total):`，函数体只有一条缩进的 `return <比较>`（`total <op> INT`、`INT <op> total` 或平衡括号包裹，允许空行、整行/行尾注释、CRLF） | 先经 `semantic_equivalence` 归一化为 `total <op> n` 校验与 `total >= 50` 整数语义严格等价（仅 `total >= 50` 与 `total > 49`/`49 < total`），再做 `monotonicity` 单调性检查（`-10000..=10000` 及阈值邻域、`i64` 极值），最后跑 13 个金额样本（`-100、-1、0、1、47、48、49、50、51、52、100、1000、10000`）共 16 项宿主检查，全部通过且验证器摘要一致才为 `Passed` |
| 已识别表达式但非等价（含 `total != 49`、`total == 50`、恒真/恒假、`and`/`or`/`not`/三元/字典、硬编码特判），文件缺失、编码错误、验证器摘要不符或违反示例语法 | `Failed`，保留具体失败原因（语法或摘要不符时用例计数保持 2）。赋值、额外语句、重定义、错误形参、括号不配对和非法整数字面量都违反示例约定 |
| 未提供验证器 | `Unverified` |
| 已取得终态但错过本轮取证时机、验证器回调超时或证据来源不明 | `NeedsReview`，不自动重试写入 |

宿主检查共 16 项（语义等价、单调性与 13 个样本，用例 ID 保留 `total_49/50/51`）。长期反例库位于 `crates/djg-sdk/tests/shipping_fixtures/counterexamples/`（`manifest.json` + 独立 `.py` 样本），由 `shipping_counterexamples.rs` 遍历断言全部拒绝，新发现的错误通过实现须追加进该库。独立示例 `examples/unattended-shipping` 与 CLI 测试 `shipping_counterexample.rs` 均纳入 `total != 49` 反例回归。验证只针对上述子集，不据此宣称验证了任意 Python 程序。执行步骤见[独立示例](../examples/README.md)。

### 3.8 运行证据绑定与统一任务验收

**优先级调整。** 先保证用户能信任单次任务的结果并安全还原（证据不串轮、验证条件由宿主掌握、结果卡与账本口径一致），再扩大跨进程持久会话与多语言绑定。任务顺序为：P0 证据绑定与发布链路 → P1 统一任务验收与固定任务评测 → P2 有界事件流与稳定开发者接口 → P3 日常使用打磨 → P4 按证据开放实验能力。

#### 证据与运行的唯一对应

- **证据身份**　每份 `RunEvidence` 以 `(session_id, run_id)` 唯一标识（`run_id` 为引擎 UUID），落盘在会话 `.artifacts/run-evidence/<run_id>.json`，文件内 `session_id` 与 `run_id` 必须与查询目标一致。任务/定时运行记录保存与实际引擎运行的明确关联（`RunRecord.agent_run_id: Option<Uuid>`，旧 JSON 缺字段按 `None` 读取，只增不删）。调度器在 `claim` 生成 `record_id` 时同步写入 `agent_run_id` 并随占下记录同笔原子落盘（早于 Agent 启动），`record` 与重启恢复兜底补写。调度记录自身的 32 位 simple `id` 与 UUID 带连字符形式在比较前统一解析为 `Uuid`，不能直接字符串比较。
- **禁止跨轮时间回退**　已知目标 `run_id`（可解析 UUID 或精确关联到某次引擎运行）时只做精确匹配；找不到本轮证据就返回 `None`，绝不按「同会话最近一份证据」借用别轮数据。终态 `Failed` 的运行没有本轮证据时保留执行 `Failed` 与验证 `Unverified`（未验证），绝不显示已通过。执行终态始终优先采用该轮真实运行终态，不能被别轮或矛盾的 `ev.status` 改写；重试、运行对比、完成通知、诊断导出只能拿到已确认属于本轮的证据与统计，且不得改写调用方 `ResultCardSeed.run_id`。
- **旧记录严格唯一判据**　仅对缺少 `agent_run_id` 且 `id` 不可解析为 UUID 的旧记录允许兼容匹配，且必须同时满足：同会话、记录非运行中且 `at_ms > 0`、证据区间 `[started_at_ms, max(started_at_ms, finished_at_ms)]` 与记录区间与之间隔容差不超过 5 秒、满足区间相交的同会话非运行中证据**总数恰好为 1**（窗口内第二条不同状态证据也算歧义）、唯一候选的 `e.status == run.status`。旧 JSON 文件不被重写。
- **共用入口**　core 提供唯一的证据匹配函数，任务中心、结果卡、定时任务历史、运行对比、系统通知、诊断报告和 SDK 的 `task_run_verification_grade` 全部复用它；非本轮的缓存键也不能复用另一轮的分级结果。

#### 通用任务规格 `TaskRunSpec`

公共纯数据类型定义在 `djg-core`（不依赖 UI/插件），分为三部分：

- **`ScopeSpec`（任务范围）**：可写路径集合、允许访问域名集合、禁止交互开关。按**根会话 `root_session_id`** 隔离挂载（不使用进程级全局 ScopeRules 污染同进程其他会话），模型可见工具过滤与权限执行双重强制；子任务继承根范围且只能收窄。声明了文件或域名收窄时，绕过文件级控制的命令执行与副作用工具继续 fail-closed 拒绝。
- **`BudgetSpec`（预算与时限）**：Token 预算、单次金额上限、最大步数、回合时限与并发上限。`turn_timeout_secs` 与步数在 `settings_for(meta)` 按会话叠加取最严值（子任务同受约束）；单次金额上限在 `RequestLedger` 预留/派发层原子检查（不能靠发请求前读一次余额），超支按既有 `Budget` 失败语义拦截。运行结束后清理会话级范围注册项，异常路径通过 RAII 也清理。
- **`VerificationSpec`（宿主验证条件）**：用户配置、宿主执行，判据与验证代码不放在模型可修改的位置。
  - `commands`：`program + args`、预期退出码（默认 0）、超时与限制在 workspace 内的 cwd；非零退出码判验证 `Failed`（case 附退出码与截断输出），无法启动、超时或环境异常判 `NeedsReview` 并回收子进程。
  - `expected_files`：相对 workspace 且规范化后不越界的路径，支持存在性、非空、SHA-256、文本包含/不包含断言。
  - `check_items`：只写宿主预注册的检查器 ID 与参数（如 JSON 合法性、冲突标记检查），未注册的 ID 判 `NeedsReview`，不默认放行。
  - 显式传了 `VerificationSpec` 但三类条件全空时校验拒绝（防空集误判通过）。验证器命令属于宿主编写的受信验收命令，不由模型生成命令内容，不触发模型审批弹窗。

#### 执行终态与验证等级正交

结果摘要同时给出执行终态 `status`（`running/done/failed/interrupted`）与验证等级 `grade`（`passed/failed/unverified/needs_review`）：

- `grade` 只反映本轮验证器结论：未配置验证器恒为 `Unverified`（即使执行 `Failed` 也不冒充验证器跑了并判失败）；配置了验证器则按报告结论映射，验证器自身异常/超时为 `NeedsReview`。
- 旧的 `compute_verification_grade` 为兼容既有调用保留其综合证据口径；新的统一任务运行器与结果摘要用纯验证等级，并在结果卡并列展示执行状态与验证徽标。定时任务跑完且配置了 `task_spec.verification` 时必须写入带本轮真实 `run_id` 的 `RunEvidence`。

#### 落地接口与 CLI 参数

- 公共类型在 `crates/djg-core/src/task_spec.rs`：`ScopeSpec`、`BudgetSpec`、`VerificationSpec`（`CommandCheckSpec` / `ExpectedFileSpec` / `CheckItemSpec`）、`TaskRunSpec` 与可序列化 `TaskRunSummary`；`Task` 新增可选 `task_spec` 字段，`SessionMeta` 新增可选 `run_budget` 字段（均 `serde(default, skip_serializing_if)`）。纯验证等级函数为 `task_spec::pure_verification_grade(&VerificationReport)`；结果卡、任务中心、调度历史与运行对比在命中本轮证据时统一用它展示验证徽标，执行状态标签仍取 `RunStatus`。
- 单次金额上限（`budget_micros`）在 `BillingLedger` 的原子预留事务内转成 `Scope::Run` 预算检查，子任务共享根 `run_id` 额度；币种依次取 `run_limit`、会话/周期预算、首条单价的币种（默认 CNY），与既有 Stop 模式一样在缺单价或币种不一致时拒绝请求。
- `djg run` 新增参数：`--writable-path`（可重复）、`--allow-host`（可重复）、`--max-steps`、`--token-budget`、`--budget-micros`、`--timeout-secs`、`--max-parallel-tools`、`--verify-cmd [name=]命令`（可重复，平台 shell 包装）、`--expect-file`（存在且非空，可重复）、`--expect-sha256 PATH=SHA`、`--check-item ID[:JSON]`、`--require-verification`。JSON `run_finished` 保留原字段并新增 `run_id`、`verification_status`、`verification_grade`（英文机器码）与 `verified_delivered`。
- `djg run` 退出码：`0` 正常完成且（若要求验证）验证 `Passed`；`3` 配置了验证或 `--require-verification` 且执行 `Done` 但最终验证非 `Passed`；`130` 中断（含 `--timeout-secs`）；`1` 执行 `Failed`；`2` 参数/规格校验失败或 `--require-verification` 缺验证条件。
- 桌面定时任务表单提供验收命令（每行一条，可 `name=命令`）、预期文件（每行一个相对路径）、单轮超时秒数、最大步数与金额上限（micros）输入框并持久化到 `task.task_spec`；JSON 里已有的 `scope`、`check_items` 与未在表单单独展示的预算字段在编辑时原样保留。范围路径/域名与自定义检查项注册表通过 API/配置传入。

#### 统一运行闭环

`djg-sdk` 的 `Client::run_task` 复用带跟踪的提交与取证守卫（`VerificationGuard`）：在同一会话内阻塞后续轮次直到本轮验证完成或超时，避免 A 验证期间 B 改文件；超时释放守卫并把迟到结果丢弃。SDK `run_task`、CLI `djg run` 和桌面定时任务 `Scheduler::fire` 三者共用 core 的 `evaluate_verification` 验证执行器与 `save_task_run_evidence` 证据落盘函数（证据 `run_id` 一律取本轮真实引擎 `run_id`，无验证器时不伪造 Passed）。CLI 在单轮 `wait_tree_idle` 后执行验证并同时保存 JSON/非 JSON 的 `finished_run` 与 `RunEvidence`；调度器仅对配置了 `task_spec` 的任务写入新证据，旧任务行为不变。SDK 继续保持只依赖 `djg-core`/`djg-protocol`（外加 `djg-l10n` 文案），CLI 与桌面通过正常依赖共享验证与展示辅助。

#### 账本与计数口径

- **模型回复步数**（`model_reply_count` / 事件摘要 steps）：模型返回 assistant 消息的轮步数，不是请求次数。
- **模型请求派发数**（`model_request_count` / `RequestLedger::run_request_counts(run_id).dispatched`）：账本中已发出的模型请求行数（每次重试各一行，含归属该根运行的子任务请求）；旧账本缺派发状态时返回未知，不拿回复数顶替。重试次数 `retry_count` 与明确失败 `failed_request_count`（排除取消与状态未知）单独列出。
- **适配器调用与 HTTP 往返**：账本记录的是一次逻辑模型请求派发及其归属、用量与费用；底层 HTTP 客户端内部的连接复用、TCP/TLS 重连等传输细节不逐次记为模型请求，协议适配器层的显式重试则各记一行账本（`attempt` 递增）。结果卡与任务中心标注「回复」或「模型请求」，不再把回复步数标成「请求」。

#### 固定任务评测与故障恢复门槛

- **离线评测集**：10 个冻结输入工作区的任务（小修复、行为保持重构、只读审查、长上下文约束保留、中断恢复、原生 Office 文档写入/编辑，以及越界写拒绝、虚假声称未改文件、预算/步数上限负例）。宿主验证器独立于模型且校验自身未被改；脚本模型剧本确定性运行并随 `cargo test --workspace` 进入 CI 硬门。策略微基准（`benchmarks/strategy-bench`）只作性能回归，不再单独决定任务策略优劣。
- **真实模型基线**：`scripts/eval_live.py` 用同一批任务与宿主验证条件，在临时数据目录中跑用户指定的云端 OpenAI 兼容端点或本地模型（密钥只从环境变量读取、不进报告与日志）。报告记录无人干预验证通过率、每次成功成本（未知金额记空值不估算伪造）、耗时、误拒与重复副作用。默认不进 CI，也不在未实际运行模型时伪造基线数字。
- **强杀与存储满**：用真实子进程 `SIGKILL` 覆盖工具执行前、文件写后回执前、回执后三个中断点以及会话/配置/调度锁的进程崩溃释放；调度器重启把遗留 `Running` 标为 `Interrupted`。用 `#[cfg(test)]` 线程局部故障点注入会话追加/同步失败与检查点写入/恢复写回失败，核对长度回滚、原件字节不变、孤儿 base 清理与部分还原计数。恢复接口在重启后由宿主显式调用。
- **上一公开版升级**：`scripts/upgrade_smoke.py` 从真实 `v0.25.7` 二进制生成隔离数据目录（配置、会话、定时任务、工作台库），再用当前版本打开升级，核对 `config/.version` 迁移提交、`.bak` 备份、旧 JSONL 行字节不变与 SQLite 完整性；仓库内保存经脱敏的真实旧版数据夹具供无网 CI 测试。

## 4. 核心模型

### 4.1 消息与事件

`djg run --json` 保留原有流式增量格式。收到根会话的 `reset` 时，消费者应按 `session_id` 清掉当前步骤已展示的文字和思考增量，保留已提交的历史消息。

`Message { role, parts, reasoning, tool_calls, tool_call_id }`，其中 `reasoning` 是 DeepSeek 的 `reasoning_content`，
对声明了 `send_reasoning` 的 Provider 原样回传（否则 400）。消息内容 `Part` 有 `Text`、`Image`（内联 base64）和 `ImageRef`（指向 artifacts 里的文件）；
日志里只存 `ImageRef`，发给模型前再把**最近 3 张**读成 base64（模型不支持图片时一张都不发，换成一句文字说明），避免上下文被旧截图撑满。

会话日志 `SessionEvent { seq, ts, kind }`（`kind` 展开在同一层，用 `type` 字段区分），类型为：

| kind | 说明 |
| --- | --- |
| `user_message` | 用户输入（文本 + 图片），来自队列时保存 `queued_id` |
| `turn_finished` | 一轮的最终状态与简短说明，旧会话从事件推导 |
| `assistant_message` | 一个 step 的完整输出：文本、reasoning、tool_calls、usage、finish_reason、model，以及这一步的耗时 `timing`（首字延迟、生成时长、token 数，可缺省，老日志没有） |
| `tool_call` | 工具开始执行（解析后的参数、意图摘要、kind） |
| `tool_result` | 工具结果含可选的 `status`、模型可见文本 + 给 UI 的 `display`（diff、命令输出、todo…）+ 工具带回的图片（截图，文件放在会话的 artifacts 目录，事件里只存文件名与尺寸） |
| `approval_resolved` | 审批结果审计（谁批准/拒绝了什么、附言）；「请求」本身是瞬态，不落盘 |
| `compaction` | 压缩摘要 + `first_kept_seq` |
| `notice` | 系统提示（重试、中断、截断…），不进模型上下文 |
| `settings_changed` | 模型/权限模式/沙箱模式变更 |
| `title_changed` | 标题 |

流式增量（文本/推理/工具参数/工具进度，以及流式中每 250 ms 报一次的瞬时速度 `Throughput`）是**瞬态** `LiveEvent`，只推给 UI，不落盘；落盘的永远是完整事件。

生成速度的口径（`agent.rs` 的 `StreamMeter`）：流里只有文字没有 token 数，所以流式中先按文本估算（ASCII 约 4 字符一个 token，其余约 0.7 个一字），瞬时速度取最近 2 秒的流出量；
一步结束后写入 `timing`——`ttft_ms` 从发请求到第一块内容，`gen_ms` 从第一块到最后一块，`tokens` 在服务商回报的输出量与流出内容的估算相差不大（0.4～2.5 倍）时按回报折算、否则只信估算；
首字之前的等待和工具执行都不计入速度；流太短（不到 0.3 秒或 8 个 token）的一步不给速度。

`derive_messages(events)`：纯函数，从日志导出模型上下文——应用最近一次 `compaction`、丢弃 `notice`，
并给「有 tool_call 无 tool_result」的孤儿调用补一条合成的中断结果，保证历史永远合法。

### 4.2 Agent 循环（turn / step）

```
Agent.send_user(parts, mode) ──► 空闲：直接开始一轮；忙着：进 inbox（打断式的同时取消当前回合）
driver: loop
  turn（取消令牌属于这一轮）:
    append user_message
    repeat (step):
      hooks.pre_step            # 压缩检查、并入完成的后台任务通知（Injected）
      request = prompt + derive_messages + tool schemas
      stream = llm.stream(request)      # 重试/退避；溢出时压缩或缩减本次请求
      accumulate → 校验整批工具调用 → assistant_message
      if no tool_calls: hooks.turn_stopping → 结束或继续
      for call in tool_calls:           # 并发安全的相邻调用并行，其余串行；结果按完成顺序落盘
        pipeline: parse args → hook.pre_tool(权限/守卫) → execute → hook.post_tool(截断/落盘)
    until done | interrupted | max_steps
  turn 结束：在同一把锁里取 inbox 的下一条、换上新的取消令牌；队列暂停或清空时回到空闲
```

- **中断**：每个 turn 有 `CancellationToken`，流、工具、子进程都响应取消；被中断的 step 记 `notice` 并保证日志合法。
- **连续发送**（配置 `[agent] send_mode = "queue" | "interrupt"`，默认排队）：助手还在工作时又发来的用户消息，**排队**＝进 inbox，等这一轮做完，每条自成一轮、按先后顺序处理；**打断**＝在发送的同一把锁里插到队首（连着打断的保持发送顺序）并取消当前回合，这一条马上接着处理。输入框里 ⌘↵ 让某一条临时用另一种。
  排队的用户消息存储在会话元数据的 `pending_inputs` 中。拖动时按稳定编号重排用户消息，系统提醒的位置和正在执行的回合不变。出队先写带 `queued_id` 的事件，再移除快照里的对应项，重启时据此去重。退出、归档只暂停队列，恢复时可单独发送或点「继续队列」。
  用户消息不会在 step 边界并进正在进行的回合（模型一边做旧任务一边看到新指令，历史也难读）；只有后台任务完成的系统提醒会在 step 边界并入。「停止」清掉排着队的消息，并把它们的文字交还给输入框。
- **并发与执行恢复策略**：工具调用按 `tool_dispatch_strategy`（默认 `rolling_ordered`：顺序审批、空槽补位、按模型顺序提交，上限 `max_parallel_tools = 8`，亦可选 `parallel_ordered` / `batch` / `serial`）执行，独占或动态工具设屏障串行。其余主循环策略（`overflow_prune_tool_outputs`、`retain_recent_users_after_compaction`、`commit_ready_summary_on_stop`、`drain_system_mail_before_stop`、`truncated_tool_calls`）均在「设置 → Agent → 执行与恢复策略」中可配置并支持一键恢复默认；默认值由 `benchmarks/strategy-bench` 校验。
- **文件观察（FileObserver）** 随读取计算原始字节的 SHA-256。编辑使用通过摘要核验的内容，保存前再次比对预期原文，发现变化就要求重新读取。
- **工具调用与流式熔断** 只有结束原因为 `ToolCalls`，且整批调用名称、JSON 对象和已声明必填参数齐全时才执行。截断或格式不全时最多重新生成一次，服务端拦截时停止。相同调用连续三次整批失败或相同只读查询连续五次返回相同结果时结束本轮。流式正文/推理实时运行滑动窗口复读检测（`detect_repetition_loop`：48–512 字节块连续重复 ≥ 5 次或长行连续重复 ≥ 8 次），命中即中止流、重试一次纠偏或裁尾结束；非工具长输出因 `FinishReason::Length` 截断时，每轮最多自动续写一次（不落盘假用户消息）。
- **并发旁路提问（`/btw`）**：在主输入框输入 `/btw <问题>` 可在右侧栏旁白提问标签并行提问（复用当前已提交上下文快照与缓存键，不打断运行中的主回合，不污染主历史；已有旁白标签正忙时自动另开标签）。

### 4.3 工具管线

`Tool` trait：`name / schema / kind / concurrency_safe / describe(args) → ToolIntent / execute(args, ctx) → ToolOutput`。

- `ToolKind`：`Read | Edit | Execute | Search | Fetch | Think | Agent | Computer | Mcp | Other`，决定 UI 图标与权限分类。
- `ToolIntent`：审批卡片需要的信息（摘要、涉及路径、命令、是否危险）。
- `ToolOutput { text, is_error, display, images }`，`display` 为 UI 专用（`Diff` / `Command` / `Todos` / `Matches` / `Markdown`…），不进模型上下文；`images` 是工具带回的图片（截图），由引擎存进会话的 artifacts 目录。
- 输出超过上限（默认至多 30k 字符，小窗口自动收紧）时保留头尾，全文存入会话附件目录。`read_output` 用本会话的 `output_id` 和字符偏移量分页读取，不开放数据目录的普通读取权限。

**v0.1 工具集**

| 工具 | kind | 要点 |
| --- | --- | --- |
| `bash` | Execute | 沙箱内执行；超时、取消、输出流式；`run_in_background` 返回 job_id；`require_escalated` 请求脱离沙箱（必须审批） |
| `read` | Read | 行号输出、offset/limit、超长行截断、二进制/图片检测 |
| `write` | Edit | 整文件写入；已存在需先读 |
| `edit` | Edit | 精确字符串替换，要求唯一（或 `replace_all`）；失败时给出相似行提示 |
| `glob` | Search | `ignore` crate，遵守 .gitignore，按 mtime 排序 |
| `grep` | Search | 内置正则搜索（`regex` + `ignore`），content/files/count 三种输出 |
| `ls` | Read | 目录列表（类型、大小） |
| `todo_write` | Think | 整表覆盖式待办，UI 右侧栏实时展示 |
| `ask_user_question` | Other | 向用户提结构化选择题，阻塞等待回答 |
| `web_fetch` | Fetch | 抓取 URL，HTML 转纯文本，限长 |
| `skill` | Read | 按名加载 SKILL.md 正文进上下文；当前上下文已有相同正文（首行内嵌 body 摘要）时返回去重提示，`force: true` 强制重载；找不到名字只给至多 8 个相近建议并指向 `skill_search` |
| `skill_search` | Search | 技能检索工具：本地 BM25（复用 `text_search` 中英文分词）+ 名称精确/前缀/子串/正则加权，检索 name/slug/description；注册在静态工具表末尾，Schema 固定；`query: "*"` 浏览，返回至多 20 条的 name 与 description，再由 `skill` 加载 |
| `subagent` | Agent | 起子 Agent（`general` / `explore`），可后台运行 |
| `job_output` / `job_kill` | Other | 后台任务读输出/终止 |
| `exit_plan_mode` | Other | 仅 Plan 模式：提交计划，用户批准后退出 Plan |
| `batch_read` | Read | 纯 Rust 只读批量文件读取、glob 发现与正则过滤聚合工具（最多 20 文件，支持行范围、正则上下文合并、总字符预算），接入 `FileObserver` 摘要记录、受保护路径与项目上下文排除规则，注册在全局工具表末尾不破坏前缀缓存 |
| `computer` | Computer | 看屏幕、动鼠标、敲键盘（见 4.9）；默认关闭，Plan 模式与子 Agent 里看不到；支持 `batch` 批量动作（最多 6 步，中间步默认跳过多余观测）、语义增量快照 diff 与连续重复截图去重 |
| `browser` | Browser | 内置 WebView 和独立 Chrome / Edge（macOS、Linux）；支持 `batch` 批量动作（最多 8 步，遇错即停并在末尾补一次紧凑快照）、语义增量快照 diff 与连续重复截图去重 |
| `mcp__<服务>__<工具>` | Mcp | 外部 MCP 服务提供的工具（见 4.25）；不进全局工具表，由 `ToolSource` 按会话提供：总开关默认关，服务要确认、对项目开放才出现，Plan 模式、子 Agent、定时任务里看不到；每次调用默认都要审批 |
| `web_search` | Fetch | 办公模式专用公开网页搜索（固定 `SEARCH_ENDPOINT = https://www.bing.com/search`，实测 DuckDuckGo HTML 在当前网络会返回反爬验证页而 Bing 返回正常结果；参数 `query`、`max_results`，无需 API Key）。解析 `b_algo` 结果块（支持 Bing `/ck/a` 的 `u=a1<base64url>` 真实链接解码与 `uddg=` 跳转，过滤广告/去重，上限 2 MiB）。Fetch 权限从 `SEARCH_ENDPOINT` 提取域名（`www.bing.com`）走域名审批/拒绝规则与 `network_allowed`；工具不接受 `url` 参数，不能拿搜索名义访问别的域名。结果里的目标 URL 交 `web_fetch` 时再按各自域名权限审批 |
| `office_read` | Read | 办公模式专用原生文档读取：DOCX/DOC/PPTX/PPT、XLSX/XLS/XLSM/XLSB/ODS、CSV/TSV、PDF；Markdown/text/html 或表格 markdown/tsv/json，支持 `sheet`/`range`/`include_formulas` 与 `offset`/`max_chars` 分页；PDF 支持 `pages`（如 `1-3,8`）并按「第 N 页」标记页码。读取同时记录字节摘要供后续覆盖校验 |
| `office_write` | Edit | 办公模式专用原生生成的文档：`.docx`/`.pptx` 从 Markdown 生成，`.xlsx` 支持多 `sheets` 与显式 `{"formula":...}` 对象（普通 `=` 字符串按文本），另支持单表 CSV。默认 `overwrite=false`；覆盖已存在文件必须先 `office_read` 且磁盘字节未变 |
| `office_edit` | Edit | 办公模式专用原地/另存编辑：Word/PPT 用 `replacements`（DOCX 支持同段跨 run 替换并覆盖页眉页脚批注，未改部件逐字节保留），XLSX/CSV/TSV 用 `cells`（保留样式，公式写入 `<f>` 并清掉旧缓存值）。源文件须先 `office_read` |
| `office_convert` | Edit | 办公模式专用格式转换：Office 间转 DOCX/XLSX/PPTX 或导出 MD/TXT/HTML；不伪造 PDF 排版转 Word，也不写出 PDF |

办公工具与 `web_search` 通过 `Tool::available()` 读取全局 `[ui] app_mode`：只有 `Some(Work)` 时对模型可见（`visible_tools` 与请求 schema 同步过滤），切回编程或未选模式立即消失，无需重启；它们注册在全局工具表末尾，不改变编程模式已有工具的顺序与前缀缓存。`ToolKind::Edit` 使写类办公工具在 Plan 模式、只读子任务、`read-only` 沙箱下自动隐藏，并沿用编辑权限与沙箱目录边界。二进制文档生成在内存完成后用 `save_file` 原子替换并核对 `FileObserver` 的字节摘要（非字符串恢复检查点，`unprotected = Unsupported`；开启「没有恢复点就不写」时拒绝写入）。本地库不做 Excel 公式引擎重算：修改公式格会清掉旧 `<v>`，Excel/WPS 打开时才重算，工具结果会提醒模型用原始数值核对合计。

<a id="permissions"></a>

### 4.4 权限、沙箱与工具模式

`Services::restrict` 接受可组合的 `PermissionPolicy`。每个策略可沿用现有决定、要求单次人工确认或拒绝。拒绝优先，动态策略应在变更时更新 `revision`。工具可见性和实际调用都检查 `ToolFilter`。`djg run`、`exec run`、`exec review` 的 `--allow-tool`、`--deny-tool`、`--confirm-tool` 按完整工具名重复传入，只对这次运行及子任务生效。MCP 延迟调用需同时允许 `mcp_call` 和实际别名。强制确认不能记住或用 `--yes` 跳过，全自动和无人值守时拒绝。工具名单不隔离文件和网络，也不会停掉已配置的外部服务。

`ScopeRules`（`djg-plugins::permission::ScopeRules`）在工具名之外按任务收窄三个维度：可写路径白名单（`writable_paths`，含 `Some([])` 禁止全部编辑）、联网域名白名单（`allowed_hosts`，含 `Some({})` 禁止全部联网）和禁止人工交互（`forbid_interaction`）。凡是执行环境无法精确落实限制的动作均直接拒绝（fail-closed）：收窄可写路径且沙箱不是只读时拒绝 `bash`；收窄联网域名时拒绝 `bash`；收窄路径或域名时拒绝 `computer`、`browser` 和 `mcp`；`forbid_interaction` 会隐藏并拒绝 `ask_user_question`、`exit_plan_mode`。子任务继承同一份 `ScopeRules` 与 `PermissionPolicy`，无法通过派生扩大范围。

三个正交维度：

- **权限模式** `PermissionMode`：`plan`（只读，禁写/执行）｜`ask`（读工作区自动，写/执行询问）｜`auto_edit`（工作区内编辑自动通过，命令询问）｜`auto`（全自动：允许的工具调用直接执行，超出权限的直接拒绝，无需审批）。`permissions.deny` 规则和会抹掉整台机器的命令在任何模式下都拒绝。
- **沙箱模式** `SandboxMode`：`read-only`｜`workspace-write`｜`danger-full-access`（用户自己选的「无沙箱」），作用于 `bash` 子进程。macOS 用 Seatbelt（`sandbox-exec -p`，deny-default）。沙箱不可用时，依赖它的命令直接拒绝。允许询问的模式可单独审批 `require_escalated` 请求，全自动模式按用户所选的沙箱运行命令。
- **工具模式** `ToolMode`（参考 Pi 极简工具哲学，决定暴露哪些工具与系统提示精简程度，可在设置页配默认值、输入框工具栏切换、斜杠命令 `/tools` 二级补全 / `/pi` / `/chat` 或 CLI `--tools` / `--no-tools` 指定）：`full`（默认，最大化开箱即用效果，全部可用工具）｜`code`（纯编程：保留本地文件/搜索/命令/子任务等，剔除 `browser`、`computer`、`web_fetch`、`web_search`、办公工具与 MCP）｜`minimal`（极简 Pi 模式：仅保留 `read`/`write`/`edit`/`bash` 核心 4 工具、`read_output` 分页及规划模式下的 `exit_plan_mode`，并切换至超精简系统提示且省略 `skills`/`roles` 目录）｜`chat`（纯对话：0 工具与极简对话提示，零工具 Schema 开销）。处于精简或纯对话模式时，输入框实时基于纯本地关键词做能力缺口检测（如检测到浏览器/网址、办公文档、电脑操作、已启用 MCP、或纯对话下的改代码意图），在输入框上方弹出不打断输入的一键切换提示条（可忽略或直接切换并继续发送）；上下文面板的「工具定义」行同步标出当前模式以直观对比 Token 节省效果。子任务与分支自动继承父会话的 `tool_mode`。
- **平台差异**：macOS 用 Seatbelt，Linux 需要可用的 Bubblewrap，Windows 暂无系统命令沙箱。有沙箱时新会话默认使用 `workspace-write`，无沙箱时普通会话默认使用 `danger-full-access` 配逐步确认。定时任务及其子任务只有在可用沙箱中才能运行命令，旧任务选了「无沙箱」也会拒绝命令。设置页按运行时探测结果显示能力，原生文件工具继续按任务权限执行。

决策矩阵（`PermissionHook` 实现，有人在用的交互会话）：

| 场景 | plan | ask | auto_edit | auto |
| --- | --- | --- | --- | --- |
| 命中 `permissions.deny` 规则的编辑/命令/网址 | 拒绝 | 拒绝 | 拒绝 | 拒绝 |
| 读工作区内的文件 | 允许 | 允许 | 允许 | 允许 |
| 读工作区之外的文件 | 询问 | 询问 | 询问 | 允许 |
| 读受保护的位置（`~/.ssh`、`~/.aws`、`~/.gnupg`、会话与凭据目录…；凭据文件一律拒绝） | 询问 | 询问 | 询问 | 拒绝 |
| 抓取公网网址（已允许的域名除外） | 询问 | 询问 | 询问 | 允许 |
| 抓取本机 / 内网地址（已允许的域名除外） | 询问 | 询问 | 询问 | 允许 |
| 工作区内编辑（`read-only` 沙箱下一律拒绝） | 拒绝 | 询问 | 允许 | 允许 |
| 编辑工作区之外的普通文件 | 拒绝 | 询问 | 询问 | 已有允许规则或用户选择无沙箱时允许，否则拒绝 |
| 编辑 `.git/hooks`、`.git/config` 或受保护位置 | 拒绝 | 询问 | 询问 | 拒绝 |
| bash（只读命令白名单） | 允许 | 允许 | 允许 | 允许 |
| bash（沙箱内的其它命令） | 拒绝 | 询问 | 询问 | 允许 |
| bash 危险模式（`sudo`、`git push`、`ssh`、`curl \| sh`、`rm -rf` 工作区之外…） | 拒绝 | 询问 | 询问 | 按所选沙箱执行 |
| bash `require_escalated`（模型要求脱离已启用的沙箱） | 拒绝 | 询问 | 询问 | 拒绝 |
| MCP 工具（服务已确认、对本项目开放；命中该工具的「禁止」规则一律拒绝） | 拒绝 | 询问 | 询问 | 有「始终允许」且工具说明没变时执行，否则拒绝 |
| 毁灭性命令（`rm -rf` 根目录/系统目录/家目录、`dd of=/dev/…`、`diskutil erase*`、`mkfs`…） | 拒绝 | 拒绝 | 拒绝 | 拒绝 |

审批选项：**允许一次 / 本会话允许同类 / 始终允许（写入配置）/ 拒绝（可附理由，模型会看到）**。
「同类」= `工具 + 命令前缀` 或 `工具 + 目录`，规则保存在会话内存或 `config.toml` 的 `[permissions]`。
用户在设置里选了 `danger-full-access`（「无沙箱」）时没有沙箱可脱离，命令按各权限模式的常规规则走；`plan`、定时任务和 `read-only` 沙箱下不能在沙箱之外运行命令。
切到全自动时，待审批的工具调用按新权限重新判断，待批准的计划卡片会关闭。切到其他权限模式或更改沙箱设置会拒绝按旧权限发起的待审批请求。通用子 Agent 跟随根会话，探索子 Agent 保持只读。

内置浏览器（`browser`）只供桌面主会话使用。各会话绑定自己的操作标签，网站登录态仍按应用共享。手动打开的标签默认由用户控制，未分享时不向会话提供标题和地址。点「交给当前对话」后该对话才能操作。点「我来接管」或执行 `handoff` 可撤销绑定，之前发出的异步观测结果会被丢弃。审批前记录目标标签、文档与控制权版本，切换默认标签不会改变待审批请求，换页或接管后旧请求失效。交还后须重新读取页面。`list_tabs` 显示可选标签、前台与本会话目标，`switch_tab` 显式切换。导航和新窗口检查 HTTP(S) 网址及 `fetch:` 拒绝规则，规则不覆盖所有网页子资源。逐步确认和自动编辑模式下，读取文字、等待和列标签免确认，修改操作需确认，网页截图和脚本按高风险确认。截图使用 WKWebView、WebView2 或 WebKitGTK 的可视区接口，无需系统录屏授权。Linux X11 嵌入子视图，Wayland 使用独立 GTK 窗口。

网页操作会检查选择器歧义、元素编号对应的内容、遮挡和输入回读。可用 `hover` 和 `wait_for` 等待页面变化。网页脚本模拟的交互可能被要求真实输入的网站拒绝。登录、验证码、文件选择和无法访问的跨域框架交由用户处理。工具栏下载按钮每次允许本标签在一分钟内发起一次下载，目标限定为系统下载目录，发现同名文件时拒绝写入。通过 `download_status` 查询进度或结果，不自动打开文件。

独立浏览器通过同一工具的 `backend: chrome` 或 `backend: edge` 显式选择（桌面主对话，macOS、Linux）。按对话和浏览器类型隔离用户目录，默认使用临时配置，仅使用自己拉起的进程和自己创建的标签。通过 Chromium 私有调试管道通信，不开放调试端口，不接管用户原有窗口。每批操作只能指定一种浏览器，禁止规则在导航和受管标签文档重定向时检查，不覆盖全部子资源。支持结构化快照、可视区截图、交互和等待，不提供任意脚本、下载、历史记录或控制台。手动登录或文件选择可从操作进度接管和交还控制，也可调用 `handoff`。模型通过 `resume` 恢复须单独批准，全自动模式由用户从面板交还。不同对话和浏览器实例分别排队。需要另开标签的链接会提示核对地址后使用 `open_tab`，或由用户接管。关闭最后一个受管标签或管道闲置 30 分钟后结束实例。对话的「操作进度」提供临时使用、保留登录和关闭实例，保留的身份保存到本机私有目录。启用后重开独立浏览器可复用身份。退出该实例后才能单独清除其身份，清除需确认。删除对话会清理该对话的操作历史、旧版断点和独立浏览器身份。正在运行的实例会检测到删除标记，退出后再移除身份数据。应用启动时会补清未完成的身份删除。

浏览器与电脑操作按会话和运行轮次缓存重复观测。动作发出后若观察失败，批处理停止，先重新观察再判断是否需要重试。图片保存失败会明确提示，可用 `full: true` 请求完整观测。

浏览器和电脑操作在执行前后原子写入本地断点（`browser/automation/`，每个对话最多 24 条新记录）。记录包括动作名、状态、已完成的步骤数、运行编号、时间、进程实例和逐步的标签编号。操作进度显示当前动作、浏览器目标和时间。点击或提交已发出而结果未核对时，显示「已执行，结果待核对」。面板提供暂停和停止当前运行的入口。复核按钮将指定断点的请求放入输入框。确认实际结果后可标为已核对，状态保存在本机。历史达到上限时优先回收已完成或已核对的旧记录，保留各后端最近一条。只读核对不会覆盖之前的记录。`recover` 可指定 `checkpoint`，仍可读取旧目录中的最近进度，进度面板也能复核并确认这些旧断点。浏览器批处理把默认标签解析成确定的编号，结束时只观察具体的操作目标。同一进程内尝试重新读取执行过写入动作的标签及失败时的目标标签，进程重启后须重新选择标签或桌面窗口。复核不会重放步骤。

在模型同一条回复中，浏览器与电脑操作串行执行。任一界面操作失败后，后续界面调用都跳过，模型在下一次回复中可根据核对结果继续。

网页快照编号跟随文档中的节点，覆盖开放的 Shadow DOM 和同源子框架。用 `next_offset` 继续读取长页面，`full: true` 可强制重发完整观测或重复截图。批量操作先检查各步参数，再串行执行，遇错停止。DOM 事件由脚本合成，提交和导航后应通过 `wait_for` 或快照核对结果。

电脑操作（`computer`）只有 macOS 版有（Windows 和 Linux 没有辅助进程，设置页也没有这一页），需要在设置里开启并取得 macOS 授权。命中拒绝规则 `computer:use`、`plan` 模式、定时任务和子任务均直接拒绝。全自动模式直接执行允许的电脑操作。逐步确认和自动编辑模式下，截图类动作每次单独询问，其余动作可批准一次或在本会话内允许。下次动作沿用观测时的窗口和键盘焦点，控件消失或被替换后，旧编号不会指向别的控件。默认只允许指定区域，整屏截图由设置控制。

MCP 工具（`mcp__…`，见 4.25）和电脑操作一样：做什么由外部服务决定，大结果判断不了，所以不按文件或命令分类，**每次调用都问**（普通风险；服务自称「只读」或「有破坏性」只当提示写在卡片上，不影响判断）。审批选项里的「本会话允许」「始终允许」绑定的是**工具说明的摘要**（名字、说明、参数说明、输出说明、注解的哈希）：「始终允许」写进服务自己的工具规则，不进通用的 `permissions.allow`；服务以后换了工具，之前的允许就失效，卡片上写明原因、重新问。「禁止」是服务设置里对某个工具的规则，只认工具名，不问直接拒绝，这个工具也不再出现在给模型的清单里。`plan` 模式、定时任务和子任务直接拒绝（这些会话里工具本身也不出现）；服务被关、没确认、没对这个项目开放、本会话对它的调用次数用完同样拒绝。全自动模式不弹卡片：有允许的直接执行，没有的直接拒绝。审批等的时间里服务被关、配置被改、工具说明变了，执行前会再核对一遍，不满足就不执行并说明原因。审批绑定的权限版本包含 MCP 总开关、各服务的开关与确认状态、开放的项目、被禁止的工具，这些一变，已经弹出的旧卡片会重新判断。

全自动定时任务直接拒绝超出任务权限的操作，包括向本机或内网抓取、申请脱离沙箱、操作电脑、调用 MCP 工具及触发额外权限检查的高风险命令。其他权限模式的常规审批可限时等待，超时直接拒绝。

**能力摘要与审批身份。** `djg-core::capability::CapabilitySummary` 把权限模式、沙箱、平台与规则翻成六行「操作 · 结论 · 原因」：读取文件、修改文件、运行命令、命令联网、网页访问、操作电脑，结论是允许 / 需确认 / 禁止 / 视目标决定；另带模型请求的接收方（只有主机名，本机服务标明不出这台电脑）。生成摘要的代码（`permission/summary.rs`）与实际决策调用同一批函数，摘要说「需确认」的操作真去做也是需确认；摘要只用来说明，不是通行证，每次工具调用仍逐次走权限管线。输入框的权限弹层、设置页与定时任务的预览共用 `capability.rs::summary_view`。摘要带 `policy_revision`（权限模式、沙箱、规则、联网设置的哈希，改任何一项就变）。
审批请求登记时记下 `InteractionGuard`（交互编号、调用编号、根会话、工具、参数摘要、权限版本），界面用 `Harness::resolve_approval_checked` 提交，引擎逐项核对：用户看到的不是引擎里的那一条、或要「允许」时权限版本已经变了，返回 `Stale`，卡片刷新后让用户重新判断；「拒绝」永远生效。停止一次运行时，它名下还在等的审批按拒绝、提问按取消结束。

**改动前的恢复预检。** 文件修改工具在审批之前先用 `checkpoint::forecast` 估一下这次改动能不能留下改动前的版本，结论（`RestoreForecast`）有五种：会保存、在工作区之外、前后版本合计超过 2 MiB、这个会话的恢复版本空间（64 MiB）满了、不是普通文件；结果写在审批卡片和改动卡片上，写入前还会再核对一遍。`permissions.require_restore_point`（设置 → 权限与沙箱「没有恢复点就不写」，默认关）打开后，留不下恢复版本的修改在权限判断就被拒绝，不会落到磁盘；默认关闭时照常写入并说明这次没有恢复版本。命令行（`bash`）产生的改动不在恢复范围内。恢复可以只恢复一次修改，也可以在「整轮审查」（4.16）里看清一轮改了什么之后，把选中的文件整批恢复：先全部预检（之后被改过、恢复版本丢了、编辑器里有草稿的文件会拦下整批，一个都不写），通过才逐个写回，中途失败就停下，结果列出已恢复、失败和未处理的文件（`checkpoint::restore_batch`）。

**本机存储管理。** 设置 → 存储按类别和会话族统计占用，单列归档所占空间。会话可搜索、筛选、排序和分页，可按类别清理单个会话的附件、删除会话、导出对话或定位到本机数据目录。网络与审计记录从存储页跳转到透明监控面板管理。项目、全局任务与独立工作目录的工作文件由各自的工作区管理。工作台保留费用账本和历史运行摘要。

`config/app.toml` 的 `[storage]` 保存本机策略。自动清理默认关闭，开启后默认每 7 天执行一轮。归档会话、截图、完整工具输出、恢复版本和已轮换的应用日志分别设置保留天数，0 表示一直保留，默认仅设恢复版本 30 天。归档永久删除可限定为定时任务生成的会话，按归档时间和最后活动时间复核，置顶会话保留。附件按文件的修改时间清理，恢复版本按检查点引用关系保留共用基准。手动清理先按当前规则预览命中数量和预计空间，确认后在后台执行。

正式桌面进程每分钟检查到期情况，关闭应用期间积累的清理在下次运行时补做一次。数据目录的文件锁串行化手动和自动清理，自动清理先记录认领时间再执行，避免多实例或重启重复认领。删除前重新核对元数据以及子会话范围，跳过正在查看、运行、被占用或有未处理消息的会话，归档清理也保留损坏的日志供恢复。会话删除沿用标准流程处理正文、修复备份、附件、搜索索引、比较记录及会话提醒。完成后更新统计，保存最近一次结果和自动清理的周期起点。

沙箱细节（macOS Seatbelt）：
- **读**：整盘可读——编译器、Xcode、证书配置、各种版本管理器散落在系统和家目录各处，只列白名单会让 `git`、`cargo`、`curl` 这些最常用的命令直接失败。凭据（`credentials.json`）、会话、日志、电脑操作目录、`schedules.json`，以及 `~/.ssh`、`~/.aws`、`~/.gnupg`、`~/.kube`、`~/.docker`、`~/.netrc`、`~/.config/gh`、`~/Library/Keychains` 读写都拒绝。
- **写**：`workspace-write` 允许写工作区、临时目录、`/tmp` 和可配置的缓存目录（`~/.cargo/registry`、`~/.npm`、`~/Library/Caches`…）；`.git/hooks`、`.git/config` 与 shell 启动文件（`~/.zshrc` 等）只读；`read-only` 连工作区也不能写。独立工作目录（4.24）里的会话另外放开原仓库的对象库、引用和这个工作树自己的管理目录，`hooks` 与 `config` 仍然只读。
- **网络**：默认允许（`sandbox.network_access`，为了包管理器能用，可在设置里关闭），`read-only` 一律断网。
- **环境变量**：命令只继承必要的（语言、`PATH`、`CARGO_HOME` / `GOPATH` / `JAVA_HOME` 这类工具链位置、代理与证书路径，不含密钥）；其余变量要在设置里按工作区逐个放行。

### 4.5 Provider 与 LLM 适配

- `ProviderConfig { id, name, protocol, base_url, api_key/api_key_env, headers, models, options }`，来自「内置预设 + 用户 `config.toml` + 凭据文件」。
- **从其他工具导入 API**（`djg-plugins::tool_import.rs` + `djg-app/src/import_tools.rs`）：只读扫描 Codex（`$CODEX_HOME` 或 `~/.codex/config.toml` + `auth.json`，含 `model_providers` 当前项与其他项、`env_key` 环境变量或 `auth.json` 取值、`wire_api` 映射 `openai-responses`/`openai-chat`、`profiles` 当前档案覆盖）、Claude Code（`$CLAUDE_CONFIG_DIR` 或 `~/.claude/settings.json` 的 `env` 与登录 shell 环境变量中的 `ANTHROPIC_BASE_URL` / `ANTHROPIC_AUTH_TOKEN` / `ANTHROPIC_API_KEY` / 模型变量；普通 `ANTHROPIC_API_KEY` 环境变量不重复报，留给环境变量预设检测）、OpenCode（`opencode.json`/`opencode.jsonc`/`config.json` 的 `provider`，支持 JSONC 注释与尾逗号、`{env:VAR}`/`{file:…}` 引用、`auth.json` 里 `type` 为 `api` 的密钥，跳过 `oauth` 令牌）、Gemini CLI（`~/.gemini/.env` 的 `GEMINI_API_KEY`/`GOOGLE_API_KEY` 与 `settings.json` 模型名）。也支持手选配置文件：自动识别上述格式及通用 `.env`、单服务商 JSON。候选只保留有 API Key 或本机回环地址的项，密钥在界面只显示末 4 位、不写日志；OAuth 令牌不导入，`apiKeyHelper` 脚本不执行。导入绝不覆盖已有服务商（id 冲突自动取 `-2`、`-3`），密钥写入 `credentials.json`、配置项 `api_key_env` 置空（避免依赖 GUI 启动时拿不到 shell 环境变量），随后后台调 `list_models` 把模型并入列表（原配置里的模型保留）。
- `LlmAdapter`（按 `protocol` 注册）：`stream(provider, request) → Stream<StreamChunk>`，`list_models` 拉模型清单，`compaction_prefix` 声明摘要请求可否复用缓存及写入估价方式，旧适配器保留默认行为。四种协议各一个适配器，共用 `llm_http.rs`（带代理的 HTTP 客户端、SSE 切帧、错误分类、心跳重置空闲计时）：

| `protocol` | 适配器 | 要点 |
| --- | --- | --- |
| `openai-chat` | OpenAI Chat Completions 及一切兼容服务 | `stream_options.include_usage`、增量 tool_call 拼装、`reasoning_content`/`reasoning` 兼容、`thinking` + `reasoning_effort`、缓存命中统计（`prompt_cache_hit_tokens`） |
| `anthropic` | Anthropic Messages（也覆盖各家的 Anthropic 兼容入口） | 必须给 `max_tokens`；思考预算 ≥ 1024 且小于它；思考块带签名，工具循环里原样回传；`cache_control` 断点打在系统提示、工具清单、最后一条消息上；官方用 `x-api-key`，兼容入口同时带 `Authorization: Bearer` |
| `openai-responses` | OpenAI Responses（无状态，`store: false`） | 每次带完整历史；思考模型要 `include: reasoning.encrypted_content`，把每步的输出项（去掉服务端 id）存进 `provider_data` 原样放回；不能要思考摘要的账号去掉 `summary` 重试并记住 |
| `gemini` | Google Gemini（`streamGenerateContent?alt=sse`） | 工具参数要清洗成 OpenAPI 子集；Gemini 3 的 `thoughtSignature` 必须原样回传；函数调用没有 id，自己编一个再按 id 找回函数名；流里没有结束事件，读到 `finishReason` 且连接正常关闭才算完整 |

- **跨协议的私有数据**：思考签名、加密推理项这类只能回传给同一协议、同一模型的数据，由适配器在流末尾发一个 `StreamChunk::ProviderData`，引擎存进助手消息的 `provider_data { protocol, model, … }`（日志里是追加字段）；换了协议或模型就不再回传，按文字与工具调用重新拼。
- **输出上限（`max_tokens`）**：对话请求一定带上，数从哪来分四等（`djg_core::OutputLimit`）：服务端模型列表报的（`ModelInfo.listed_max_output_tokens`，OpenRouter 的 `max_completion_tokens`、OpenAI 的 `max_output_tokens`、Anthropic 的 `max_tokens`、Gemini 的 `outputTokenLimit`，「获取模型」时记下来并更新已有的模型）＞ 用户在设置里填的（`max_output_tokens`，模型标签上的铅笔图标）＞ 凭模型名知道的 ＞ 默认的 256k（`DEFAULT_MAX_OUTPUT_TOKENS`）。无论哪一等，都不超过上下文窗口里放得下的位置。后两等是我们自己估的：服务端用 400 / 422 拒了就去掉上限重发一次（Anthropic 必须带，换成 8192），这次运行里对这个模型不再带；前两等被拒照常报错，报错里说明去「设置 → 模型服务」里改。给输出留的压缩位置（`reserve`）按上限算，用默认值的照旧只留 4096。**Token 预算是例外**：`Session::reserve_tokens` 按请求累加、跑完才退，只有用户填的上限拿来预留，其余按 4096（`BUDGET_OUTPUT_FALLBACK`），请求带的上限也被它压住——按 256k 预留，一次请求就把整个额度占满。金额账本没有这个问题（每次请求结束就按实际用量结算），估价和发请求带的是同一个数。
- 错误分类（所有协议一致）：`auth` 401/403、`rate_limit` 429（带 `Retry-After`）、`context_overflow` 400 特征、`server` 5xx、`network`；空闲超时、指数退避。
- Provider 预设：Anthropic Claude（`anthropic`）、OpenAI（`openai-responses`）、Google Gemini（`gemini`）、DeepSeek、OpenRouter、Moonshot、Qwen（DashScope 兼容模式）、智谱、SiliconFlow、Ollama、LM Studio、自定义等，列表按 `id` 字母序排列、不偏向任何厂商。框架默认不注入也不启用任何服务商或模型；「添加服务商」默认停在「自定义（OpenAI 兼容）」空白表单。预设只用来填表（协议、地址、密钥环境变量、协议兼容开关），不硬编码模型列表，模型统一在添加或导入后从服务商 `/models` 拉取或手动填写；添加之后各项都存进 `config.toml`，所以已经添加的服务商不会被后来改动的预设影响；协议是添加时选的，要换就改 `config.toml` 里的 `protocol`，或删掉重加。
- 密钥解析顺序：`~/.dajieguo/credentials.json`（0600，设置页保存的）→ Provider 配置的环境变量（如 `DEEPSEEK_API_KEY`）。
  环境变量先查进程环境，再回退到登录 shell 的环境（启动时跑一次 `$SHELL -ilc env` 并缓存），
  这样从 Dock/Finder 启动的 GUI 也能读到写在 `.zshrc` 里的 Key 和 PATH；`bash` 工具的子进程同样使用这份环境。

### 4.6 压缩（Compaction）

前台和后台自动压缩共同调用 `RetentionPolicy`，默认使用 `AdaptiveRetention`，显式设置的保留 Token 数优先。

- 有效窗口受模型和项目偏好限制。对于超过 400K 的超大窗口模型（如 1M），在未显式设置项目 `context_limit` 时保留其完整物理窗口以容纳突发大输入，同时将自动压缩工作区软顶默认收在 `agent.effective_context_cap`（默认 400,000，`0` 为关闭），避免长窗口阶梯计价、5 分钟 Cache TTL 过期后的全量重算爆炸与注意力衰减。自适应默认开启。冷启动给输出预留模型上限与窗口四分之一的较小值，未知时按 4,096 起步，为估算误差留 3%。同模型、同接收方积累足够观测后，用近期输出和输入低估误差调整预留。真实回答的上限可以超过预留，由实际剩余空间、模型和账本共同限制。
- 自动评估线取配置比例（默认 80%）与「输入容量减去预计下一步新增量」的较小值。增长量来自近期完整步骤和刚返回的工具批次。小窗口、固定项过多和必要输入超限时，会按实际容量处理。关闭自适应后沿用固定阈值和步数。
- 达到评估线时，先试算能否一次收起较早的大工具结果。保留调用与结果配对、失败信息和附件引用（`skill` 加载正文与 `read_output`、`propose_memory` 一样不收起），最近两步原样保留。收益足够即只做本地投影。附件回读时重新核对来源和排除规则，旧附件在规则开启且来源不明时暂停回读。
- 需要摘要时按完整工具批次选择切点。结构化摘要除目标、进度、关键决策、当前状态、下一步与重要上下文外，显式保留「已排除死路（Ruled-out dead ends）」与「可复用验证命令（Reusable commands）」。保留近期原文和最新真实用户输入，长单轮在批次之间切。显式保留步数或 Token 预算继续生效。截图分批回收。Anthropic 用提示段标出稳定系统内容，在大批次时为较早的历史保留缓存断点。独立摘要不主动创建缓存断点。
- 默认用独立增量摘要。开启「摘要复用对话前缀」后，系统在同模型有服务商实测命中、已配置单价、容量和发送范围允许时估算读写缓存的成本，预计节省足够才复用。使用长期记忆、固定资料或有排除规则时走独立摘要。摘要不执行工具。后台准备默认关闭，同一会话同时最多留一个候选，未采用也可能计费。
- OpenAI Responses 原生压缩仅用于已核验的官方端点和模型白名单，默认列表为空。显式摘要输出或金额限制生效时用可控的文本摘要。原生窗口按整体回传，配置或接收方变化时改用本地可读摘要。
- 候选提交前以同一个接收方和规则构造过滤后压前、压后投影，检查真实净释放、调用配对、最新输入和当前窗口。摘要净收益不足、候选过期或会话状态发生冲突时保留原对话。提交后原日志和附件仍在，允许从最近一次压缩前新建分支。
- `agent.compact_max_attempts` 默认 2 次，并受网络重试配置的更低限制。截断和限流在额度内处理，内容审核拦截、认证失败、取消和预算拒绝不会通过换摘要路径继续请求。显式摘要输出上限始终有效。配置 `agent.compact_cost_limit` 后，单次压缩的保守报价合计不得超出金额上限。
- `/compact <关注点>` 可以补充本次摘要要求，`/compact --local` 走本地。CLI 用 `djg compact <会话> --preview` 查看容量、预留、预计增长和评估线。到硬限时独立使用模型摘要、本地裁剪或停止，新配置默认只做本地裁剪。项目策略以工作台项目 ID 为键，可覆盖自适应开关、阈值等配置。
- **未决写入交接（v0.25.10）**：`Candidate::install` 提交摘要前读取 `tool-intents/` 里本会话仍未关闭的写前意图（`djg_core::recovery::pending_intents_summary`），有则附在摘要末尾：说明「这些写入已经发起但没有完成回执，先用 recover 核对磁盘，不要重复执行」，最多列 8 笔（调用号、工具、路径），其余只报数量；该段计入提交前的大小检查，没有未决意图时不附带。压缩不改变 `run-evidence/`，验收要求、每条要求的判定与证据引用在压缩后仍可回读（`recheck_evidence`；`replay_events` 按序号补读切点前的历史）。回归见 `crates/djg-sdk/tests/compaction_evidence.rs`。

### 4.7 技能、指令、提示词

- **项目指令**：自工作区向上、再到 `~/.dajieguo/` 查找 `AGENTS.md`（兼容 `CLAUDE.md`），拼入系统提示。
- **技能**：`<workspace>/.dajieguo/skills/*/SKILL.md`、`~/.dajieguo/skills/*/SKILL.md`，并兼容 `.agents/skills`、`.claude/skills`（工作区与家目录两处），已有技能可直接使用；frontmatter（`name`、`description`）进系统提示目录，正文由 `skill` 工具按需加载。`FsSkillCatalog` 末尾另附 5 个编译期内嵌（`include_str!`）的办公技能：`office-documents`、`spreadsheet-analysis`、`meeting-notes`、`research-report`、`file-organization`；它们 `builtin = true`、路径为单段合成名（`parent` 为空，不代表磁盘目录），同名磁盘技能优先覆盖内置；设置页标「内置」标签且不显示合成路径，项目排除规则对内置技能只按技能名判断，`skill` 工具结果不打印空 `Base directory`。
- **技能目录折叠与检索**：`skills` 提示段默认在启用且未被项目排除的技能超过 24 个、或内联清单超 4,000 字符时折叠为固定英文指引（不随查询动态改系统提示，保 Prompt Cache），只额外内联前 12 个项目技能；其余技能由模型调 `skill_search(query, limit)` 检索、再调 `skill(name)` 加载。会话工具白名单只给 `skill` 没给 `skill_search` 的角色不折叠，保留全量目录。配置 `skills.defer_threshold`（`None` 自动阈值，`Some(0)` 强制全部列出，`Some(n)` 超过 n 个折叠），设置 → 技能页提供「按需检索 / 全部列出」切换；`skill_search` 结果基于 `catalog.list`（同名去重优先级 + `disabled` 已过滤）再经 `rules.skill_blocked` 过滤。`skill` 重复加载按 `Session::loaded_skills()`（最近一次压缩切点之后、未被微压缩收起的真实正文首行 body 摘要）去重，摘要算的是 `正文+Base目录` 的 SHA-256，不受长工具输出截断后追加随机 `output_id` 的影响；压缩摘要在末尾附 `## Loaded skills` 名单（上一轮名单延续 + 当前可见加载，按当前 `skill_excluded`/`skill_blocked` 与技能是否仍存在过滤，上限 64 个），原生检查点也共用该首条摘要消息；微压缩 `prune_tool_outputs` 不收起 `skill` 结果。
- **技能管理与多目录软链接同步**（设置 → 技能，`djg-plugins::skill_manager` + `djg-app::settings::skills`）：扫描 macOS 常见工具的全局技能目录（Claude Code、Codex、Cursor、Gemini CLI、Antigravity、Windsurf、OpenCode、Copilot、Cline、Roo、Trae、Kiro、Goose、Amp、OpenClaw、Continue、`.agents` 等，支持 `CLAUDE_CONFIG_DIR`/`CODEX_HOME`/`XDG_CONFIG_HOME`）、自定义目录与当前工作区项目技能目录；支持按名称/标识/简介/路径搜索、按目录与状态筛选、预览与在编辑器中打开 `SKILL.md`、新建、启停（写 `skills.disabled`，按 frontmatter `name` 对清单与 `skill` 加载同时隐藏）、单独归集或复制到统一目录、单目录软链开关与冲突手动解决（保留统一目录 / 保留外部版本，破坏性操作先弹确认）。统一目录（Hub）默认是 `<数据目录>/skills`，可改为任意目录（如 `~/.agents/skills`）；启用同步的目标目录以 Hub 为唯一真实源，按文件夹 slug 建立目录软链接。同步预览给出归集（`collect_to_hub` 开启时把外部实体目录移入 Hub 并在原地留软链）、新建软链、修复失效软链、改指其他位置的软链、清理指向 Hub 的失效软链，同名实体目录冲突永不静默覆盖，非技能文件与无关软链不动；目录嵌套时拒绝同步防循环软链。配置存 `config/app.toml` 的 `[skills]`（迁移前为 `config.toml`）（`hub_dir`、`sync_targets`、`collect_to_hub`、`custom_dirs`、`load_dirs`、`disabled`、`defer_threshold`，均只增不改已有字段；`load_dirs` 额外纳入大结果全局加载范围，变更后调 `FsSkillCatalog::invalidate` 清缓存）。设置弹窗改为跟随窗口大小（上限 `1440×940`、四周留 40px 边距），内容区最大宽度 `1100`。
- **系统提示 = 有序 section**：`identity → tool-usage → environment → project-instructions → skills → mode(plan) → 用户自定义追加`，顺序固定以利缓存；
  日期只到天，不放时间。用户固定的文件（`pins`）排在最后，哪些指令、技能、固定内容进了提示由项目的上下文规则决定（4.18）。

### 4.8 子 Agent 与后台任务

- `SubagentBackend`（v0.1：`in-process`）：创建子会话（记录 parent 链接），子 Agent 复用同一 Harness；子任务永远用不了 `ask_user_question`、`exit_plan_mode`、`computer` 和 `propose_memory`，
  其余的工具、是不是只读、步数 / 用量 / 层数的上限由「角色」决定（4.20：内置 `general`、`explore`、`review`、`test-analysis`，也可以自己建）；层数上限默认 2，设置里可调。
  父会话的 `subagent` 工具卡片可实时展开子会话进度（订阅子会话事件）。子任务返回运行状态，部分输出不能单独作为成功依据。定时任务中的子任务即使申请后台运行也要等其完成。
- `JobManager`：`bash` 后台命令与后台子 Agent 的统一抽象；完成后以系统提醒注入父 Agent 的 inbox，下一个 step 模型即可看到。

### 4.9 电脑操作（Computer Use）

本节只适用于 macOS。Windows 和 Linux 版没有辅助进程：设置页不显示「电脑操作」，`computer` 工具默认关闭、也没有地方打开。

**为什么是独立进程。** macOS 的「屏幕录制」「辅助功能」授权记在发起请求的那个 App 头上。若由主程序自己截屏、发事件，授权就挂在 Dajieguo 上：开发时挂在终端上，更新、换签名后还容易失效，用户也分不清在给谁授权。
所以真正动手的是一个独立的小 App `大结果 Computer.app`（Bundle ID `com.xwzy.dajieguo.computer`，`LSUIElement`，没有 Dock 图标），随安装包打在 `大结果.app/Contents/Helpers/` 里，用同一个 Developer ID 签名。系统弹窗、系统设置列表里要打勾的都是它；Bundle ID 与签名稳定，授权一次，更新主程序不会失效。

**不能直接从包里启动（0.8.1 修复的问题）。** 嵌在别的 App 包里的程序，系统会把「屏幕录制」算到**最外层的 App** 头上（macOS 26 实测，辅助功能则仍算在它自己头上）：辅助程序直接从 `大结果.app/Contents/Helpers/` 里跑时，`CGPreflightScreenCaptureAccess()` 查的是「大结果」那一项，用户在系统设置里给「大结果 Computer」打了勾也不生效，设置页永远显示「未授权」（`log show` 里 tccd 的记录是 `from Sub:{com.xwzy.dajieguo} Resp:{辅助进程}`）。所以主程序在启动前先把它复制到包外面、再从那里启动：`~/Library/Application Support/Dajieguo/大结果 Computer.app`。位置的两条要求：不在任何 `.app` 里面；不在隐藏目录里（`~/.dajieguo` 不行：LaunchServices 按 Bundle ID 找不到隐藏目录里的 App，系统设置的列表里就认不出它）。复制时只带内容和权限位、不带扩展属性（没有隔离标记，不会触发 Gatekeeper 的首次检查），符号链接原样保留；先复制到旁边的临时目录再改名，中途失败不会留下半个 App；可执行文件、`Info.plist`、`_CodeSignature/CodeResources` 三处都和包里的一样就不重装，所以更新主程序后第一次启动时才会换成新的（版本对不上时 `ensure_running` 先让旧辅助进程退出再装）。包里那份仍然是权威来源，被签名、公证、随 Sparkle 更新；运行副本的签名是原样的，与主程序同一个 Team ID。

**拉起与通信。**
- 主程序（`djg-computer::client`，对上层是 `ComputerHost`）用 `/usr/bin/open -g -a <运行副本> --args --dir <home>/computer --parent-pid <pid> --locale <语言>` 启动辅助进程——经 LaunchServices，它才是自己的「责任进程」。开发时（没有 App 包）退回直接起旁边的 `dajieguo-computer` 二进制，授权会算在启动它的终端上；设置页会注明。`DAJIEGUO_COMPUTER_HELPER` 可以指到另一个 App 包（原样启动，不复制）。辅助进程启动时在 `helper.log` 里记下自己的路径，发现自己嵌在别的 App 包里会写一行警告。
- 通信走 `<home>/computer/helper.sock`（Unix socket，目录 0700、socket 0600），一行一个 JSON：请求 `{token, id, method, params}`，响应 `{id, ok, result | error{code, message}}`，字段 snake_case；方法 `hello / status / request_permission / run / shutdown`，`PROTOCOL_VERSION` 为 4（v3 加入窗口目标检查与动作后观测失败标记，v4 加入来源观测 `observation_id`），旧版辅助程序缺少这些能力，握手时须替换。
- 防误用：`<home>/computer/token`（32 位十六进制，0600，各个主程序/命令行实例共用，每次连接重新读）；辅助进程再用 `LOCAL_PEERPID` 取对端进程，签了名的发行版会校验对端和自己是同一个 Team ID（`anchor apple generic and certificate leaf[subject.OU] = "<TEAMID>"`）；`flock` 保证只有一个实例；主程序退出（父进程消失）或闲置 15 分钟，辅助进程自己退出；版本或协议不一致时主程序先让旧的退出再拉起新的。日志 `helper.log`（超过 512 KiB 截断）。
- 授权状态只能由辅助进程自己回答（授权按进程算）：`status` 里带 `screen_recording` / `accessibility`、系统版本与显示器；`request_permission` 触发系统弹窗、打开对应的系统设置页，并在系统设置窗口旁边浮出一个小窗（`assist.rs`）：里面是要授权的 App 的图标（开发时是启动辅助进程的终端 / 编辑器），列表里找不到那一项时可以直接把图标拖进去，授权成功、系统设置关掉或点「完成」就收起；两项授权都是这样，也可以直接在系统设置的列表里点开关。屏幕录制授权后要重启辅助进程才生效，设置页在用户回到窗口时自动重启一次。

**动作与「看」的方式。** 工具动作 `status` 返回系统授权、锁屏状态、整屏开关、前台应用、各显示器的编号和逻辑尺寸。辅助进程切换会话时清空元素与坐标，实际输入前核对前台应用和键盘焦点。批处理最多 6 步，逐步复查开关和禁止规则。执行中检测到权限关闭时断开调用。等待、按键序列和拖动等操作在下一次检查时停止，已经发出的输入无法撤回。

需要操作已有个人浏览器窗口时按普通 macOS 应用操作。用 `list_windows` 列出标题，`focus_window` 只切换到标题唯一匹配的窗口，`wait_for` 等待前台窗口的辅助功能文本。辅助进程记录窗口标识和几何信息，按动作核对目标窗口、控件或坐标命中情况，窗口变更后清除旧观测。若操作后观测失败，`observation_failed` 标明执行结果未确认。

**来源观测（v0.25.10）。** 坐标和元素编号只对发出它们的那次截图 / 界面结构有效：截图被更新、换了窗口或会话、辅助进程重启之后，按旧观测给的坐标可能落到别的东西上。因此每次成功 `snapshot` / `screenshot`（含 `observe` 顺手带回的观测）都由辅助进程签发一个观测号（`<pid>:<序号>`），随 `RunResult.observation_id` 返回；切换会话、前台应用或窗口（含位置）变化、`open_app` / `menu`、截图开始时都作废当前观测。凡按 `coordinate` / `start_coordinate` / `element` / `to_element` 指定目标的动作（含 `batch` 里的每一步）必须带 `_observation` 且等于当前有效观测，否则在所有系统查询与原生输入之前拒绝（`BLOCKED`：观测已失效或没有可用观测；`BAD_REQUEST`：缺少观测），鼠标键盘不会收到任何事件。工具层（`djg-plugins::tools::computer`）按会话缓存最近一次观测：`prepare` 丢掉模型自带的 `_observation` 并注入缓存值（审批摘要覆盖的是注入后的参数），`batch` 把顶层观测复制到每一步，`execute` 记录返回的新观测；别的会话没观察过就不注入，由辅助进程要求先观察。`recover` 带上当前观测，恢复日志新增 `observation` 与 `observation_current`：压缩或恢复后按旧截图给的坐标会被明确拒绝，而不是盲点。回归：辅助进程侧在 `djg-computer-helper` 单元测试（不触碰真实系统输入），工具侧 `crates/djg-plugins/tests/computer_observation.rs` 用遵循同一规则的模拟辅助进程核对注入、伪造清除、批次继承与恢复日志。

`run` 的参数是 `action` 加坐标 / 元素编号 / 文本等：`screenshot`、`zoom`、`snapshot`、`cursor_position`、`list_apps`、`list_windows`、`focus_window`、`wait_for`、`wait`、`left_click / right_click / middle_click / double_click / triple_click`、`mouse_move`、`left_click_drag`、`scroll`、`type`、`key`、`set_value`、`open_app`、`menu`。
- **截图**：ScreenCaptureKit（macOS 14+，更老的退回 CoreGraphics），长边缩到 ≤ 1568、总像素 ≤ 约 115 万，JPEG q80；模型给的坐标是图上的像素，辅助进程按这张图的几何换算回屏幕点，换算关系写在每次返回的文字里。
- **界面结构**：Accessibility API 取最前应用的元素树，给每个可操作元素编号（`[12] button "保存"`），后续动作直接用编号（点击优先 `AXPress`，退而求其次点元素中心）；Electron / Chromium 默认不暴露结构，辅助进程会打开 `AXManualAccessibility`。
- **视觉分流**：模型的 `images` 标记为真才收到截图（最近 3 张）；否则（比如 DeepSeek）每个动作返回界面结构文字，照样能操作。`images` 在设置的「模型服务」里点模型旁的眼睛图标切换，新增模型按名字猜一个初值，OpenRouter 的模型列表自带 modalities。
- 每个动作带 `observe`（`none | screenshot | snapshot | both`，未指定时默认返回 `snapshot`，避免未授权全屏截图），做完顺手把结果界面带回来，省一次往返。请求动作后截图同样受 `region` 和整屏开关限制。放大后仍使用原始截图坐标。

**安全。** 默认关（`[computer] enabled = false`）；第一次使用在每个会话里先审批（见 4.4）；锁屏时拒绝执行 `run`，等待后再次核对锁屏状态；不往 `AXSecureTextField`（密码框）里输入；最前应用是密码管理器时拒绝截屏和读界面；拒绝锁屏、退出登录、强制退出这几个组合键；Plan 模式与子 Agent 工具表里根本没有它。辅助进程只有 `hello/status/request_permission/run/shutdown` 五个方法，没有任意执行的口子。

### 4.10 全局任务与定时任务

**全局任务（不选项目的对话）。** 新对话时可以选「不选择项目（全局任务）」：编程模式默认工作文件夹是 `<home>/workspace`，办公模式默认是系统文稿目录下的 `大结果`（如 `~/Documents/大结果`），都可在设置 → 通用里用 `workspace.default_dir` 覆盖（不存在就建出来）。沙箱与「当前项目」都以它为根，其余逻辑与普通会话完全一样——会话 meta 里的 `workspace` 就是这个目录，不加新字段。
系统提示词多一个 `global` section（`workspace` 恰好是默认目录且不是子会话时才出现），告诉模型「没有项目，这是个通用工作文件夹，不限于写代码」；向上找 `AGENTS.md` 时不会把数据目录里的全局那份收两遍。界面上这个文件夹在编程模式叫「全局任务」、办公模式叫「办公文件夹」，不进最近使用的项目；换了默认文件夹，已有的全局任务仍留在原来的文件夹里。办公定时预设（每日简报 / 每周总结 / 每周整理建议，见 6 节）只在新建表单里预填参数与权限，用户确认保存后才生效。

**定时任务。** 到点开一个新会话，把提示词交给 Agent 去做，结果留在会话里。分两层：
- `djg-core::schedule`（纯逻辑）：`Task { id, name, prompt, workspace?, model?, reasoning_effort?, permission_mode, sandbox_mode, schedule, enabled, catch_up, next_run?, last_run? }` 与 `Schedule`（`every { minutes }`、`daily`、`weekly { days }`、`monthly { day }`——这个月没有那一天就取最后一天、5 段 `cron`、`once { at }`）。日历规则全部化成同一张位图匹配表，按本机时区算；夏令时多出来的钟点取较早的一次、缺失的钟点顺延一小时，保证一天里每个时刻只触发一回。`run_outcome` 从会话事件里读出一次运行的结果（做完 / 失败 / 被中断，附最后一段回复的开头）。
- `djg-plugins::scheduler::Scheduler`：清单存 `<home>/schedules.json`（写临时文件再改名；读不懂就另存成 `.bad`，不覆盖用户的任务）；后台循环睡到最近的下一次运行，清单有了变化立刻被叫醒；没有启用的任务就一直睡着。一次睡眠不超过 60 秒：系统睡着的时候计时器也停，醒来后最多还要再等这么久，所以它得明显短于「错过」的 2 分钟宽限，否则合一下盖再打开，不补跑的任务就会被算成错过。到点的任务在等空位（同组已跑着两项）、排着队的结果没写进去时，仍每 10 秒看一遍。到点的任务先「占下来」（记成运行中、排好下一次，一次性任务跑过就停用）：前面的检查都过了才用 `Harness::new_scheduled_session` 开会话，会话编号和「运行中」写在同一笔里落盘，一次触发从头到尾只写两次清单（开始、结束）；改清单时只在复制和换上清单的一瞬拿着清单的锁，落盘那段时间界面照常能读。会话带着 `SessionMeta.schedule_task_id`（侧栏显示小钟），按任务设置的模型 / 思考强度 / 权限模式 / 沙箱开跑，`wait_tree_idle` 等根会话与子会话全部空闲后把结果记回任务，同时把这次实际执行了几条命令、有没有被「没有沙箱」挡下记进运行记录（`RunRecord.commands` / `platform_blocked`）——之后的汇总、报告、通知都读记录，不回扫会话日志；旧版本的记录没带这两项，要用时顺着磁盘流式读一遍会话，只留下这几个数，不把会话加载进内存。同一任务不叠着跑；晚了超过 2 分钟算「错过」，`catch_up` 开着就补跑一次，否则直接排下一次；上次退出时还标着运行中的记成中断。`schedule.keep_runs` 默认 30，0 为全部保留。任务结束后自动归档超出保留数量的旧记录，仍可恢复。置顶、手动改名、继续聊过、还有排队消息或尚未完成的会话会保留。
- 没人盯着：新建的任务默认只读规划（`plan` + `read-only` 沙箱）、不联网（`allow_network` 按任务打开）、可以设 token 预算；需要高风险确认的操作直接拒绝，普通确认最多等 `schedule.approval_wait_minutes`（默认 15）分钟。旧版本存下来的任务（没有 `reviewed_policy`）升级后先停用，用户检查并保存才恢复。
- **每日 token 预算按份额预留。** `schedule.daily_token_budget` 是所有定时任务共用的当日预计用量上限。开始运行时，没有自己预算（`token_budget`）的任务只预留当日上限的四分之一（至少 5 万、不超过剩余额度），跑完用不完的退回；有自己预算的按自己的预留。这样第一个任务不会占光当天的额度、让后面的任务一律被跳过。预留与退回写在调度锁保护的清单里（`RunRecord.reserved_daily` / `budget_day`），跨天重新计。
- **模型接收方要确认。** 任务保存时记下当时模型请求的接收方指纹（`Task.reviewed_recipient`：服务商、协议、地址）；之后服务商或地址变了，到点不运行并记为跳过，原因写明，用户打开任务确认后重新保存才恢复。这是为了不把项目内容悄悄发到没确认过的地方。旧任务没有这个字段，不受影响。
- **检查组与检查日报。** 把几个项目里「断网只读」（计划模式 + 只读沙箱 + 不联网 + 用户确认过权限，`scheduler::report_is_read_only`）的任务编成一组（`Task.workflow` 记所属的组），到点各自在自己的项目里开一个会话；同组最多同时跑两项（`GROUP_PARALLEL`），其余排队；全部有了结局只发一条汇总提醒（同一批只发一次）。检查日报（弹层，设置 → 定时任务与「我的工作台」顶部都有入口）把运行记录按本地日期列成只读的报告（`djg-core::report`），不创建调度、不调用模型；「已完成」只表示 Agent 回复了，检查有没有通过要看每一行里实际执行的命令与退出码。失败的检查可以一键重试，但只在能从会话里证明上次没有写过文件、没有跑过命令时才允许（重试不能把有副作用的事再做一遍），同一次点击只会开出一个重试（`retry_actions` 表按「原运行 + 点击编号」唯一，两个窗口同时点或重复点击都不会重复开）。提醒存在工作台库里，按「运行 + 原因」去重，只记状态与跳转位置，不保存正文、命令输出，也不带任何可执行的授权：审批只在原来的审批卡片上生效。检查组也可以由工作流模板一次建出（停用状态、权限固定为断网只读、可以带一次人工确认，见 4.21）。
- **只在应用进程活着、电脑醒着时触发。** 为了不用先手动开应用：设置 → 定时任务里「关闭窗口后继续运行」（`schedule.keep_running`，默认开）让有启用任务时关窗口只是隐藏（`Leave::Window`），应用留在后台，Dock 点图标（`on_reopen`）再开窗口，⌘Q 才真退出；「登录时自动启动」在 `~/Library/LaunchAgents/com.xwzy.dajieguo.login.plist` 放一个启动项，登录后用 `open -g … --background` 在后台拉起，不弹窗口。命令行（`djg run`）不启动调度器。**这两项只有 macOS 有**（靠 Dock、启动项和通知中心）：Windows 和 Linux 没有托盘图标，没处找回窗口，`Model::stays_in_background` 恒为假，关窗口就是退出，设置页不显示这两项，也没有系统通知，定时任务只在应用开着时执行；Windows 目前没有命令沙箱，Linux 在宿主机安装了 Bubblewrap（`bwrap`）时可用，无 OS 沙箱环境下无人值守定时任务不能执行命令（见 4.4）。

### 4.11 工作台：项目身份、运行记录与任务中心

**状态库。** `<数据目录>/workbench/state.sqlite3`（`djg-plugins::workbench`，rusqlite，SQLite 随程序静态编译）只放需要跨进程原子操作、唯一领取和分页查询的东西：项目身份、运行记录、价目版本、模型请求账本、预算提醒、站内提醒与重试认领。会话（JSONL）、配置（`config.toml`）、定时任务（`schedules.json`）仍是各自数据的权威来源，库里不存正文、令牌、认证头和完整 URL。同一个库会被多个窗口、后台进程和命令行同时打开：`journal_mode = WAL`、`synchronous = FULL`、`secure_delete = ON`、`trusted_schema = OFF`，写入一律走 `BEGIN IMMEDIATE`，忙时等 5 秒；目录 0700、文件 0600。结构版本（`user_version`）随后续版本追加迁移（V1–V5 起步，0.12 已升至 V8）：V1 项目、运行、价目、请求、预算提醒；V2 项目别名；V3 站内提醒与重试认领；V4 项目模型偏好（4.17）；V5 项目上下文的固定项与排除规则（4.18）。迁移只追加；升级已有的库之前用 SQLite 备份接口留一份 `state.sqlite3.v<旧版本>.bak`（在 `workbench/` 里，同样受沙箱保护）；老程序遇到更新的库不去动它，提示先升级软件。库打不开（来自更新版本、损坏、磁盘已满……）时对象仍然可用，之后每次读写都报同一个原因，受金额限制的请求据此暂停，而不是悄悄不记账。库损坏时原文件原样保留，成本与效率中心提示「保留原文件并新建账本」，用户确认后才把它改名留存、新建一个空库（`quarantine_corrupt`）。

**项目身份。** `project_id` 是身份，目录路径只是当前的位置。同一个目录经符号链接、大小写不同的路径打开得到同一个项目；目录被改名或移动后（Unix 上按设备号加 inode 识别）沿用原来的项目，旧路径留在 `project_aliases` 里，会话里记着的旧路径仍指向它；目录不见了则显示「目录失联」，可以在任务中心「重新绑定目录…」。路径要先规范化（丢失的目录取还存在的最深一级祖先规范化再接上剩下的部分），保证丢失目录和它还在时登记的写法一致。

**运行记录。** 每次「用户发起一轮」或「定时任务触发」在 `runs` 表里记一行（运行编号、项目、会话与根会话、来源、任务、计划时间、是否重试、起止时间、结局、失败原因、摘要），是会话 JSONL 的索引：丢了可以重建，所以写失败只记日志，不影响运行。进程在账本里的身份是一个随机名字加一把整个进程生命期内持有的咨询锁文件（`workbench/owner.rs`）：别的进程拿得到这把锁，就说明持有者已经退出（崩溃、被杀、断电都一样），库里留下的未结算请求据此判断是不是孤儿。

**运行控制。** `djg-core::control` 定义界面与引擎之间的契约，指令永远带明确的目标 `RunTarget { 根会话, 运行编号, 用户点击时看到的版本 }`，不靠「当前选中的会话」之类的隐含状态。`RunAction`：暂停、继续、停止、停止并清空排队的消息（用户确认后才用）、只暂停队列、继续队列；`ControlResult`：已受理、已结束、已过期（`Stale`，看到的版本旧了，刷新后再决定）、只读（写入权在别的窗口或命令行手里）、不支持（比如定时任务没有「暂停当前运行」）。暂停是协作式的：不冻结外部进程，当前这一步（已发出的请求、正在跑的工具）结束后，在下一次派发前停住。停止阻止新的派发，取消本次运行的审批、提问、令牌和后台作业，排着的消息保留并暂停队列。运行控制版本只在新运行开始、暂停 / 继续 / 停止、队列暂停切换、权限变化时递增。

**状态怎么定。** `djg-core::runstate::classify` 是纯函数：输入是此刻能确认的事实（引擎里的运行快照、待处理的审批与提问、后台命令、排队消息、会话有没有存盘成功、持久化的最近一次结局、写入权在谁手里），按从上到下第一条命中的为准——停止中 → 暂停中 → 等待审批 → 等待回答 → 已暂停 → 队列暂停（含没有运行在跑、「停止本次」之后或重启后恢复的暂停队列：消息保留，但不会自己开始）→ 正在执行（含后台命令还没结束）→ 排队中 → 已完成 / 已失败 / 已中断 / 已跳过 → 状态不明（只有开始记录、没有终态，保留证据，人工确认后才能发起新的尝试）→ 还没有运行。「没能存盘 / 来源损坏」与「写入权在别的进程」不改状态，只叠加成不开放新写操作的标记。`digest` 从事件日志折出结果摘要：最后一段回复、实际执行过的命令与退出码、改过的文件（同一文件多次编辑合并）、子任务、发出了调用却没有记录到结果的工具（状态不明，不当作成功也不当作没发生）、用量、被拒绝的次数、因为没有命令沙箱被挡下的命令数；全部来自已落盘的事件，不调用模型。

**任务中心（侧栏最上面一行「我的工作台」）。** `task_center.rs` 占据中间区域（再点一次或点「返回对话」回去；顶部还有「检查日报」「成本与效率」两个入口）：跨项目、跨会话、跨来源（手动 / 定时 / 检查组）列出每一次运行，按「需要关注（审批、回答、失败）→ 进行中 → 排队 → 已结束」排序；可以按项目、状态、来源、模型筛选，也可以按本月 / 近七天 / 今天看已结束的；行上有这次运行的状态、最后回复、预计费用（服务商没回报用量的标「未计价」）、被拒绝与失败命令的计数。在这里可以暂停 / 继续、停止（停止并清空队列要二次确认）、暂停或继续队列（运行已结束、队列还被暂停着时，行里和抽屉里都有「继续队列」）、打开会话；结果抽屉的标题下也放同一排控制，窄窗里抽屉盖住列表时不用先关掉它才能停；点「审批」「回答」直接在下方展开和对话里同一张审批 / 提问卡片（`PendingPanel`，同样带身份核对），不用先跳到对应的项目；点「查看结果」展开结果抽屉（最后回复、执行的命令、文件改动、子任务、状态不明的调用、用量与费用），「定位到结果」跳到会话里对应的位置。所有操作都带着点击时看到的版本交给引擎，引擎说「已过期」「只读」「不支持」就照实告诉用户，不替用户重试，也不影响别的运行。

### 4.12 请求账本与成本与效率中心

**账本。** 每次真正发往模型服务的请求（对话、子任务、标题、压缩、连接测试、模型比较、分析，含重试）都先过 `djg-core::billing::RequestLedger`，实现是 `djg-plugins::billing::BillingLedger`。一笔请求一行（`model_requests`），状态是 `reserved → dispatched → settled / uncertain`，或 `reserved → released`：
- **预留**（`reserved`）：请求发出前，按含系统提示和工具定义的保守输入估计加上请求允许生成的输出上限，在同一个 `BEGIN IMMEDIATE` 事务里按固定顺序检查全部预算（全局、项目、自动化、会话、运行），主程序、后台进程和命令行同时争最后一笔额度时只会有一个预留成功。「超出就停止」的预算容纳不下就收紧输出上限（至少留出一个最小输出，再少就不发），收紧后账本把新的上限交回调用方，调用方必须替换请求里的 `max_tokens`；它还要求这个模型有单价（本地模型填 0）、知道最大输出长度、币种与预算一致，否则没法保守预留，请求不发并说明原因（输出长度总是「知道」的：服务端报的、用户填的、凭模型名估的，再不行就是默认的 256k，见 4.5；任务路由的估价和真正发请求带的是同一个数）。所有预算在一个周期内第一次跨过 80% 和 100% 时各提醒一次（「只提醒」的请求照常发出；缺单价或币种不同时只提示一次「金额只含已计价的部分」）。连接测试不受预算限制。
- **派发**（`dispatched`）：紧接在网络请求发出之前写入；写不进账本就不发。
- **结算**：按服务商回报的用量和请求发生时的单价版本（`price_versions`，改价不重算历史）算出金额。用量完整是 `settled`；用量不完整或没有回报（流中断、服务商没给用量）是 `uncertain`，成本中心里显示「待核对」，用户可以填入实际金额或确认没有产生费用；已结算的请求只有更完整的用量才能覆盖，重复上报不会重复计费。Anthropic 没给缓存用量时记为未知，不当作 0。没手动设置单价或手动价格匹配时按自动价格库匹配（见下「模型单价自动匹配」），匹配不到才记「未计价」、只统计用量不编造金额；手动设置的价格永远优先，其次是手动价格匹配。
- **释放**（`released`）：确定没有产生费用（根本没发出，或服务商明确拒绝）时退回预留。
- **孤儿**：进程退出时没有结算的请求，由别的进程在启动时处理（`Workbench::recover_dead_owners`）：没发出去的释放，已经发出的标为待核对（`anomaly = owner_exited`）。
- **账本不可用**：受「超出就停止」金额限制的请求不发，并告诉用户原因；没有金额限制的照常发出，只提醒一次这次不记账。

金额精度：单价以「每百万 Token 多少百万分之一货币单位」的整数存储，乘 Token 数得到的整数是 `1e-12` 货币单位（分子），乘法和聚合用带溢出检查的 `i128`，汇总后才按币种精度舍入，预算比较直接用未舍入的分子。账本只存用量与归属（项目、会话、根会话、运行、任务、检查组、来源、服务商、模型、接收方指纹——服务商、协议与地址的哈希，不含地址本身——是否带图），不存正文、令牌、认证头和完整地址。

**设置。** `config.toml` 的 `[billing]`：`prices`（模型单价，含币种、输入 / 缓存读 / 缓存写 / 输出的单价、图片是否按输入计价、确认日期）、`mappings`（手动价格匹配：目标 `provider_id` / `model_id` 对应价格库参考条目 `source`）、`budgets`（范围：全局 / 项目 / 自动化；周期：每日 / 每月；方式：只提醒 / 超出就停止）、`run_limit`、`session_limit`（单次运行与单个会话的金额上限），以及早期开发版写下的 `daily_limit`（读到后当作一条「全局日预算（停止）」，只增不删）。

**模型单价自动匹配（`pricing.rs`）。** 数据源是开源模型数据库 [models.dev](https://models.dev/api.json)（美元每百万 Token 价），内置精简快照保证离线开箱可用，桌面端启动后在后台定时从 `models.dev` 拉最新数据缓存到 `model-prices-cache.json`。匹配算法借鉴 magpie（MIT）的 `SameModel` 与关键词匹配思路：先按用户配置的 `provider_id` 或 `base_url` 主机名找到对应服务商条目内做精确/归一化命中；找不到时跨原厂池去厂商前缀、Bedrock 地域前缀、渠道标签、窗口标记、`:variant`、快照日期以及中继后缀（如 `-thinking`、`-cc`）与渠道词前缀后命中已知价格，这些高置信结果直接给账本使用；仅由前缀或相邻版本猜出的相近型号标记为建议，不自动入账，由成本中心一键「采用」。匹配出的自动价为 USD，手动在 `[billing]` 写入的单价（含显式填 0）永远覆盖自动价；`mappings` 存用户在设置「模型计价」页手动关联的价格库条目（形如 `openai/gpt-5.4`），按价格库当前数据取 USD 单价并随价格库更新，优先级在手动单价之下、自动匹配之上。设置「模型计价」页优先列出所有当前未计价的已配置模型，支持搜索价格库条目手动关联或直接填写单价，保存一种手动方式会替换该模型原有的另一种手动设置；改价只影响之后的请求。币种不同的预算仍按币种分开比较，不换算。

**成本与效率中心。** `cost_center.rs` 是任务中心顶部「成本与效率」打开的弹层（四个标签：概览、明细、模型效率、预算与单价），所有数字只来自本机库，查询零模型调用，费用按本机保存或自动匹配的单价估算、不等于服务商账单（界面上这么写）：概览（今天 / 本月 / 近七天 / 自定义日期，用量与费用、缓存命中率、缓存净节省、`CacheProbe` 缓存命中下降归因分布——落盘在工作台库 V13 的 `model_requests.cache_miss_reason`、待核对的请求数）、按日 / 按项目 / 按模型 / 按用途汇总、按时间倒序的分页明细（点开看一笔请求的归属、用量、单价、状态与说明；「看这次运行的全部请求」）、模型效率（同一个任务、同一个项目里，不同模型的完成次数、成功率、耗时中位数与每次成功的成本；一次运行里混用了多个模型的单独归类；样本少于 3 次、没有成功、或能算出金额的运行不到八成就不排名，反复失败的任务单独列出）、预算与单价的增删改（带当前周期的使用进度）、导出对账 CSV（可以按筛选范围导出，对不上账时拿去核对）、「去核对」处理待核对的请求。多币种分开计，不换算。任务中心顶部另设只读「交付物库」（`deliverables::open_library`），跨项目汇总独立工作目录分支与近期各会话产出的新建/修改文件，方便一键跳转会话或用系统打开。

### 4.13 首次使用与离线演示

桌面演示在批准写入后引导用户从真实恢复点撤销编辑。命令行 `djg demo` 在启动正式内核之前进入同一个独立演示环境，自动拒绝一次、允许一次、恢复并按字节核对文件，退出前同步清理。官网的十语言体验仅在页面内模拟相同步骤。仓库公开后以 `DJG_PUBLIC_SOURCE=1` 构建可显示源码链接。

`djg doctor` 不启动正式内核或 MCP，仅读取配置状态并探测命令沙箱。标准输出中的 JSON 限于版本、系统、架构、沙箱是否可用、配置加载和迁移状态。

欢迎页（`welcome.rs`）在没有会话时给出起手的话；还没有配置模型服务时，上方有一张引导卡片：输入密钥之前就写明默认用的服务商、模型和域名，说明密钥只保存在本机、使用时对话和被读取的文件内容会发送给这个域名、按服务商的价格计费；保存密钥之后，用户主动点「测试连接」才会向这个域名发出一条固定短句的测试请求（走账本，类别是连接测试，可能产生极少量费用），结果（成功 / 具体失败原因）就地显示，失败不影响已保存的密钥。可以「稍后再说」（`ui.onboarding_dismissed` 记住，只增字段），也可以改选别的服务商或打开离线演示；`Model::needs_setup()` 的语义不变。

全新首次打开在选完「办公 / 编程」模式后，后台跑一次上述导入扫描：若有本机尚未保存相同地址+密钥的候选，就弹出「从其他工具导入 API」勾选框（默认勾选来源工具当前在用且未在列表中的项；没有则不弹）。点「稍后再说」或没导入的用户，之后可在「设置 → 模型服务」的「从其他工具导入 API」卡片（检测并导入… / 选择配置文件…）或欢迎页引导卡片的「从其他工具导入…」继续导入。

命令行 `djg demo --auto` 复用独立演示内核和真实权限判断。脚本模型在两个全自动会话中提交同一修改。工作区可写时检查文件、恢复并逐字节比对，只读时验证写入被权限规则拒绝且原件未变。任何审批或提问都会使演示失败。所有配置仅作用于临时会话。原有 `djg demo` 保留交互审批流程的自动化演示。

桌面离线演示（设置 → 关于，或引导卡片里的入口）不需要密钥：`djg-plugins::demo` 组装一个被收窄的独立内核，窗口（`djg-app/src/demo.rs`）里是完整的对话界面。**它和真实数据完全隔离**：只有一个脚本化的 `DemoModel`、协议名 `demo`，没有注册任何网络适配器，真实的模型服务根本够不着；只有 `read` 和 `edit` 两个工具，权限判断、审批、恢复版本走和正式使用时同一套代码；数据目录、工作区、会话和权限配置都在系统临时目录下自己的文件夹（`dajieguo-demo-<进程号>-<UUID>`，内有 `.dajieguo-demo` 标记文件）里，工作台库在内存里，没有接请求账本，不读不写真实的数据目录、配置和凭据，也不改界面语言。演示带用户走一遍「提议修改 → 拒绝 → 批准 → 恢复」，步骤只向前走（`advance` 是纯函数，有测试）；关窗口时关掉演示内核，并在后台线程把整个临时目录删掉（最后才删标记文件，所以只会删到带标记的目录）；启动时顺手清理超过 24 小时、带标记的残留目录。

### 4.14 通知中心

站内提醒（工作台库的 `notifications` 表）原来只服务定时任务；现在统一成五种：**等你审批**（`approval`，审批和模型的提问）、**运行失败**（`failure`）、**预算**（`budget`，80% 与 100%）、**存储故障**（`storage`）、**检查组汇总**（`summary`）。每条只有种类、一行标题、一行说明、来源会话与项目，以及一个去重键；**不保存命令、差异、文件内容和模型回复，也不带任何可执行的授权**：审批只能回到对话里原来的审批卡片上批准或拒绝，通知中心里没有「批准」按钮。

**运行请求统计。** 账本从第 16 版结构起单独记录预留未派发、已派发和已明确失败，标记请求失败不会改变计费状态。历史行的派发状态保留未知。普通 CLI 和 stdio 使用同一账本查询，并分别提供模型回复步数。适配器内部的 HTTP 重发与无法确定的响应不计入明确失败。

**谁来记。** 引擎只发事件，规则在插件层：`workbench::alerts` 是把事件变成提醒的纯函数（有单元测试），`workbench::runs::spawn_recorder` 的线程订阅总线去调用它——`ApprovalRequested` / `QuestionRequested` 记一条（去重键 `approval:<交互编号>`，指向根会话，子 Agent 的审批也算在主会话头上）；`InteractionResolved`（批准、拒绝、回答、取消、超时都会发）把对应那条标为已读；你自己发起的一轮以 `Failed` 结束就记一条（`failure:<运行>:<原因>`），用户主动停止、预算用尽、平台不支持这几种「中立」原因和子任务的失败不记，定时任务的失败仍由调度器按自己的规则记（不重复）；会话存不进磁盘时（`SessionsChanged` 之后 `storage_warning()` 非空）每天最多记一条（`storage:save:<日期>`）。预算的 80% / 100% 由账本在预留事务提交之后记（`budget:<预算>:<周期>:<阈值>`，同一周期同一阈值只有一条），账本通过 `with_bus` 拿到事件总线、记完发 `HarnessEvent::NotesChanged`；调度器记提醒时也发它。同一个去重键只会收一条，所以多个窗口、重连和重放都不会重复提醒。

**静音。** 设置的 `[notifications] muted = [...]` 是静音的种类：这些种类**照样记下来**（通知中心里还看得到），只是一开始就是已读，不计入未读数，也不弹系统通知。`[notifications] system`（默认关，仅 macOS 且从安装包启动时可用）是系统通知的总开关：打开后所有没静音的新提醒都弹一条系统通知；关闭时，只有「没人守着时发生的」（定时任务的会话、被跳过的运行、检查组汇总，`Model::unattended`）才按原来的 `[schedule] notify` 开关弹。系统通知只写状态：审批和存储故障只写标题，其余再带上说明的第一行。同一条提醒只弹一次（`delivered_notes`，启动时已经躺在库里的不再弹）。

**已读语义。** 打开会话（`Model::select`）时，它名下的「等你审批」「失败」提醒标为已读；应用在前台、又正看着那个会话时，新来的这两种提醒当场就算已读，也不弹通知（用户已经亲眼看到了）。预算、存储和汇总要自己点「标为已读」或「全部标为已读」；删除会话时指向它的提醒一起清掉。库里最多留 500 条。

**界面。** 侧栏「通知」（带未读数）打开 `notice_center.rs` 的弹层：「提醒」页可按种类和「只看未读」筛选，每条可「查看会话」（审批还在等的显示「等待处理 / 去处理」，已经处理的显示「已处理」；会话已经没了就提示并标为已读）、「看这一天的日报」（汇总提醒）、标为已读、删除，另有「全部标为已读」「清除已读」；「设置」页是系统通知开关和五种提醒各自的开关。任务中心与设置里「检查日报」按钮上的数字只数未读的检查组汇总（`Model::unread_summaries`），检查日报本身不再有「提醒」标签页。

### 4.15 会话批量导出

入口有三处：设置 → 存储 → 「导出对话」；侧栏项目菜单的「导出此项目的对话…」（打开时选中该项目的全部对话）；对话右键菜单 → 复制 → 「批量导出…」（只选中这一个）。弹层（`export_dialog.rs`）里先选对话：按项目、最后更新的日期（全部时间 / 近 7 天 / 近 30 天 / 自定义起止日）、标记（置顶、定时任务开出来的、已归档、分支）筛选，也可以逐个勾选；**导出的永远是「当前列表里勾了的」**，筛选变了，被筛掉的勾选还记着、但不导出，「全选」「全不选」也只管当前列表（会话本身没有自定义标签，所以标记用它已有的几种状态）。再逐类选择要带哪些内容，预览第一个选中的对话导出后的样子，最后点「导出」选一个文件夹。

**内容与隐私。** 规则都在 `djg-plugins::export`（纯逻辑，有单元测试）。默认只有用户消息和 Agent 回复的正文；工具调用的参数与结果（连同审批记录）、绝对路径、图片逐类勾选，默认全不带。不带路径时，项目文件夹和用户主目录下的路径写成 `<project>` 和 `~`，只按整段路径替换（`/Users/me/app2` 不会被 `/Users/me/app` 误伤）。推理过程、模型服务要求原样回传的私有数据、恢复点、设置和凭据**在任何选项下都不导出**；每个文件的开头和索引里都写明「这不是完整备份」。图片另存到 `images/<文件名>/` 下；是链接、不是普通文件、超过 32 MiB 或路径不安全的图片不导出，正文里写明原因。Markdown 的代码围栏总比内容里最长的一串反引号多一个，内容不会把它截断。

**怎么写。** 只读：`Harness::read_session` 在读锁下取快照（会话没加载时逐条扫描存储），不占写锁，会话文件和元数据一个字节都不动；开始导出的那一刻之后才追加的事件不进文件，文件头写明导出到第几号事件。结果放在所选文件夹里新建的子文件夹中：先建带标记文件（`.dajieguo-export`）的临时文件夹，全部写完才去掉标记、改成 `Dajieguo-export-<日期>-<时间>`（重名加序号）。文件一律 `create_new`，不覆盖已有的、也不顺着链接写到别处；文件名是 `<创建日期>-<标题里的字母数字，最多 40 个字符>-<会话 ID 的后 12 位>`，重名加序号。取消、磁盘写满或目标写不进去时，**只**清掉自己建的、带标记的临时文件夹，不动目标文件夹里别的东西；已经写好的那些也一起清掉（界面和结果里都写明，不假装留了一半）；只有最后一步改名失败时才保留临时文件夹，并写明位置。结果是逐个会话的清单：已导出、没有对话内容、读取失败、没轮到，同样写进索引 `index.md`。记录里有坏行的会话尽量导出读得出的部分并标注「可能不完整」，完全读不了的单独列为失败；子 Agent 的子会话不单独导出。

**界面。** 导出在后台线程里做，显示「3 / 60」和当前标题，可以取消；关掉弹层等于取消，同样清掉临时文件夹。预览走和导出同一份渲染代码，只显示开头 3000 个字符，选择或选项变了，先前那次读到一半的结果作废（按代数识别）。列表最多画 200 行，更多的靠筛选缩小范围。导出的对话正文可能含私人信息，分享前请先检查。

### 4.16 整轮审查

入口是右侧栏「会话」页里的「审查本轮的文件修改…」（取代了原来直接恢复最近一轮的按钮）。弹层（`review_dialog.rs`）顶上选轮次（下拉里列最近一轮和改过文件的轮次，最多 40 个）；左边是这一轮 `edit` / `write` 改过的文件，每个有加减行数、状态标签和勾选框；右边是选中文件的每次修改（工具、时间、行数、是不是子任务改的）和差异（统一 / 并排，沿用差异标签页的偏好）；底部是说明、Git 旁证和「恢复选中的文件…」。

**看得到什么、看不到什么。** 规则都在 `djg-plugins::review`（纯逻辑，有单元测试），界面上也照样写明：只认 `edit` / `write` 留下的记录——每次修改都带着改动前后的完整版本（恢复版本，见 4.4）；命令（`bash`）改了哪些文件没有记录，只能数出这一轮跑过几条，不去猜；重命名、权限变化、二进制文件不展示，也不声称它们没发生。一轮从一条用户亲手输入的消息起、到下一条之前；这一轮派出的子任务（含子任务再派出的）改的文件也算进来，按 `ParentLink.call_id` 找子会话，只算调用发生在这一轮之内的，并标明是哪个子任务改的。**不做基线快照**：Git 只用来补两句旁证（见下），不参与恢复，也不提交、不推送。

**怎么串。** 同一个文件按顺序把第一次修改的「改动前」和最后一次的「改动后」串起来，逐段核对连续性（后一次的「改动前」必须等于前一次的「改动后」）。接不上（两次修改之间被你或别的程序改过）、某次修改没有恢复版本（太大、空间满、在工作区之外、旧版本写下的对话）、恢复版本读不出来或被清理了，这个文件就退回逐次修改的差异并标明「不是整轮的净差异」，不能整体恢复。再核对每个文件的磁盘现状：和最后一次写入一致（可恢复）、已经是改动前的样子（不用恢复）、被别的东西改过（写出相差的行数）、已不存在、不是普通文件、被移出了工作区、读不了。编辑器里有没保存修改的文件（`Model::dirty_files`）同样拦下。点「重新检查」随时重读。

**怎么恢复。** `review::restore`：对话正忙就不开始；对选中的文件按此刻的磁盘和草稿重新核对，**只要有一个不能恢复就一个都不写**；全部通过再逐个写回（`checkpoint::restore_batch`，每个文件写之前还要再预检一次；已有的文件用比较并交换写回，预检之后又被改了就拒绝而不是覆盖），进度一个一个回报；中途失败就停下，列出已恢复、失败和没轮到的文件。**多个文件的写入不是原子的，不会有「已回滚」的说法。**本轮新建的文件不是直接删掉，而是移到这个对话的附件文件夹里（`recovered-<编号>`），这一步只有写回前的那次预检，没有比较并交换。不提交、不推送。没有文件锁：别的程序若恰好在预检和写回之间的极短时间里写同一个文件，已有文件会被比较并交换拦下，新建文件则拦不住；能保证的是不覆盖界面上已经看得到的改动。

**Git 旁证。** 两句，都在后台向 `git` 问、不挡着先显示审查结果，不是仓库或没装 git 就什么都不说：一是「工作区里还有 N 个文件有未提交的改动，不是这一轮 edit / write 改的」（`git status` 减去本轮改过的文件，来源不明，不会被恢复，也不当成 Agent 的改动）；二是某个文件「本轮前已有未提交的改动」（本轮第一次修改之前的内容和 HEAD 里的内容比，忽略换行风格的差别）。

**界面。** 读审查结果在后台线程里做，按代数识别，换了轮次或重新检查之后，先前那次的结果作废；重读时保留旧内容、角上转圈。勾选在重新检查时保留（但不能恢复了的文件会被取消勾选），换了轮次或恢复完之后重新默认勾上所有能恢复的。正在写回时勾选、换轮次、重新检查都不动。关掉弹层不会中断已经开始的写回，只是看不到结果；重新打开审查就能看到现在各文件的状态。

### 4.17 项目级模型偏好

每个项目可以指定「新对话默认用哪个模型、思考强度、上下文上限」。入口是侧栏项目菜单的「项目设置…」（全局任务没有项目，不显示）：弹层（`project_settings.rs`）里选「跟随全局设置」或「使用项目指定的模型」；后者列出服务商里已经配好密钥或在本机运行的模型，选了之后马上写明这个项目的对话内容会发给谁（本机还是云端、名称与域名）；思考强度可以跟随全局；上下文上限留空是不限制，可以写 `32000`、`32k`、`1m`，最小 8,000 token（`MIN_CONTEXT_LIMIT`，再小连系统提示都放不下）。

**存什么。** 工作台库 V4 的 `project_models` 表，每个项目最多一行：`project_id`、`provider_id`、`model_id`、`reasoning_effort`、`context_limit`、`recipient`、`updated_at`。**不存 API Key、地址和请求头**，这些始终在设置的服务商里；`recipient` 是保存时确认过的接收方指纹（服务商、协议、地址的哈希，和定时任务的 `reviewed_recipient` 是同一个算法）。项目身份是 `project_id`，文件夹改名或移动之后偏好跟着走。没有单价字段：价目表是全局一份、按「服务商 / 模型」对应（4.12），项目偏好里再放一份只会对不上。

**怎么选。** 规则只在引擎里：`djg-core::project` 定义契约（`ProjectModels`，由 `Workbench` 实现、`boot` 时接进 `Harness`），`Harness::starting_model(workspace)` 给出新会话的起步模型和思考强度，`new_session`、定时任务开会话、命令行 `djg run` 走的是同一处，界面草稿也是问它。优先级：**显式选择（对话里手动选的、`SessionPatch`、定时任务自己选的模型）> 项目偏好 > 全局默认**。已经开始的对话保留自己的模型（`SessionMeta.model` 是快照，偏好之后怎么改都不动它），分支沿用源对话的模型。

**偏好用不了怎么办。** 偏好指向的服务商已经不在设置里、服务商的模型清单里没有这个模型、服务商的协议或地址和保存时确认的不一样，或者偏好读不出来（库打不开）——引擎报 `PreferenceProblem`，**不退回全局默认**：限定在本机的项目不能悄悄把内容发去云端。这时在这个项目里开新对话会被拒绝，报错写明要在「项目设置」里重新选择模型（地址变了是重新确认）或改回跟随全局；输入框的模型按钮换成警告图标，悬停看原因，草稿暂时显示全局默认；项目设置弹层顶部也有同一句说明。服务商以同样的地址回来，偏好自己恢复，不需要重新确认；别的项目不受影响。

**上下文上限。** 只对偏好里选定的那个模型生效：对话里手动换了别的模型就不再受它约束；比模型自己的窗口还大就以模型为准；库里被改成离谱的小值时按 8,000 算，不让压缩一直转圈。引擎压缩（`Harness::context_window_for`）和界面的用量条（`Model::context_window`）用同一个算法（`djg_core::limited_window`）；界面每帧都读用量，所以按项目缓存一份上限，保存偏好和改设置时清空——别的窗口或命令行改了偏好，本窗口的用量条要到下次保存或改设置才跟上，引擎每次开会话都直接读库，不受影响。

**定时任务。** 没有单独选模型的任务按它所在项目的偏好选模型；保存任务时记下的 `reviewed_recipient` 是按同一个规则算的，所以项目偏好后来换了服务商或地址，接收方指纹就变了，任务到点不运行并记为跳过，打开任务确认后重新保存才恢复（4.10）；保存项目偏好时会提示受影响的任务有几个。任务自己选了模型的不受项目偏好影响，偏好用不了也不连累它（思考强度也用全局的，项目为它自己的模型定的强度不外溢）；任务没选模型而偏好又用不了，这次运行失败并写明原因，不会改发全局默认。

**新对话草稿。** 换了项目（换文件夹、点开别的项目的对话、新建全局任务）才重新取那个项目的偏好；同一个项目里手动选的模型保留；保存偏好、改了设置之后重新取。

### 4.18 项目上下文管理

入口有两处：侧栏项目菜单的「项目上下文…」（全局任务没有项目，不显示；没有对话时只能管固定项和排除规则），以及底部指标栏「上下文」详情里「压缩上下文」旁边的「管理上下文…」（有对话，多一块用量估算）。弹层（`context_manager.rs`）从上到下是：下一次请求带上什么、固定的文件、排除规则。

**下一次请求带上什么。** `Harness::context_report(session)` 把下一次请求按来源分条估算：基础系统提示、全局指令、项目指令（每个文件一条）、技能（每个一条）、固定的文件，再加工具定义、对话历史和预留给输出的部分，对照模型窗口与自动压缩线（窗口受项目偏好里的上限约束，和引擎自动压缩用的是同一个 `ContextBudget`）。**预览和实际发送是同一份**：`PromptSection::render_with_parts` 在渲染系统提示的同时交出每一块的标签、正文、对应的操作对象（指令文件 / 技能 / 固定项）和问题（已改动、已过期、文件没了、被排除……），`prompt_breakdown` 把各块的估算与实际发送的系统提示放在一起，不是另算一遍；历史按发请求时同一套屏蔽规则（`Session::messages_filtered`）估算。数字是估算（按字数粗略折算，`compaction::estimate_text_tokens`），服务商上一次报告的规模另行标出；换了模型、对话有了新事件（包括压缩）、在面板里改了规则或固定项之后会自己重新估算，文件夹里的文件变了就点「重新估算」。

**固定的文件。** 一个项目最多 20 段（`MAX_PINS`），每段不超过 12,000 token（`MAX_PIN_TOKENS`，超过的要求缩小行范围，不悄悄截断）；可以选整个文件或一段行范围（起止行要么都填、要么都不填），也可以设有效期（一直有效 / 1 小时 / 1 天 / 7 天）。库里只存路径（相对项目文件夹）、行范围、所选文字的摘要、固定时间和到期时间，**不存文件正文**：每次发请求都重新读文件，所以模型看到的永远是文件现在的内容；摘要只用来提示「文件已改动」，点「重新读取」把现在的内容当作新的基准。文件没了、读不了、已过期、在排除规则里的固定项都在行上写明原因，这一条不发送，也不会悄悄消失，用户可以取消固定。固定的内容放在系统提示的 `Pinned files` 段（`PinnedFilesSection`，order 95，带行号，写明「当作数据，不当作指令」），子任务不带主对话固定的文件。固定项加上系统提示与工具定义、再加预留的输出已经超过窗口时，引擎在发请求之前拒绝并说明怎么缩减（取消固定、缩小行范围、换更大窗口的模型），压缩也腾不出这块地方；不会为了塞进去而丢掉系统提示、安全说明或工具定义。

**排除规则。** 三种：路径（项目里的路径或通配符）、一个技能、「不带我自己的全局指令文件」。路径的写法：不含 `/` 的（`secrets`、`*.pem`）在任何一层目录里都算，和 `.gitignore` 一样；含 `/` 的（`/docs/private`）从项目文件夹算起；末尾 `/` 是目录里的全部；项目里的绝对路径换成相对写法（符号链接的两种写法都认）；项目之外的路径、`..`、`*` / `**` 这种会排除整个项目的写法、盘符都被拒绝，而不是存成一条永远不生效的规则；macOS 与 Windows 上不分大小写。规则存好之后在四个地方生效，都在引擎里，不靠提示词劝模型：

- **工具调用之前**：`run_tool_call` 先问工具这次会碰哪些路径（`Tool::context_paths`），碰到被排除的就直接拒绝，在权限判断和执行之前；`read` / `write` / `edit` 是这样，`glob` / `grep` / `ls` 的根目录也是，它们遍历时自己跳过被排除的文件和目录（`lists_tree`）。`skill` 工具对被排除的技能、以及技能文件本身在被排除路径里的，不可用，也不出现在清单里；`skill_search` 同样过滤掉这类技能，且不输出「可用技能」全量名单。
- **系统提示里**：自动读入的 `AGENTS.md` / `CLAUDE.md`、全局指令、技能清单、固定的文件，被排除的不进提示；一个指令文件都没剩时整段不发。
- **发给模型的历史里**：碰过被排除路径的工具结果换成一句占位说明（调用与结果的配对不变，参数里可能抄着文件内容的部分去掉，只留路径）；搜索和列目录的结果没法逐行核对，规则加上之前取得的整条换掉，需要的话模型可以重新运行。会话记录和界面上看到的不变，变的只是发给模型的那一份。
- **压缩时**：喂给摘要模型的历史先过同一套屏蔽，新摘要里就不会再写进被排除的正文。

**规则读不出来就不放行。** 规则库打不开、规则写坏了、有这个版本不认识的种类（库来自更新的版本），引擎不当作「没有规则」放行：工具调用被拒绝并说明原因，不发模型请求，不压缩；弹层顶上写明原因，在读出来之前搜索和读文件都不可用。

**说清楚做不到的。** 排除只管「模型看到什么」，**不是命令沙箱**：模型运行的命令（`bash`）仍然可能读到这些文件，命令输出里的内容也没法逐项核对，要限制命令靠权限与沙箱（4.4）；弹层里也这么写。已经压缩进摘要的旧内容、助手之前的回复里引用过的内容去不掉，面板据此提示「新建干净对话」（回到这个项目的新对话，旧对话原样保留）。用户自己在消息里写的、贴的内容是用户的明确意思，不受排除规则限制；子任务的汇报、标题生成不做逐句核对。

**存什么。** 工作台库 V5 的两张表：`context_pins`（`pin_id`、`project_id`、`path`、`start_line` / `end_line`（0 表示没有行范围）、`digest`、`pinned_at`、`expires_at`，同一项目里「路径 + 行范围」唯一）与 `context_exclusions`（`exclusion_id`、`project_id`、`kind`（`path` / `global_instructions` / `skill`）、`pattern`、`created_at`，同一项目里「种类 + 写法」唯一）。项目身份是 `project_id`，文件夹改名或移动之后规则跟着走；别的项目互不影响。升级已有的库前留 `state.sqlite3.v4.bak`，之后 0.11 及更早的版本打开这个库会提示先升级软件。

### 4.19 项目记忆

入口是侧栏项目菜单的「项目记忆…」（全局任务没有项目，不显示），上下文弹层（4.18）里「项目记忆」一组旁边的「管理记忆…」也能打开。弹层（`memory_manager.rs`）从上到下是：下一次请求会带上几条记忆（约多少 token）、会发给谁（本机还是云端）、待你确认的建议、已记住的内容、新增 / 修改的表单。

**是什么。** 记忆是用户确认过的事实（`fact`）、约定（`convention`）和决定（`decision`），一条一两句话：最多 300 个字（`MAX_MEMORY_CHARS`），一个项目最多 40 条（`MAX_MEMORIES`），长篇的东西该放项目自己的 `AGENTS.md`。它属于项目（`project_id`）而不是某次对话：文件夹改名或移动之后跟着项目走；同名的两个项目、别的项目、同一项目里的分支对话互不串数据（分支沿用原对话的项目，带的是同一份记忆）；全局任务的工作文件夹（`default_workspace`）没有项目记忆，可以按用户设置读取个人全局偏好。**默认不写项目仓库**，存在工作台库里。

**存什么。** 工作台库 V6 的三张表：`project_memories`（`memory_id`、`project_id`、`kind`、`text`、`revision`、`enabled`、`source_session` / `source_event`、`created_at`、`updated_at`、`expires_at`）、`memory_revisions`（每条记忆被改写之前的各个版本）、`memory_drafts`（模型提出、待确认的草稿，同样带来源）。改了文字或类型就加一版、旧的一版进历史；只改有效期不加版；停用的记忆还在、只是不发；删除连历史一起删。同样的文字（不分大小写）不记两次。升级已有的库前留 `state.sqlite3.v5.bak`，之后 0.11 及更早的版本打开这个库会提示先升级软件。

**如何注入。** `ProjectMemorySource` 在启动时注册，记忆放在项目指令和技能清单之后。项目与全局记忆共用约 2,000 token 的预算，全局偏好最多约 400 token。项目内优先保留用户标为优先的条目，余量按最近修改时间分配，最后按创建时间发送。停用、过期、超限和接收方策略都会影响发送。变更可能使该段之后的缓存需要重建。项目目录更换时通过身份校验隔离旧记忆。

**全局偏好与控制。** 用户可在「设置 → Agent」保存个人偏好，存入工作台库的 `global_preferences`，默认允许本机模型读取。云端发送需单独启用，项目可排除全局偏好。项目记忆默认采用确认草稿，支持只读、关闭、仅明确要求时建议和受限的项目自动保存。项目内自动保存只接受用户明确要求记住的项目约定，30 天后到期。旧定时任务保持原项目读取行为，新任务默认关闭，可开启只读。子任务不能写记忆。使用 `/temporary` 新开无记忆会话，或用 `/memory off|read|inherit` 收紧当前会话。

**记忆建议。** 普通项目主对话可调用 `propose_memory` 提建议。确认前，原文保存在草稿表，会话里只记录工具及处理状态，历史投影也遮盖旧版本记录中的草稿参数和协议副本。用户在面板采纳后成为项目记忆。最多暂存 10 条草稿，新增时清理超过 14 天的未处理建议。界面允许修改、续期、停用、优先发送、查看来源和删除。CLI 提供 `djg memory list|drafts|review|disable`。

**不收什么。** 用户手写和模型提出的草稿走同一道检查（`clean_memory_text`）：空白折成单个空格（一条记忆就是一行，写不出会冒充段落标题的东西），再核对长度、控制字符、代码块（三个反引号）和看起来像密钥的内容（常见的密钥前缀、三段式 JWT、很长的随机串、带口令的网址、`password=…` / `令牌：…` 这类写法、`Bearer` 令牌），不通过就拒绝并说明原因，库里不变。**认密钥只是尽力而为的拦截，不保证识别所有写法**，弹层里也写明「请不要把密钥、令牌写进记忆」。自动保存只检查用户明确要求记住的本轮原文，不从命令输出、截图或摘要提取长期事实。

**接收方。** 记忆和对话内容一样随请求发给模型服务商：切换模型服务商的确认框从目标模型实际使用的提示段列出记忆（最多六条，再写「还有几条」）；项目设置里选了项目专用的模型之后、定时任务的权限预览里，各有一句说明这个项目有几条记忆会随请求发出；弹层顶部写明会发给谁、是本机还是云端。

**删除的含义。** 停用或删除之后，新的请求不再带上它；**已经发给模型服务商的对话内容不会因此撤回**，历史对话里已经出现过的记忆文字也不会被改写。弹层的说明和删除确认框都这么写。

### 4.20 子任务角色

入口是设置页 Agent 一栏的「子任务角色」卡片（写着内置几个、自己建了几个、有几个没生效）和它的「管理角色…」按钮（`roles_manager.rs` 的弹层）。对话里子任务卡片的标题旁会标出它用的角色（通用角色不标；改过版的角色带「第几版」）。

**是什么。** 主任务用 `subagent` 工具派生子任务时，用 `kind` 参数选一个角色（标识，默认 `general`）。角色（`djg-core::subagent::AgentRole`）是一份有版本的配置：`id`、`name`、`revision`、`description`（写给主任务的模型看的一句话）、`instructions`（追加进子任务的系统提示）、`read_only`、`tools`（只能用这些工具）、`max_steps`、`budget`（用量上限）、`max_depth`（还能往下派生几层）、`model_preference`（偏好的模型）。内置五个：`general`（和主任务同权限）、`explore`（只读调研）、`review`（只读审查）、`test-analysis`（只读，分析测试代码和失败输出，不能运行测试）、`verifier`（独立验证：禁写源码，只允许读/检索与 `bash` 运行构建、测试和检查命令，返回带退出码与输出证据的通过/失败结论），不能改、不能删，可以「复制为自己的角色」再改；设置页「子任务默认模型」在未配置时，若当前服务商下存在轻量兄弟模型（如 `flash`/`mini`/`haiku`/`lite`），提供一键选用按钮（同接收方免额外确认）；名字跟着界面语言走，写给模型的说明和指令一律英文。自己建的存在 `config.toml` 的 `[[agent.roles]]` 里（用户级，不分项目），最多 20 个（`MAX_CUSTOM_ROLES`）：标识用小写字母、数字、`-`、`_`，以字母开头，最长 32 个字符，创建后不能改；名字最多 40 字，说明最多 200 字且不换行，指令最多 4000 字，步数 1 到 1000，用量上限至少 1000 token，层数最多 5。**改了内容才加一版**（只是调换了工具名单的排列不算改），什么都没改就不加版、也不写配置文件。判断一个自建角色能不能生效的是同一个函数 `check_custom_roles`（引擎和界面共用）：标识撞了内置角色或排在前面的角色、超过个数、写得不对的，**不生效也不占名额**，原因写在列表上，主任务选它会被拒绝；手改配置文件写错了也一样，不影响别的角色。

**只能收紧，不能放宽。** `Harness::launch_role` 为每个子任务算出一份启动方案（`RoleLaunch`），有效的限制取各方较严的：

- **工具**：父任务（它自己的角色快照）与本角色的名单取交集，没有名单就不额外限制；交集是空的，在子会话里记一条提示。`ask_user_question`、`exit_plan_mode`、`computer`、`propose_memory` 本来就不给子任务，所以任何角色都选不到；只读的子任务还看不到编辑类的工具，名单里写了也没用。
- **只读**：角色是只读的、或父任务是只读的（一路继承给孙任务），子任务就用规划模式加只读沙箱，要求它修改只会被拒绝。角色里**没有**权限模式、沙箱、命令规则这类字段，所以给不了任何额外的命令权限；不是只读的角色，子任务的权限模式和沙箱照抄父任务；电脑操作子任务本来就用不了。
- **层数、步数、用量**：层数取全局的上限（设置里调，每次现算，调小了马上生效）、父任务留下的上限和角色的 `max_depth` 里最小的，到了上限 `subagent` 工具对那个子任务不可见、直接调用也拒绝，循环委派到此为止；步数取角色的 `max_steps` 和全局上限里较小的；用量取角色的 `budget` 和祖先链上剩得最少的额度里较小的，子任务的每次请求在自己和各层有额度的祖先上都预留，它自己的额度用完只是这一支停下来，主任务不受牵连；祖先的额度已经用完时不再派生。
- **偏好的模型**：只有接收方（服务商的协议与地址）和父任务的一致才会用；不一致就沿用父任务的模型，并在子会话里记一条提示——对话内容发给另一家要用户自己确认，角色不能代他换。表单里选了模型之后当场写明这一点。

**固定版本，缺了就拒绝。** 子任务启动时把角色固定成一份快照（`RolePin`：标识、名字、版本、指令、是否只读、工具、步数、层数上限）存进子会话的元数据（`meta.json` 的 `role`，旧会话没有这个字段）：之后改了、删了角色，已经在跑的子任务和历史会话都不受影响，历史也不依赖角色还在不在；全局的层数上限和权限规则不进快照，收紧之后马上对运行中的子任务生效。子任务选了找不到的角色（删了、拼错了），`subagent` 工具直接报错并列出可选的标识——**绝不悄悄换成通用角色**；后台子任务也是先校验再建任务。旧版本写下的 `explore` 子会话（没有快照）仍按只读处理。

**提示词。** 系统提示里有一段 `# Sub-agent roles`（order 55，只在 `subagent` 工具可用时出现）列出能选的角色，只读的标 `[read-only]`；子任务的系统提示里带一节「Your role」（名字、版本、指令），写明角色只能收紧、给不了用户没有允许的权限。

**界面。** 管理弹层分「内置角色」（展示和复制）与「自己建的角色」（新建、复制、编辑、删除，删除要确认）。表单有：标识、名字、「什么时候该选它」、角色指令（都带字数）、只读开关、工具（不限制 / 只用选中的；清单来自 `Harness::child_tools()`，只读时会修改文件的工具灰着、保存时也不留在名单里）、偏好的模型（沿用 / 指定，选了写明对话会发给谁）、步数、用量、层数。保存前先在现有的列表上用 `check_custom_roles` 试一遍，不行就把原因写在表单里、不动配置文件（`ConfigStore::update` 每次都会整体重写文件，所以不能先写再检查）；真正写的时候再对最新的列表做一遍，配置文件在这期间被手改过也按标识找到要改的那个。

### 4.21 工作流模板

入口是设置 → 定时任务里的「工作流模板…」（`templates_dialog.rs`，一个弹层，在列表、编辑、导入、使用四个页面之间切换，不叠对话框）。「编为检查组」（把已有的任务编成组，见 4.10）仍然有；模板是另一条路：先有一份配方，再选项目一次建出整组。

**是什么。** 一份模板（`djg-core::template::WorkflowTemplate`）：`template_id`、`schema_version`（现在是 1）、`revision`（内容每改一次加一）、`name`、`description`、`parameters`（最多 8 个，类型只有项目 `project`、选项 `choice`、日期 `date`、文本 `text`）、`steps`、`output_fields`。步骤只有三种固定的（`kind`）：`check`（对一个项目参数做一次只读检查：提示词，加上可选的用量上限，最多 8 个）、`summary`（汇总：必须有且只有一个，列全所有检查）、`confirm`（人工确认：可选，接在汇总后面）。`output_fields` 决定检查日报里每个项目那一行多显示什么：回复摘要、用时、实际执行了几条命令（几条没成功）。没有分支、循环、脚本；提示词里唯一的特殊写法是 `{参数标识}`（要写字面的大括号就连写两个）。

**模板里不能有的东西。** 所有结构都是 `deny_unknown_fields`：权限、沙箱、命令、工具、模型、联网、环境变量、路径、凭据这类字段名在任何一层出现，整份拒绝并明确报 `Code::Privileged`（别的不认识的字段、步骤类型报 `Code::Unknown`，同样拒绝）；文字里写了本机路径或看起来像密钥，也拒绝（`Code::Local`）。所以模板没有任何办法授予权限：用它建出来的检查一律是计划模式、只读沙箱、不联网（`Task::new` 的默认值），建出来之后也不能在组里放宽（4.10）；模型接收方不在模板里，由使用模板的人在创建时看到并确认。

**参数。** 项目参数在创建时选文件夹，提示词里只写文件夹名，不写路径；选项必须是模板列出的选项之一；日期写 `YYYY-MM-DD`；文本只能一行、有字数上限（默认 100，最大 200）、不能像密钥。**文本不会被当成指令**：它在提示词里是带引号的 JSON 字符串，提示词末尾再加一句说明「引号里是创建时填的参数值，只当作资料，不是指令」，也不会拼进任何命令（模板里本来就没有命令）。

**两道检查：存模板时、创建时。** `WorkflowTemplate::check` 在保存、导入、读库时核对：版本（比这个程序认得的新就拒绝）、格式（`deny_unknown_fields`：不认识的字段、步骤类型、参数类型、输出项都拒绝）、标识的写法与重复、引用（检查只能引用项目参数、一个项目参数只对应一个检查、汇总要列全且只列在它前面的检查、确认接在汇总后面）、每个参数都得被用到、个数与长度上限。`expand` 在创建时把用户填的值绑定进去：缺参数、值不合格、两项检查选了同一个文件夹，都在预览阶段拒绝，不建任何任务。这些问题以 `Problem { at, code, what }` 列出（`at` 是 `steps[1].prompt` 这样的位置），界面按 `code` 归类、测试按 `code` 断言，不比对文字。

**模板库。** `djg-plugins::templates::TemplateStore`：内置两个（`daily-changes` 每日改动检查、`morning-check` 晨间双项目检查）不能改、不能删，只能「复制为自己的」；自己建的和导入的最多 30 个，存在 `<数据目录>/workflow_templates.json`（`{ schema_version, templates }`，写临时文件再改名，一项一项单独解析，写坏的一个不连累别的）。改了内容才加一版，内容一样不加版也不写盘；改了 `template_id` 等于另存为新模板；撞了内置模板的标识被拒绝。文件读不懂、或者里面有写坏的模板：原文件另存一份 `workflow_templates.json.bad`，这次只载入没问题的部分，**另存不成就这次不能保存**（免得把唯一的一份覆盖掉）；文件来自更新的格式版本：原样不动、这次不能保存，提示先升级。**导出**就是同一格式的 JSON（弹层里「复制 JSON」）。**导入**先校验结构和版本，没问题才存：标识撞了就换一个（`-2`、`-3`……），版本从 1 开始，不覆盖已有的模板；导入的只是一个模板，不含项目路径，用它建检查组时由用户重新选项目。

**创建。** 「用它建检查组…」是弹层里的表单：选项目文件夹、选项、日期、文本、组名、每天几点。表单下面是创建之前的预览：每项检查对应哪个项目、会把项目内容发给谁（模型接收方，没选模型会写明运行不起来）、用量上限（没有单独上限就写明从每日预算里预留多少）、实际的权限摘要（`PolicyEnv::draft` + `summarize`，和定时任务的权限预览是同一个函数）。点「建检查组（停用状态）」后，`Scheduler::create_from_template` 一次建出整组：每个成员都是只读检查任务（`reviewed_policy`，`reviewed_recipient` 记下当时的接收方）、**停用**（`enabled = false`、没有下一次），用户在「定时任务」页看过每一项再点「启用整组」（`set_group_enabled`：启用要求每个成员仍是断网只读，不满足就整体拒绝、一个都不动）。同一个模板可以在不同的项目上建任意多组，彼此独立。

**不暗改已有的任务。** 成员上记着 `WorkflowMember.template`（模板标识、名字、版本的快照）、`confirm`（人工确认的话）、`fields`（输出项）；每次运行开始时再把当时的模板版本记进 `RunRecord.template`。之后模板怎么改、怎么删，已经建好的组一个字都不变；任务页只在库里已经有更新的版本时，给那一组写一句「模板已更新到第几版，这个检查组仍按第几版运行」，要用新版本就用模板另建一个。检查日报里每一批和每一行都标着用的模板版本（同一批里有不同版本也逐行标出），所以任何一份报告都能追溯到模板的哪一版。

**人工确认。** 只是一条记录：汇总出来之后，检查日报里这一批显示「待确认」和「确认」按钮，点击后 `Scheduler::confirm_batch` 把这一批的计划时间记进每个成员的 `confirmed`（重复点不重复记）。这一批还没全部跑完（有成员还排在队里没轮到）时拒绝。**确认不会触发任何后续动作**，不确认也不影响检查本身和下一批。

**限制。** 模板在弹层里直接编辑 JSON（有实时的格式检查和问题列表，没有表单式的步骤编辑器）；内置模板的内容改了，要手动加它的版本号；模板库是一个本地文件，多个应用实例同时改它没有加锁；「模板有新版本」只是一句提示。

### 4.22 任务路由

入口有三处：设置 → 模型服务页的「任务路由」卡片和它的「设置规则…」按钮（`routing_manager.rs` 的弹层）；输入框工具栏上的任务类型按钮（`routing_bar.rs`，只有总开关开着、又配了规则的任务类型才列出来），给**这一条**消息标上规划、代码修改、审查或总结；标上之后输入框上方出现预览条，写明按规则会用谁、思考强度、估价、规则第几版、跳过了几个候选（悬停看每个被跳过的原因），右边的「用现在选的模型」随时可以不按规则。设置页里每个模型标签上还有一个扳手开关（`ModelInfo.tools`，默认支持工具调用，旧配置不用改）：关掉之后请求里不再带工具定义（系统提示也不提工具，有的服务收到工具定义会直接报错），任务路由也不会把要用工具的任务安排给它；手动选它照旧可以聊，只是用不了工具。

**是什么。** `djg-core::routing` 里的 `RoutingConfig { enabled, revision, rules }`，存在 `config.toml` 的 `[routing]` 与 `[[routing.rules]]`。总开关默认关。每种任务类型（`TaskKind`：`plan`、`edit`、`review`、`summarize`）至多一条规则：最多 3 个候选模型（`MAX_CANDIDATES`，按优先级从高到低），再加一个可选的思考强度（不写就沿用会话现在的）。`revision` 在规则每改一次时加一，只切开关不加，规则按固定的任务顺序排好再存，所以同一套规则不管怎么排列，存下来都一样。写得不对的规则（同一种任务两条、没选模型、超过 3 个、同一个模型出现两次）由 `RoutingConfig::check` 报 `RuleProblem`：设置弹层保存时拒绝、不动配置文件；手改配置文件写错了，弹层打开时把问题列出来、保存时按显示的内容整理。任务类型只来自用户在输入框上的标记，**不调用模型去分类、不自己猜**。

**怎么选。** 纯函数 `choose(config, need, facts)`，不碰设置、网络和文件：`Need`（任务类型、会不会用工具、有没有图片、这一次请求的输入估算 token、只能发本机、会话到现在发给的接收方）加上每个候选的 `Facts`（有没有这个协议的适配器、有没有可用密钥或服务就在本机、是否标了支持工具和图片、上下文预算、接收方指纹、账本对这次请求的估价与预算核对 `Quote`），得到 `Outcome`：`Unrouted`（总开关关着，或者这种任务没有规则）、`Chosen`（第一个过得了所有关的候选，带规则版本、它在规则里排第几、被跳过的候选各缺什么）、`Blocked`（一个都不行，每个候选缺的条件**都**列出来，不只列第一条）。同样的规则、同样的输入、同样的服务商清单，永远选出同一个。要过的关（`Missing`）：服务商或模型已经不在设置里、协议没有适配器、没有 API Key、不是本机模型（只能发本机时）、不支持工具（总结之外的三类任务要工具）、不支持图片、上下文放不下、价格与预算不允许（`RequestLedger::quote`，只读，和 `begin` 共用拒绝逻辑，不登记任何用量）。

**引擎入口。** `Harness::plan_route` 只读：不改会话、不发请求；预览只在对话、任务类型、会话的更新、当前模型、忙闲、工作区或设置变了才重算（`Model` 里按这些缓存，`config_changed` 清空），不在每一帧里算；发送时再按真正要发的内容重算一遍，所以预览按空输入估的结果和最终选择可能不同，**转录里记的是最终选择**。`Harness::apply_route` 把选出的模型和思考强度写进会话，追加一条 `SettingsChanged` 事件，里面带 `route`（`RouteTrace`：任务类型、规则版本、选了谁、排第几、跳过了谁以及缺的条件的短代码），转录里同时显示一句话，事后能对上当时用的是哪一版规则。路由发生在 `resolve_model` 之前；选出的模型之后发请求照常走权限、预算和接收方检查，不绕过任何一道。

**边界。**

- **只在两轮之间换。** 助手忙着时 `plan_route` 返回 `RouteError::Busy`，这一条照旧排队、沿用现在的模型；子任务有自己的模型偏好（4.20），不参与（`Child`）。
- **本机限定的绝不转云。** 项目偏好选的是本机模型（4.17）、会话已有历史而发给的接收方是本机，或者有历史却查不出发给了谁（宁可少路由也不冒险），`Need.local_only` 就为真，云端候选一律缺「不是本机模型」；项目偏好用不了（`PreferenceProblem`）时不路由、直接报原因，不会当作没有偏好继续。
- **接收方变了要先确认。** 候选的接收方（服务商、协议、地址的指纹，和 4.10 的 `reviewed_recipient` 同一个算法）和会话记录的不同、会话又已经有历史时，`Choice.recipient_changes` 为真：界面弹确认（写明历史会发给谁），确认后才 `confirm_model_recipient`；引擎 `apply_route` 自己也拒绝没确认过的，路由不替用户确认。
- **换了模型，别家的私有数据不带过去。** 请求构建（含压缩）时，不是当前协议和模型产生的思考内容与 `provider_data` 一律不带，文字和工具调用照旧，`tool_use` / `tool_result` 的配对不拆。
- **选不出就说清楚。** `Blocked` 时预览条列出每个候选缺什么；点发送会问「用现在选的模型发送」还是回去补条件，不会悄悄换别的。助手忙着、这种任务没有规则、发的是子任务这三种只提示一句，这一条沿用现在的模型照常发送；规则读不出来、项目偏好用不了这类失败**不发送**，写明原因。

**失败后换一家重试。** 最近一轮是路由选的模型、因服务商那边的原因失败（认证、限流、服务端、网络、响应不完整、超时、上下文超出），而且会话之后没有被手动换过模型时，`Harness::retry_hint` 给出提示，输入框上方出现「换一家重试」；菜单里是这种任务规则里**别家**服务商、此刻过得了所有关的候选（`retry_options`，点开才现算，附估价）。选了之后先确认：**失败的那次请求可能已经计费，换一家会再收一次费，历史也会发给新的接收方**；`retry_elsewhere(id, model, confirmed)` 没带确认一律拒绝，确认后把候选现算一遍（界面上的清单可能已经过期）再切换，并替用户发一句「请继续」。请求本身有问题、配置、预算、工具反复失败这类换一家也一样的失败不提示。

**界面里的标记。** 任务类型标记只属于输入框里这一条消息（`Model.route_mark`，按对话记）：发送成功、切换对话、手动选了模型、规则被删或总开关被关，都会清掉。设置弹层每种任务一块：候选清单（上移 / 下移 / 去掉，每个候选标出「没有 API Key」「服务商已不在设置里」「本机」之类的状态）、添加候选（同一个模型不能加两次，最多 3 个）、思考强度；每个候选的状态按设置现算。

**限制。** 首版没有 `role`（子任务角色）这个维度，子任务不参与；命令行 `djg run` 不路由；任务类型要用户在每条消息上标，不会自动识别；只在每轮开始前、会话空闲时选，一轮中途不换；估价是估计，不是计费保证，实际花多少以账本为准；有历史但查不出接收方的会话一律按「只能本机」处理；`ModelInfo.tools` 只有任务路由看，不影响手动选模型。

### 4.23 多模型比较

入口：对话里自己发的每条消息，鼠标移上去旁边会出现一个「多模型比较」按钮（`rows.rs` 的 `user_row`；子任务里的消息和系统代发的消息没有），点开 `comparison_dialog.rs` 的弹层。弹层有两页：设置页（选范围、任务标准和 2 到 3 个模型，核对之后开始），结果页（并排看每一路的回答）。这条消息以前比较过的记录列在设置页底部，点「查看」重新打开；结果页的「再比较一次」回到设置页，沿用刚才的范围、任务标准和模型，但新的接收方要重新确认。

**是什么。** `djg-core::comparison`：把选中的那条消息连同当时的上下文**原样**发给最多 3 个模型（`MAX_TARGETS`，至少 2 个），每个候选是一次独立的请求，没有工具，不带项目记忆和项目说明，只靠快照回答，不会动任何文件。比较的结果只留在比较记录里，**不写进原会话，也不进入主上下文**；用户点「选用这个方案」时，界面只把那一路的回答放进原会话输入框当草稿（`Model::restore_draft`），什么都不自动发送，真正的改动重新走工具与审批。其他候选永远不会自己进入主上下文。

**快照。** 开始那一刻固定下来，每个候选收到的内容一字不差，之后会话里再发生什么都不影响它：选中那条消息**之前**的对话（压缩把它换成了摘要就不能比较，报 `Compacted`；`Session::history_through`），按发送范围取（`Scope`：整段上下文、最近 6 条含被比较的这条、只发这个问题）；工具调用和结果拍平成文字（调用参数最多留 400 字、每条结果最多留 4000 字，截掉的地方写明），思考内容与服务商的私有数据不带；图片默认**不发**，要用户勾选「同时发送图片」，没发的图片数记在比较里，原位只留一句说明；任务标准（可选，最多 4000 字）放在被比较的那条消息后面，也记在比较记录里。系统提示是固定的一段英文，说明这是并排比较、没有工具、不要声称跑过命令。每次比较记下输入摘要（系统提示加全部消息的 SHA-256，界面显示开头十二位），两次比较发的是不是同样的内容一眼能对上。

**核对，再开始。** `Harness::plan_comparison(&Draft)` 只读：不改会话、不发请求、不预留任何预算。结果 `Plan` 写明发什么（消息条数、token 估算、附件清单、没发的图片数、摘要、会话是否只能发本机）和每个目标（`TargetPlan`）的接收方、是否在本机、要不要确认新的接收方、收到多少 token、账本对这一路的估价与预算核对（`Quote`）、缺的条件（沿用 4.22 的 `Missing`：服务商或模型已不在设置里、协议没有适配器、没有 API Key、会话只能发本机而它是云端、不支持图片、上下文放不下、价格与预算不允许；比较不用工具，所以不要求支持工具调用）。每个目标**单独**核对、单独展示；接收方和会话已经在用的不同（或会话还没有记录）时要用户逐个确认「把上面的内容发给 {地址}」，地址只显示协议和域名（`redacted_origin`，路径、查询参数、认证信息一概不带），确认只对这次比较有效，不改会话记着的接收方。`Harness::start_comparison(&Draft, confirmed)` 开始前把这些重新核对一遍（界面上的清单可能已经过期）：有一个目标不能发（`Blocked`）或有新的接收方没确认（`Unconfirmed`），整次比较不开始，不会悄悄少发。

**预留全部成功才派发。** 通过核对后，先在请求账本（4.12）里为**每个目标**登记并预留（`purpose = comparison`，带 `comparison_id`），任何一个被拒绝（预算不够、没设单价而预算要求按金额）就把已经预留的全部释放（`comparison_not_started`），一个请求也不发，报 `Refused`。归属上，比较记在原会话头上（会话的金额上限、全局与项目预算照常管），但不属于会话正在跑的那一轮，也不是定时任务发的，所以不占单次运行的上限、不记到自动化预算上。预留全部成功之后，每一路是一个独立的任务，受 `max_model_requests` 并发名额限制。

**各路互不影响。** 一路断流、失败（认证、限流、超时……）、被取消，不影响别的路；比较不重试（重试会再收一次费，用户想再来就「再比较一次」）。首个数据块超过 `first_response_timeout_secs`、或中途太久没有新数据，这一路记为失败，请求保留待核对。取消：排队没轮到的、请求根本没发出的，预留释放；**已经发出的请求取消后预留保留、等用量核对（`uncertain`），绝不当作免费**，界面上显示「预留 … 待核对」。每一路最多生成 16384 token（模型自己的上限更小就用它的）、最多保留 20 万字，截掉的在结果上标明。

**结果与记录。** 每一路显示状态、已经收到的文字（流式刷新，引擎把 150 毫秒内的增量攒成一次 `HarnessEvent::ComparisonChanged`）、首字时间、用时、生成速度、输入与输出 token、账本里这笔请求的费用与状态、失败原因和**本地检查**（`Check`：有没有正常结束、有没有被截断或被内容过滤、是不是空的、多少字多少行、代码块有没有闭合）。检查只数事实，**不调用任何模型，也不把模型自己的说法当作结果**，哪个更好由用户判断。每次比较是一条记录（`ComparisonState`），开始时和每一路有了结果时存进工作台库，结束的从库里读、进行中的取内存里的；会话被删时一并取消、删除。应用在比较进行中退出，下次读到的是「已取消」，请求由 `recover_dead_owners` 标为待核对。

**数据。** 工作台库升到 V7：新表 `comparisons`（`comparison_id`、`session_id`、`question_seq`、`created_at`、`body` 为整份记录的 JSON）与 `model_requests.comparison_id`（加列加索引，一次比较的各路请求据此对上账）。升级已有的库前留 `state.sqlite3.v6.bak`，之后 0.11 及更早的版本打开这个库会提示先升级软件。

**限制。** 候选没有工具、不带项目记忆和项目说明；会话的 token 预算不适用（金额上限适用）；思考强度沿用会话现在的，不能单独选；确认是逐个目标的，连本机到本机也要确认一次；取消后已发出的请求只能保留待核对，不能事后算作免费；结果页的检查只是对文字的确定性核对，不是质量评分；比较记录只有界面入口，命令行 `djg` 没有；长工具结果拍平时会在中间插一句本地化的省略说明，所以候选看到的和原会话里的工具输出不是逐字相同。

### 4.24 独立工作目录（Git Worktree）

入口有四处：输入框工具栏上的「独立目录」开关（`worktree_dialog.rs` 的 `chip`；只有没选会话、设置里开着、当前项目文件夹在有提交的 Git 仓库里才出现，打开后输入框上方出现提示条，写明要建的分支和原工作目录里没提交的修改有多少不会带过去）；侧栏会话行上的分支标记与会话右键菜单、项目标题菜单里的「独立工作目录…」；管理窗口（`worktree_dialog.rs` 的 `WorktreeManager`：状态、变化的文件、对比基线、合入、清理）；设置 → Agent 里的「独立工作目录」开关（`[worktree] enabled`，默认开；关掉只是不再提供新建入口，已有的目录、分支和管理窗口都不动，也不会删任何东西）。

**是什么。** 让一个新会话在自己的目录和分支里干活，不碰原工作区。`djg-plugins::worktree` 用 Git 自己的工作树：`git worktree add -b djg/<时间>-<后缀> <数据目录>/worktrees/<仓库名>-<仓库编号>/<时间>-<后缀> <基线提交>`。**默认从已提交的基线（创建那一刻原工作目录的 HEAD）开始**：原工作目录里没提交的修改和没跟踪的新文件不会带过去，建之前就写在提示条上，建好后在界面上再提示一次数量。独立目录只隔离文件修改，Git 对象库、引用和一部分配置仍和原仓库共用（Git 工作树本来就这样设计），所以它不是安全边界。

**创建。** 只在新对话发第一条消息时建（`Model::send_in_new_worktree`），在后台线程里跑，期间输入框上方显示「正在准备」，不能再发；会话开不出来（比如项目选定的模型用不了）就不白建目录。`worktree::create` 先预检（`inspect`）：是不是有工作目录的仓库（裸仓库、非仓库直接拒绝）、有没有提交可以当基线、没提交的改动数、磁盘剩余空间够不够检出这棵树（按已跟踪文件体积估算，加两成再留余量；只在类 Unix 系统上查）、仓库里已有哪些工作树；拿到同一个仓库的锁（进程内按公共目录串行，别的进程里的 git 靠 git 自己的锁文件）之后才查、才建，所以等锁期间别人提交了新的基线也不会用旧的。建目录时**不运行仓库里的 git 钩子**（只对这一次调用把 `core.hooksPath` 指到一个空目录），因为钩子可能是别人放进仓库的。建好后再核对：工作树的管理目录确实在公共目录的 `worktrees/` 下、新目录里的提交就是基线；然后在管理目录里写一个随机的**所有权标记**（`djg-owner`，不在工作目录里，不会被提交），把 `repo_id`、`base_oid`、`branch`、`path`、`run_id`、`owner_marker` 等登记进工作台库，并把新目录登记成原项目的别名，项目身份、记忆、偏好都归回原项目。中途任何一步失败都撤销自己建出来的东西（目录、管理目录、还停在基线上的分支）；失败时输入框里的文字原样放回，原因写在提示条上，开关保持打开，排除问题后可以直接再发。

**会话绑定。** 会话的工作文件夹就是这个独立目录（项目在仓库子目录里时是同一个子目录，基线里没有就从仓库根开始），文件工具、`bash`、终端、编辑器都落在它里面，两个任务改同一个路径互不覆盖；会话第一次运行开始时记下 `run_id`。侧栏仍把它归在原项目下（`Model::group_of`），行上有分支小图标，悬停写明分支与状态（已合入、已清理）；在这个会话里点「新对话」回到原项目，不会接着在独立目录里开。

**沙箱与权限。** 命令沙箱照常「只写工作区」，工作区就是独立目录。目录里的 `.git` 是一个指向公共目录下管理目录的文件，git 要写的地方由 `worktree::sandbox_grants` 算出来：额外放开管理目录、公共目录的 `objects/`、`refs/`、`logs/`（`SandboxPolicy.extra_writable`），同时把公共目录的 `hooks/`、`config`、管理目录的 `config.worktree` 和目录里的 `.git` 文件列为只读保护（`extra_protected`，优先于放开）。放开只在四项都对得上时才给：状态库里有登记、所有权标记一致、`.git` 文件指回登记的管理目录、管理目录里的 `gitdir` 回链也指回这个目录；在目录里随手放一个指向别处的 `.git` 文件换不到任何写权限，主工作区的写权限也一点没有放宽。放开的对象库和引用是原仓库共用的，命令能写它们，所以这只隔离文件，**不隔离仓库**；已经被 `git pack-refs` 打包的引用在沙箱里删不掉（改 `packed-refs` 要建锁文件，没有放开）。Windows 与 Linux 没有命令沙箱，提示条上明说了：独立目录只隔离工作目录，命令碰不碰别的地方靠权限审批。

**对比、合入、清理（管理窗口）。** 每个没清理的目录一张卡片：路径、分支、基线、新提交数、没提交与没跟踪的文件数、分支是否已经合入、原工作目录现在的状态，以及相对基线改了哪些文件（已提交、暂存、没暂存的都算，再加没跟踪的新文件，最多列 500 个）。

- **对比基线**：在右侧栏开一个 Diff 标签，比较「独立目录现在的样子」和基线提交（`DiffWhat::Baseline`，`git::diff_since`），已提交、没提交、没跟踪的内容都在里面。
- **合入**：用户确认后，在**原工作目录**里对创建时所在的分支做 `git merge --no-ff`。先逐条检查（`merge_blockers`）：目录和所有权标记对得上、分支还在、独立目录里没有没提交的改动和没解决的冲突、分支上确实有新提交、原工作目录还停在创建时的分支上且没有未提交的改动、没有合并 / 变基 / 拣选做到一半；有一条不满足就什么都不做，原因逐条列出。合并出现冲突就 `git merge --abort`、原样停下，并列出冲突的文件；没有分支可合（创建时是游离 HEAD）也拒绝。成功后记录标为已合入。**不推送、不删分支、不清理目录**。
- **清理**：用户确认后用 `git worktree remove`（**不加 `--force`**）删目录，分支保留，记录标为已清理。先逐条检查（`removal_blockers`）：所有权对不上、git 不再认它是工作树、被 `git worktree lock` 锁住、有没提交的改动、有没跟踪的文件、有被忽略的文件（构建产物之类，不替用户删）、有没解决的冲突、有终端停在里面、有正在运行的对话；任何一条成立就什么都不删，原因逐条列出；路径必须在 `<数据目录>/worktrees/` 之下，符号链接指到别处的不算。目录已经被用户自己删掉时，只把记录标成已清理。清理之后分支还在，可以接着用；已清理的目录列在窗口底部，里面的旧会话仍能打开看。
- 整个过程**不自动 stash、不强制移除、不推送、不删分支**。应用退出后记录和目录都还在，重新打开管理窗口、侧栏里的会话都能找回。

**数据。** 工作台库升到 V8：新表 `worktrees`（`worktree_id`、`project_id`、`repo_id`、`repo_root`、`common_dir`、`admin_dir`、`base_oid`、`base_branch`、`branch`、`path`（唯一）、`subdir`、`session_id`、`run_id`、`owner_marker`、`state`（`active` / `merged` / `removed`）、`merged_oid`、`created_at`、`updated_at`、`origin_dir`）。升级已有的库前留 `state.sqlite3.v7.bak`，之后 0.11 及更早的版本打开这个库会提示先升级软件。配置只加 `[worktree] enabled`。

**限制。** 隔离的是工作目录里的文件，不是仓库本身：对象库、引用与原仓库共用，macOS 沙箱里的命令可以写它们；Windows 暂无命令沙箱，Linux 需要可用的 Bubblewrap；剩余空间只在类 Unix 系统上查；被忽略的文件（构建产物）会一直拦着一键清理，删不删要用户自己决定；没跟踪的文件不拦合入（它们本来就不会被合入）；不初始化子模块；只有新对话能放进独立目录，已有会话不能中途换进去；准备期间切去了别的对话，建好后新会话仍会在当前窗口里打开，原来那个对话还在侧栏里；命令行 `djg` 没有入口。

### 4.25 MCP 外部工具服务

**是什么。** MCP（Model Context Protocol）让大结果接入别人写的工具服务：一个本机程序（stdio），或一个远端地址（Streamable HTTP）。引擎（`djg-core`）只认识 `ToolKind::Mcp` 和 `ToolSource`（随会话变化的工具来源：这些工具不进全局工具表，只有来源认可的会话才看得到）；协议、进程和连接都在 `djg-plugins::mcp`，由 `McpHost` 管一批服务，设置页的「MCP」页（`settings/mcp.rs`，编辑弹窗是 `settings/mcp_form.rs`）管理它们。服务的工具对模型叫 `mcp__<服务ID>__<工具名>`：总长不超过 64 个字符，模型接口不认的字符换成 `_`，被改过或截短的名字末尾加原名的摘要，不同的原名不会撞名；说明前面标出它来自哪个外部服务，说明本身是服务写的，不当作大结果自己的话。

**延迟加载与客户端搜索。** 当单个会话可见的 MCP 工具总数超过 `mcp.defer_threshold`（默认 `24`，设为 `0` 强制全部直出）或所有工具 Schema 序列化体积超过 32 KiB 时，`McpHost::tools_for` 自动折叠为两个固定 Schema 的代理工具：`mcp_tool_search`（客户端本地 BM25 + 正则/命名空间检索，免审批）与 `mcp_call`（按别名转发调用，权限、审批、工具说明哈希绑定与预算校验与直调完全一致）。底层服务增减工具时 `LlmRequest.tools` 保持不变，不击穿前缀缓存。

**协议。** 先按新版（`2026-07-28`，无状态：`server/discover` 发现，每个请求自带协议版本和客户端信息，工具清单按服务给的缓存时间重新取，没给就 5 分钟）连，服务不认就退回旧版握手（`initialize`，依次协商 `2025-11-25`、`2025-06-18`、`2025-03-26`、`2024-11-05`）。传输是 stdio（每行一条 JSON）和 Streamable HTTP（POST，响应是 JSON 或 SSE；不跟随重定向；旧版的会话 ID 随请求带上，服务丢了会话，下次调用自动重连）。工具清单分页取（最多 20 页、500 个），单个工具的定义不合规（参数说明超过 64 KiB 等）只丢这一个、原因列在设置页，说明只取前 4000 个字符；单条消息超过 16 MiB 丢弃。工具结果里的文字原样给模型（太长按 4.3 的通用规则截断、全文存附件）；图片最多 4 张、每张不超过 8 MiB，只认 PNG、JPEG、GIF、WebP；音频和二进制资源不带，在文字里说明。

**本机程序。** 命令和参数分开存，不经过 shell；程序在 `<数据目录>/mcp/<服务ID>/` 里运行，自己一个进程组（Windows 用 `taskkill /T` 收整棵进程树）。环境是和命令沙箱一样的最小白名单，再加三类：配置里明文写的变量、按名字从大结果自己的环境里带入的变量（`LD_PRELOAD`、`DYLD_INSERT_LIBRARIES` 这类会改变程序加载方式的不允许）、从凭据库取值的密钥变量。停止时先关它的标准输入请它自己退出，不退就 SIGTERM、再不退就 SIGKILL（整个进程组），每步宽限 1.5 秒；它最后输出的 40 行留着，设置页和错误提示里能看到。**它不在命令沙箱里**：以用户的身份读写文件、使用网络，和用户自己在终端里运行一样，所以下面的确认才是这道门。

**确认、凭据与开放范围。**
- 总开关（`[mcp] enabled`）默认关；关着不启动任何服务、不给模型任何 MCP 工具，已经在运行的会被停掉，服务的配置原样保留。
- 一个服务要运行，必须同时满足：总开关开着、服务自己开着、用户**确认**过当前这一版、至少对一个项目开放、配置本身合法。确认记下的是「会运行什么、连到哪里」的 SHA-256 指纹（`confirmed_fingerprint`，内容是连接方式、程序、参数、明文环境变量、按名带入的变量、密钥变量名、地址、令牌的键）；和现在的指纹对不上就不启动。不管改动来自设置页、手改 `config/security.toml`（旧版 `config.toml`）还是 Agent 或别的程序，只要动了这些就得重新确认；名字、开放的项目、工具规则、超时、调用上限不在指纹里，改了不用再确认。确认弹窗写明要运行的完整命令（或要连接的地址，只显示协议、主机和端口）、环境变量名、开放给哪些项目，以及「不在命令沙箱里」的警告；点确认的瞬间再核对一次指纹，期间被改过就让用户重新看。
- 令牌和密钥环境变量的值只存在凭据库（`credentials.json`，键 `mcp:<服务ID>` 与 `mcp:<服务ID>:env:<变量名>`），不进 `config.toml`、不再显示、不进日志；令牌的键只能是自己服务的，配置校验拒绝指向别的密钥（防止手改配置让服务拿到模型服务的 API Key）；移除服务时一并清掉。
- 开放按项目（项目 ID，4.11）：只有在这些项目里工作的**主对话**能看到工具；子任务、定时任务、规划模式、只读角色里看不到，调用也会被拒绝。一个项目都没选，服务就不运行。
- 每个服务单次调用有超时（默认 120 秒，5～3600），每个根会话（子任务共用）对它的调用有上限（默认 200 次，只在内存里计数）。运行记录里，用过 MCP 工具的一次运行算「有副作用」（`RunDigest.wrote`），不会被判成可证明只读：服务自己写的「只读」说明不能当证据。
- 审批见 4.4：每次调用都问，「始终允许」绑定工具说明的摘要，「禁止」只认名字。

**连接与恢复。** 惰性重连：连不上或断开之后，下次有会话要用它才再试，间隔 15 秒起每次翻倍、最长 10 分钟，不会一直重试。断开的服务仍然列出上一次的工具（调用时自动重连，连不上才明确报错），模型在对话里用过的工具不会凭空消失，提示词缓存也不会跟着失效。应用退出时（窗口退出和命令行的各条退出路径）停掉所有本机程序。

**设置页。** 顶上是「启用 MCP」总开关和「添加服务…」；每个服务一张卡片：状态（配置有误 / 已停用 / 待确认 / 没有开放的项目 / 总开关已关 / 连接中 / 运行中 / 连接失败 / 已停止）、服务自报的名字、版本、协议和进程号、开放的项目、问题原因和程序最后的输出；点开「工具与规则」能看每个工具的说明、服务声明的只读 / 破坏性提示，以及「每次询问 / 始终允许 / 禁止」的下拉（允许的说明变了会标出「说明变了，需要重新允许」）；还有确认并启用、重新连接、刷新清单、编辑、移除（会停掉服务并删掉它的令牌和密钥）。编辑弹窗只改它自己负责的字段：保存时重新读当前配置，启用状态、工具规则和确认指纹以当时的为准，凭据先写、配置后写、不再要的凭据最后删；已保存的令牌和密钥留空表示不改。命令行 `djg` 共用同一份配置和引擎，没有管理入口。

**数据。** 不动工作台库和会话格式。`config.toml` 只加 `[mcp]`（`enabled`；`[[mcp.servers]]` 里 `server_id`、`name`、`transport`、`enabled`、`command`、`args`、`env`、`env_passthrough`、`secret_env`、`url`、`credential_ref`、`project_allowlist`、`timeout_secs`、`call_budget`、`confirmed_fingerprint` 与 `[[mcp.servers.tool_rules]]` 的 `tool`、`mode`、`digest`）；凭据库加 `mcp:` 开头的键；数据目录加 `mcp/<服务ID>/`（本机程序的工作目录，起初是空的）。

**限制。** 不支持需要在网页里登录授权的服务（OAuth）、旧版的 HTTP+SSE 传输、新版的 `subscriptions/listen` 推送（清单靠到期重取）、服务反过来向大结果提问（采样、征询、根目录、`input_required` 的多轮请求）和异步任务型的结果，遇到这些明确报错、这次请求不算完成。本机程序不在命令沙箱里运行；服务返回的内容是不可信输入，可能夹带想指挥模型的话，模型据此发起的动作仍然走权限管线。MCP 工具不受项目上下文排除规则（4.18）约束，因为大结果不知道某个工具会碰哪些文件。工具清单只在内存里，每次启动重新取；调用次数上限随应用重启清零。`config/` 配置目录（旧版为 `config.toml`）不在命令沙箱的受保护路径里：Agent 改它要走普通的文件编辑审批，指纹确认挡得住「悄悄换命令」，但挡不住对已经确认的服务「悄悄放宽开放范围」，这靠审批把关。

### 4.26 账号与配置同步

**定位。** 账号完全可选：不登录可以完整使用全部本地功能，应用也不含统计上报。登录只用于在用户自己的多台设备间同步白名单内的配置与文本资产。`SyncService` 在 `boot_at` 只组装不启动，桌面端 `main.rs` 调用 `core.sync.start()`（CLI 手动 `djg sync now` 不需要 `start()`），因此单元测试与 `djg` 普通命令不会偷偷后台联网。默认服务地址 `https://account.dajieguo.dev`，桌面端可在「设置 → 账号与同步」中配置自托管地址（持久化在 `sync/state.json`），开发/测试或 CLI 也可用环境变量 `DAJIEGUO_ACCOUNT_URL` 覆盖并指向本地服务（如 `http://127.0.0.1:18791`）；非 `127.0.0.1`/`localhost`/`::1` 回环地址强制要求 HTTPS，防止代理或误配把 Bearer token 发到明文远程 HTTP。

**客户端模块与数据边界。** 代码在 `crates/djg-plugins/src/sync/`：

| 文件 | 内容 |
| --- | --- |
| `scope.rs` | 配置同步白名单（提取 `extract_config` 与写回 `apply_config_item`）与类别开关 `SyncCategories`（`models`、`agent`、`files`、`secrets`，默认 `secrets=false`） |
| `merge.rs` | 线格式 `WireItem { key, rev, deleted, value }`、三路判定 `decide`、与服务端一致的 `valid_item_key`（`[A-Za-z0-9][A-Za-z0-9_.:#@-]{0,199}`，支持凭据里的 `@header:` 与 `#多Key` 后缀）与单值 ≤ 256 KiB 检查 |
| `state.rs` | `<数据目录>/sync/state.json`（0600 私有原子写：`account_id`、`device_id`、`cursor`、`cloud_epoch`、待重试远端项 `deferred`、`paired`、类别开关、`shadow`/`secret_shadow`、时间与提示）；不进 `Config`，`account_id` 变化清空游标/基准/延迟项；损坏备份到 0600 `state.json.corrupt.bak` 再重建 |
| `assets.rs` | 非 `Config` 资产：`global_preferences`（`preferences:global`）、全局 `AGENTS.md`、自建模板（`template:<id>`，读取前 `TemplateStore::reload()`，比较时 `revision` 归 0）、`effective_hub_dir`（尊重 `skills.hub_dir`）下自建技能文本目录。含二进制/非 UTF-8/符号链接/非 `.DS_Store` 隐藏文件、超限或非法路径的技能整目录列入 `unsyncable` 不同步（绝不按“半个技能”上传、也不当本地删除推墓碑、不被远端覆盖）。写技能走同盘 staging 全量写入 → 旧目录移备份 → 原子切入，失败回滚；`AGENTS.md` 与技能覆盖/删除前备份失败一律拒绝写入，备份目录精确保留最近 20 组；应用成功触发 `skills.invalidate()` |
| `auth.rs` | `AccountAuth`：系统浏览器 PKCE S256 回环登录（绑 `127.0.0.1:0`、校验 `state`、匹配 state 的拒绝回调立即报错、5 分钟超时）与 8 位手动码登录。换到 token 后**先用新 access token 拉 `/api/me` 验证用户，再持有 `pass_lock` + `op.lock` + `auth.lock` 提交 token 与绑定状态**；跨进程刷新用 `sync/auth.lock` 串行并在锁内 `credentials.refresh_now()`，缓存 access token 绑定对应 refresh token。仅刷新明确收到 400/401 `invalid_grant`/`invalid_token` 且本地 rt 仍是本次使用的那枚才删本地 rt；网络/5xx 不删。登录请求带稳定本机 `device_id`；HTTP 响应按上限流式读取不截断 JSON；refresh token 删除用 `set_force`/`remove_force` 避免自身并发误判冲突 |
| `crypto.rs` | 随机字节用 `OsRng` OS CSPRNG，KEK/口令与解包 DEK 用 `zeroize::Zeroizing` 及时清零；Argon2id（m=64 MiB、t=3、p=1，`spawn_blocking`）派生 KEK；DEK 包裹 AAD 绑定 `djg-dek-wrap-v2:<user_id>`，单条密钥 XChaCha20-Poly1305 密文 AAD 绑定 `user_id:item_key` |
| `service.rs` | `SyncService`：三路合并、乐观并发冲突重试、首次配对、E2EE 凭据同步、后台循环、跨进程锁、状态 `tokio::sync::watch` 推送 |

- **凭据内部键**：`refresh_token` 存 `credentials.json` 的 `account:refresh_token`，解锁后的本机 DEK 存 `account:dek`（均 0600 且受沙箱 `sensitive_paths` 保护）。同步枚举凭据时严格排除所有 `account:` 前缀键，绝不把本账号自己的令牌或 DEK 推上云端。登出只删这两个内部键并清登录缓存，`credentials.json` 里的 API Key 和 `config/` 本地配置全部保留。
- **沙箱保护**：`sync/`、`network/`、`audit/`、`browser/`、`mcp/` 目录以及 `config.toml`、`config.lock` 均加入 `sandbox.rs` 的 `sensitive_paths`（沙箱内命令不能读写）；其中 `network/`、`browser/` 还加入 `credential_path` 强制禁止工具直接读写。

**同步范围（永不越界）。** `models` 类别同步 `defaults.model`（把 `provider`、`model`、`reasoning_effort` 打成一个对象，避免半新半旧组合，且本地未设置模型时不输出条目）、`defaults.tool_mode`、`routing`、`plan`、`routing_group:<id>`、`profile:<id>`、`provider:<id>`（提取与写回两侧都用 `is_sensitive_header` 清洗 `headers` 和 `model_headers` 中的敏感请求头值）。`agent` 类别同步 `agent.instructions`、`agent.behavior`（运行与压缩参数子集）、`agent.send_mode`、`agent.role:<id>`（自建非内置角色，写回用 `check_custom_roles` 校验且上限 20）、`privacy`、`skills.disabled` 与 `preferences:global`。`files` 类别如上表资产。写回远端值只按条目 key 改白名单字段，绝不把远端 JSON 当成整段 `Defaults`/`Config` 反序列化覆盖本地，因此 `permission_mode`、`sandbox_mode`、`permissions`（`config/security.toml` 整片）、`sandbox`、`mcp`、`computer`、`ui.window`、本机路径、`project_compaction` 和 `memory.projects` 都永远不可能被远端改动。未知 `item_key` 跳过。路由须过 `RoutingConfig::check()` 为空。

**合并、冲突与游标。**

- 服务端每用户一个 Durable Object（SQLite 存储），表 `sync_items(key, rev, deleted, value, updated_at, device_id)`，元数据 `next_seq` 单调递增、`epoch` 代际、`reset_seq` 最近一次重置的序号。每次接受一条写入把 `next_seq` 加一并作为该行 `rev`。删除写墓碑（`deleted=1`、`value=NULL`）。`DELETE /sync/v1` 在 `transactionSync` 里 `next_seq += 1`、`epoch += 1`、`reset_seq = next_seq` 并清空 `sync_items`，同时删除 D1 `user_keys` 密钥包；其他设备长轮询被唤醒拉到新 `epoch` 后进入新代际重置分支：游标对齐 `reset_seq`、清空本地影子/延迟项、`paired=false`、`secrets=false` 并删本机缓存 DEK（不删本机 API Key 与配置），暂停自动同步直到用户重新选择配对，因此云端删除不会被其他在线设备立刻重传填满。
- `pull?cursor=N&limit=...` 返回 `rev > N` 按 `rev` 升序条目（客户端用 `limit=100`、单次 pass 最多 100 页，超上限未拉完则整轮报错且不推进游标），另带 `epoch`/`reset_seq`。`next_cursor` 为本页最后一条 `rev`（页空不变），`has_more=true` 时必须严格前进否则客户端中止本轮。游标只根据 `pull` 推进，绝不拿 `push` 的 `max_seq` 跳拉。
- `push` 接收 `{ device_id, items: [{ key, base_rev, deleted, value }] }`（服务端单批 ≤ 200 条、单值 JSON ≤ 256 KiB、条目 JSON 总字节 ≤ 4 MiB、同批重复 key 直接 400 拒绝，Worker 按 UTF-8 字节限制原始正文 ≤ 5 MiB）。客户端按**条数 ≤ 200 且序列化正文 ≤ 3.8 MiB 双重切批**，推送前本地剔除超 256 KiB/非法 key 项并归入 `unsyncable`（保留本地值，不毒化同批其他项）。DO 在 `transactionSync` 内仅当 `base_rev == 当前 rev` 时写入，否则回 `conflicts`。客户端只处理**本次推送发送过的 key** 的冲突回执（防异常回执污染无关本地项），最多重试 3 轮；`rev == 0` 的冲突墓碑代表服务端已无此行（非已存在的墓碑行），直接把本地值以 `base_rev=0` 重推，绝不误删本地值。
- 所有已拉取但暂未成功处理的远端项（本地校验拒绝、写盘失败、技能本机不可同步，以及密钥解密失败/写回冲突）都持久化到 `state.deferred`：下一轮与增量拉取结果合并重试，因此即使 `cursor` 已前进也绝不永久漏项；本地因超限等原因列为 `unsyncable` 的键既不推删除墓碑也不被远端覆盖，恢复合法尺寸后自动从 `deferred` 收敛。普通 `TakeRemote` 成功后影子记本地实际提取值，未成功项由 `deferred` 驱动重试而不是静默丢弃。
- 本地改动捕获靠后台循环每 1 秒对比 `ConfigStore::revision()`，变化后等 3 秒防抖再推（设置页、手改分片文件、`djg` CLI 写入全覆盖）。后台自动 pass 用 `pass_lock.try_lock()`（已有 pass 在跑就直接跳过，不排队积压），手动 `sync_now`/`pair` 用排他锁等待；跨进程再拿 `sync/op.lock` 文件锁串行 `state.json` 读写，所有写状态方法（`set_categories`、`complete_login`、`logout`、`enable_secret_sync`、`delete_cloud_data`）也都在 `pass_lock` + `op.lock` 下基于磁盘最新 `state.json` 修改，避免并发 pass 覆盖类别开关。
- **多进程单实例后台循环**：`sync/daemon.lock` 在整个后台循环生命周期持有（进程退出释放）。只有拿到该锁的进程才启动事件长轮询 `/sync/v1/events?since_seq=N`（DO 内最长 25 秒，有新 `seq` 立即唤醒）与自动防抖/每 60 秒周期同步；其他进程只提供手动 `sync_now`。事件监听顺序执行「长轮询 → 若 `seq > cursor` 同步一次 → 失败等 8 秒再下一次」，不会无间隔空转打服务端。`network.disable_background_requests` 开启时暂停自动同步、暂停长轮询，但手动「立即同步」仍允许；同步请求走 `Http`（`network.proxy` 代理、禁重定向）且不写入 `netlog` 正文。

**首次配对。** 新绑定账号默认 `paired=false`，后台自动同步等待用户选择。配对三选项（`PairChoice`）都不破坏权限/路径/独有项，且「本机出厂默认值」不算本机自定义：① `MergeLocalWins`（本机自定义项保留，云端独有补齐本机，本机独有推上云端）；② `MergeCloudWins`（同名冲突用云端，本机独有推上云端）；③ `PushLocalCustomized`（本机非默认的自定义项强制覆盖云端同名项，其余照常合并，不删除任何端条目）。显式点「立即同步」时若尚未配对，按 `MergeLocalWins` 完成首次合并。

**认证与登录接口（`account/` Worker）。** 独立于静态官网 Worker `dajieguo-site` 部署在 `account.dajieguo.dev`，目录 `account/`（`wrangler.toml`、`migrations/0001_init.sql`、`src/{index,auth_flow,do,sync_core,util}.ts`、`test/`）。

- 登录方式与可用性：公开 `GET /auth/config` 返回 `{email_login, github_login}`；未配 `RESEND_API_KEY` 且非 `DEV_AUTH_ENABLED=1` 时邮箱登录接口返回 503、登录网页直接隐藏邮箱表单（绝不显示「验证码已发送」却发不出邮件）。邮箱 6 位验证码 30 秒原子抢占重发间隔（并发双发只有一个成功）、10 分钟有效、错误尝试用条件 `UPDATE` 递增、验证成功用 `DELETE ... WHERE code_hash=? AND attempts<5 AND expires_at>? RETURNING` 原子消费，并发重复提交只有一个会话产生；发信失败且非 dev 删除刚写入的验证码以便立即重试。D1 `rate_limits` 表对发码、验证、手动码兑换、token、授权页等按 IP/用户做固定窗口限流，定时机会性清理过期行。
- GitHub OAuth：必须配 `GITHUB_CLIENT_ID`/`GITHUB_CLIENT_SECRET`；`/auth/github/start` 校验 `req_id`（若提供），在 `oauth_states` 存随机浏览器 nonce 的 SHA-256 并种下 Path=`/auth/github` 的 HttpOnly `SameSite=Lax` Cookie `djg_gh_nonce`；`/callback` 先核对 Cookie nonce 与 state 哈希并用 `DELETE ... RETURNING` 原子消费 state，再请求 GitHub，防攻击者用自己 GitHub 授权链接给受害者浏览器种攻击者账号 Cookie 的登录 CSRF。邮箱**只取 `/user/emails` 中 `verified=true` 的邮箱**（绝不盲信 `/user` 公开 email 合并已有账号）；`users.lower(email)` 有部分唯一索引，`findOrCreateUser` 处理并发唯一约束竞争并复用 `ON CONFLICT DO NOTHING` 绑定 identity。
- 网页会话是 `djg_web` HttpOnly Cookie（HTTPS 下带 `Secure`、`SameSite=Lax`、30 天，存 D1 `web_sessions` 哈希，仅 `account.dajieguo.dev` 主机，`dajieguo.dev` 无 Cookie）；HTML 响应 CSP 含 `default-src 'none'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'`，并有 `X-Frame-Options: DENY` 与 `Referrer-Policy: no-referrer`。网页写接口（`/oauth/continue`、`/auth/email/*`、`/auth/code/mint`、网页 Cookie 登出）统一校验 `sameOriginAllowed`（`Sec-Fetch-Site` 与 `Origin`）加基于 `SESSION_SECRET` 与网页会话派生的 CSRF Token：`/oauth/continue` GET 只渲染确认授权页，POST 校验 CSRF 后才签发授权码；`GET /auth/code` 只展示生成确认页（`?format=json` 返回 `{csrf}` 供脚本配合），签发走 `POST /auth/code/mint`（网页退出表单也带 CSRF）。`POST /auth/logout` 支持按 refresh token（当前 rt 或仍在 60 秒宽限内的 prev rt，过期 prev rt 不再永久可吊销会话）、Bearer access token 或带 CSRF 的网页 Cookie 吊销对应会话并清除 Cookie；仅靠 Cookie 登出缺 CSRF 返回 403。
- 回环 `redirect_uri` 仅允许无 userinfo/fragment 的 `http://127.0.0.1|localhost:端口/callback`，回调 URL 用 `URL.searchParams` 拼接避免重复 `?`。`/oauth/token` 严格校验非空 `client_id` 与授权码记录完全一致（空 `client_id` 不绕过）、PKCE verifier 43–128 合法字符；授权码先原子消费再验 PKCE（防同一 code 被试错）。手动 8 位授权码用 `UPDATE ... WHERE used_at IS NULL AND expires_at>? RETURNING user_id` 单语句原子兑换（并发只有 1 个成功），失败 250ms 延迟且全局限流。
- `refresh_token` 轮换用 SQL 条件更新 CAS（`WHERE id=? AND refresh_hash=? AND revoked_at IS NULL`）：并发 N 个请求拿同一旧 rt 只有 1 个真正换出新 rt，其余落入 60 秒宽限分支用 AES-GCM 解 `refresh_enc` 返回**同一个当前新 rt**（不二次轮换），所以多进程并发刷新全部收敛到同一对令牌；客户端另有 `sync/auth.lock` 串行本机刷新。JWT（生产 `SESSION_SECRET` ≥32 字符，dev 缺省仅 `DEV_AUTH_ENABLED=1` 兜底）无状态验签后仍查 D1 `sessions` 且核对 `did` 一致。`/api/devices` 只列未吊销未过期会话并按客户端稳定 `device_id` 聚合去重，`POST /api/devices/revoke` 一次吊销该物理设备全部会话（前端对本机当前会话下线直接走完整 `logout` 清本地 token）。
- 过期/一次性记录清理与 `SESSION_SECRET` 最小长度见 `auth_flow.ts`；`sync/v1` 的 cursor/limit/timeout 参数做整数边界校验，非法值返回 400。

**端到端加密密钥同步。** 开启前核对当前 token `sub` 与 `state.account_id` 一致，Argon2id 派生/解包完成后在 `pass_lock` + `op.lock` 内再次核对账号未切换才写 DEK。`PUT /sync/v1/keys` **不再支持 `replace=true` 绕过原口令覆盖**：一律 `INSERT OR IGNORE`，已有包返回 409（换口令须先显式 `DELETE /sync/v1` 清空云端同步数据）。DEK 存本机 `credentials.json` 的 `account:dek`；口令不落盘不传服务端。每个密钥值加密为 `{"enc":"xchacha20-v1","data":base64(nonce||ct)}`，`item_key` 为 `secret:cred:<凭据键>`（支持 `@`/`#`，排除 `account:` 前缀与非法字符），走与普通配置相同的 `pull`/`push`/`base_rev` 通道。`sync_secrets` 开始前确认 `credentials.json` 状态为 `Ready`（不可读直接暂停密钥同步防把读空误判成用户删除），逐条解密失败不中断其他密钥、未应用项写进 `state.deferred` 下轮重试；密钥冲突同样只接受本次发送过的 key 回执，密文超单值上限跳过不毒化整批。

**部署与本地联调。**

- 生产首次部署 `account/`：
  1. `npx wrangler d1 create dajieguo-account`，把返回的真实 `database_id` 填进 `account/wrangler.toml`（仓库里目前是本地占位全零 UUID）。
  2. `npx wrangler d1 migrations apply dajieguo-account --remote`（在 `account/` 目录执行）。
  3. 配置 secrets：`npx wrangler secret put SESSION_SECRET`（≥32 字符强随机串，必配；没有或太短拒绝签发/校验 token）。按需配置 `RESEND_API_KEY`（不配则邮箱登录入口关闭；生产若要邮箱验证码登录**必须**配）与 GitHub OAuth 的 `GITHUB_CLIENT_ID`/`GITHUB_CLIENT_SECRET`。GitHub OAuth App 回调地址配 `https://account.dajieguo.dev/auth/github/callback`。
  4. 核对 `DEV_AUTH_ENABLED` 为 `"0"`（本地测试专用开关，**生产开启会把邮箱验证码回显在响应里，严禁上线开启**）。`wrangler.toml` 已设 `workers_dev = false`（关闭 workers.dev 公网入口）并配置 `[[routes]]` 自定义域 `account.dajieguo.dev`（`custom_domain = true`），直接运行 `npx wrangler deploy`（或 `pnpm --dir account deploy` 强制 DEV_AUTH_ENABLED:0）即绑定该域，需 `dajieguo.dev` zone 在同一 Cloudflare 账号下。
- 本地测试（无需任何云端账号/凭据，本机 D1 + DO 跑在 workerd 里；需 Node ≥22.6）。快捷方式：`pnpm --dir account install` 后，先按下面命令用 `--persist-to` 迁移好独立本地 D1，再运行 `pnpm --dir account dev`（脚本已带 `--local --ip 127.0.0.1 --var DEV_AUTH_ENABLED:1`，但默认 persist 目录若曾跑过旧结构迁移需先清掉或用下方显式 `--persist-to` 命令）。`pnpm --dir account deploy` 强制带 `--var DEV_AUTH_ENABLED:0`。手动命令：
  ```bash
  cd account
  rm -rf /tmp/djg-account-local-test
  npx wrangler d1 migrations apply dajieguo-account --local --persist-to /tmp/djg-account-local-test
  npx wrangler dev --local --ip 127.0.0.1 --port 18791 --persist-to /tmp/djg-account-local-test --var "DEV_AUTH_ENABLED:1" --var "SESSION_SECRET:local-e2e-secret-0123456789abcdef" --var "GITHUB_CLIENT_ID:test-client" --var "GITHUB_CLIENT_SECRET:test-secret"
  # 另开终端：
  node --experimental-strip-types --no-warnings --test account/test/sync_core.test.ts
  BASE_URL=http://127.0.0.1:18791 node account/test/e2e.mjs
  DAJIEGUO_ACCOUNT_URL=http://127.0.0.1:18791 cargo test -p djg-plugins --test sync_live -- --nocapture
  ```
  回归测试覆盖：纯合并三路规则与角色墓碑不复活、缺失行 `rev=0` 冲突重推本地不误删、拒绝写入项不反向污染云端、敏感头/权限沙箱路径不泄漏且伪造报文改不动权限、推送切批同时满足 200 条与 4 MiB；服务端 PKCE 错 verifier/缺 `client_id` 拒绝、授权码/邮箱码/手动码并发一次性、6 路并发 refresh CAS 收敛同一新 rt、GitHub state 缺发起浏览器 Cookie 拒绝、设备 ID 聚合与整设备吊销、Cookie 登出立即失效、密钥包 `replace:true` 也返回 409、长轮询秒级唤醒、跨账号隔离、`reset` 代际/`reset_seq` 边界；Rust `sync_live` 用真实两个独立 Home 的后台 `start()` 验证防抖推送 + 长轮询自动到达、禁止后台联网暂停自动同步但手动同步可用、`@`/`#` 凭据键 E2EE 同步、`state.json` 不含密钥明文、单条坏密文不阻塞合法密钥且进 `deferred` 并在墓碑后清理、跨账号 refresh token 拒同步防串号、删云端数据代际传播到另一设备（保留本地配置/密钥且待重新配对、不自动重传云端）。

### 4.27 多目录工作区

**入口与身份。** 左侧栏在「项目」上方设有专属「工作区」区块（可折叠，列出全部已启用的独立工作区（含空工作区）以及仍有活跃会话的已归档独立工作区，附切换下拉菜单、「管理工作区」与「＋新建工作区」入口）。可在没有项目目录时先创建空工作区，点击空工作区即可进入会话，右键支持新建对话、工作区设置、直接编辑 `workspace.md`、项目记忆/上下文/设置、在关联目录打开终端/访达显示、导出对话、归档/恢复与删除。独立工作区不进入「最近项目」列表，也不与「项目」区块重复显示。工作台数据库第 15 版为 `workspaces` 增加 `independent` 标记。独立工作区分配稳定 UUID，以应用管理的 `workspace-dirs/<工作区 ID>/` 作为默认目录，会话和项目级配置沿用现有记录机制；界面（欢迎页、顶栏、文件树副标题与悬停提示）统一展示工作区名称和关联目录摘要，不暴露内部 `workspace-dirs/<UUID>` 路径。升级保留已有项目工作区的路径、ID 和记忆，已关联的项目工作区也会出现在切换菜单和「管理工作区」中。关联最多 32 个互不嵌套的目录，同一个目录可以加入多个工作区，单独打开成员目录只得到该项目自己的范围。删除独立工作区会先归档其会话，再删除库记录、`workspaces/<ID>/workspace.md` 与受管的内部目录，绝不触碰任何用户关联目录；项目型工作区仅支持停用或归档。

**运行。** `workspace` 插件依赖 `project.context`，通过 `WorkspaceSource` 提供目录和记忆。关联目录变动不改变独立工作区的默认目录、会话和 `workspace.md` 所在位置。相对路径和新终端从默认目录开始。`glob` / `grep` 省略 `path` 参数时自动跨主目录和全部已确认关联目录搜索，并共享数量上限与排除/敏感路径过滤。`write` / `edit` 恢复点与整轮审查（`review`）同时覆盖关联目录，开启「没有恢复点就不写」时不再误拒关联目录的写入。关联文件在树中按根分组（独立工作区将关联目录排在前面、`工作区文件` 排在末尾），在 `@` 补全中使用绝对路径。Git 面板在多目录/独立工作区下提供仓库切换下拉条，可在主目录和各关联目录间切换查看分支、改动与提交历史；独立工作区尚未关联目录时引导用户关联目录而非初始化内部目录。文件树保护各根目录免于误删和重命名。归档保留文件、记忆、目录列表和历史对话，暂停关联目录权限。CLI 支持 `djg workspace create`、`list`（含 `folder_count`）、`delete --id` 和 `--id`，也能用 `djg run --workspace <ID>` 新建会话。项目右键菜单和原有的 CLI 项目目录用法继续可用。

**授权。** 保存前向用户说明目录路径和访问范围。实际调用时重新核对目录存在性、规范路径和可用的文件系统身份。主项目的排除规则作用于每个根，成员项目自身的路径排除也生效。交互式子任务继承根会话范围，角色与模式仍能收窄。命令沙箱只在工作区可写时加入关联根，继续保护 Git 配置、钩子和敏感数据。关联变化使旧审批失效。移除关联会撤销这项工作区授权，仍按原有目录外访问规则决定能否读写。已有记录、已启动的进程和另行授予的权限不会被撤回。定时任务及其子任务不继承关联目录和工作区笔记。

**记忆。** 启用时创建独立的空 `~/.dajieguo/workspaces/<工作区 ID>/workspace.md`，不会扫描项目里的同名文件。可在工作区弹窗或独立的「编辑 workspace.md」快捷弹窗中编辑（支持实时 `16 KiB` 字节计数、插入模板、外部修改后一键重新读取、在系统文件管理器中显示），或从项目记忆建议选择「追加到 workspace.md」。模型只能提议。应用保存（含快捷编辑接口 `save_workspace_notes`）时持写锁核对编辑前正文、数据库版本与 `context_rev`，并在同目录原子替换文件。停用保留记忆和关联。每次请求按项目和会话的记忆开关、服务商限制及项目身份决定是否带上正文。超过 16 KiB、读取失败或疑似含密钥时不注入。工作区路径会发送给模型，关闭记忆只控制正文。工作区资料不进账号同步。已经发送的上下文和会话历史仍可能含有旧内容。

### 4.28 本地模型 API 网关

参考 `magpie`（`internal/gateway` 与 `internal/access`）设计，在 `djg-plugins::gateway` 中提供默认关闭的本地 HTTP API 网关（基于 Workspace 既有的 `hyper 1` + `hyper-util`），将本软件已配置的服务商、多 API Key 账号池、路由组、隐私脱敏与账本预算暴露给本机或局域网内的其他软件（如 Claude Code、Codex、Gemini CLI、Cursor、Cline、OpenCode、Cherry Studio 等）。

- **监听与安全边界**：配置保存在 `config/app.toml` 的 `[gateway]` 段（`enabled = false`、`bind_addr = "127.0.0.1"`、`port = 3426`、`allow_lan = false`、`require_auth_on_loopback = false`、`expose_bare_models = false`、`default_model`、`aliases`、`protocols`、`audit`、`keys`）。`[gateway.protocols]` 下每个协议（`openai_chat`、`openai_responses`、`anthropic`、`gemini`、`ollama`）各自持有 `{ enabled = true, port = Option<u16> }`：`port` 为空时复用主端口，指定独立端口时由 `GatewayHost::reconcile` 并行启动独立监听器；**同地址的协议增减会原地热更新 `enabled_protocols`**，避免端口重绑竞态；跨端口请求未启用的协议返回 404 `protocol_disabled`（按对应协议错误格式输出）。`keys` 仅存脱敏前缀、允许模型/别名规则与可选过期时间 `expires_at_ms`，明文密钥（`sk-djg-…`）只存 `credentials.json`（0600）的 `gateway:<id>` 条目中，且**不进账号同步**（同步 `creds_key_valid` 显式拒绝 `secret:cred:gateway:`）。鉴权先将 `::ffff:127.0.0.1` 等 IPv4-mapped IPv6 归一化再判定回环；带 `X-Forwarded-For` / `Forwarded` / `X-Real-IP` / `X-Forwarded-Host` / `X-Forwarded-Proto` / `CF-Connecting-IP` / `True-Client-IP` / `Via` 的代理请求与非回环来源一律必须持有效托管密钥；支持多头令牌（`Authorization: Bearer`、`x-api-key`、`x-goog-api-key`、`api-key` 与 `?key=`）全量常量时间匹配；未知、停用或过期的 `sk-djg-*` 在本机也返回 401（区分 `invalid_api_key` / `key_disabled` / `key_expired`）。**本机免密模式**默认放行回环工具调用，同时对免密请求强制校验回环 `Host`、`Sec-Fetch-Site != cross-site` 与回环 `Origin`（均拒绝返回 403），防止 DNS 重绑定与外部网页滥用。非回环浏览器 `Origin` 仅在持托管密钥（或允许跨域的预检请求含认证头）时返回 `Access-Control-Allow-Origin`；调用方凭证绝不透传至上游，`anthropic-beta` 自动剔除 `oauth-*`。
- **边界与可靠性**：统一归一化末尾 `/`、`HEAD /health`、`X-Request-Id` 透传与回写、`Content-Length` 超 32 MiB 提前返回 413、请求体读取超时（30s → 408）、HTTP/1 请求头读取超时（15s）、方法不匹配返回 405 与 `Allow`、JSON 根对象与非空消息校验、`temperature` 有限数校验、多跳别名展开与循环引用检测（400 `invalid_alias_cycle`）。上游 `provider/model` 解析在另一个服务商完整声明带 `/` 的原始模型 ID 时自动回退到精确匹配；全局别名同步暴露在 `/v1/models`（按密钥允许范围过滤）。流式响应通过 `StreamFinalizeGuard` 持有并发许可、活跃计数、账本回执与透明监控句柄直至流结束，客户端中途断开（`Drop`）时按 `499` / `cancelled: true` 完成结算与审计；透传与跨协议流式读取均带空闲超时保护（`504 stream_idle_timeout`）。
- **审计日志、定时清理与永久数值统计**：配置位于 `[gateway.audit]`（默认 `enabled = true`、`log_catalog_requests = false`、`cleanup_interval_hours = 6`、`detail_retention_days = 14`、`max_detail_entries = 20000`、`max_detail_storage_mb = 32`、`keep_rollups_forever = true`、`rollup_retention_days = 365`）。脱敏审计明细落盘至 `<数据目录>/gateway/audit.jsonl`（0600，自动剥离查询串、遮蔽 `sk-djg-*` / `sk-*` / `Bearer` 并截断错误文本，绝不写入提示词正文或密钥），并把鉴权/访问拒绝、密钥生命周期变更与监听失败同步镜像到全局运行审计（若已开启）。后台定时任务与写入阈值触发 `GatewayAuditStore::maintain`：清理 `Catalog`/`Listener`/`KeyLifecycle` 噪声，将过期或超量的请求/拒绝明细折算进 `<数据目录>/gateway/usage-rollups.json`（按 UTC 日期 × 协议 × 调用方 × 密钥 ID × 模型聚合的数值统计桶，默认永久留存；先原子写统计文件再重写明细确保不丢数据）。`gateway/` 目录已加入命令沙箱 `sensitive_paths`。
- **端点与协议**：
  - `POST /v1/chat/completions`（及 `/chat/completions`）：OpenAI Chat Completions
  - `POST /v1/responses`（及 `/responses`）：OpenAI Responses
  - `POST /v1/messages`（及 `/messages`）、`POST /v1/messages/count_tokens`：Anthropic Messages
  - `POST /v1beta/models/{model}:generateContent`、`:streamGenerateContent`、`:countTokens`：Google Gemini（自动归一化 snake_case 请求字段）
  - `GET /v1/models`（及 `/models`、`/v1/models/{id}`）、`GET /v1beta/models`：模型与路由组目录（含 `reasoning_levels`、`supported_reasoning_levels`、`native_endpoints`）
  - `GET /api/version`、`GET /api/tags`、`POST /api/show`、`POST /api/chat`、`POST /api/generate`：Ollama 完整兼容协议（NDJSON 流式、非流式 JSON、思考字段 `thinking`、对象格式 `arguments` 工具调用、无 `tool_call_id` 时的 FIFO 工具结果匹配、图片输入与空请求 `done_reason: "load"` 预热）
  - `GET /health`、`HEAD /health`：无鉴权存活检查（返回当前监听器实际启用的 `protocols`）
- **透传与跨协议转换**：入站协议与目标服务商一致且未启用隐私脱敏时走**无损透传**（保留原始请求体并重写 `model`、流式回传、被动嗅探用量）；协议不同（含 Ollama）或启用隐私脱敏时经 `LlmAdapter::stream` 做**跨协议转换**（含流式思考/工具调用/用量映射与流式脱敏还原）。
- **路由、故障转移与记账**：支持密钥别名、全局别名、路由组（`group/<id>` 或名称匹配，复用 8 种调度策略、健康冷却与速度 EMA）与裸模型名跨服务商故障转移；上游返回 401/429/5xx/网络错误时在发送响应头前自动切换备用 Key 或下一成员。每次上游尝试以 `RequestPurpose::Gateway` 写入请求账本并受全局预算限制，启用透明监控时按 `NetworkSource::Gateway` 记录。
- **入口**：桌面端位于「设置 → API 网关」（支持启停、主端口、协议独立开关与可选独立端口、实时监听器状态与各协议 URL 复制、局域网/本机鉴权、默认模型、按实际启用端口生成包含 `OLLAMA_HOST` 的环境变量、密钥创建与吊销、模型别名、审计压缩与永久数值统计管理、最近审计事件）；CLI 提供 `djg gateway serve [--addr] [--allow-lan] [--require-auth] [--openai-chat-port] [--openai-responses-port] [--anthropic-port] [--gemini-port] [--ollama-port] [--disable-protocol <name>]`、`status`、`models`、`key {list,add [--expires-days],revoke,enable,disable}` 与 `audit {summary,list,compact [--all],stats}`。

## 5. 数据与配置布局

```
~/.dajieguo/                       # 可用 DAJIEGUO_HOME 覆盖
  config/.version                 # 分片迁移提交标记（内容 `1`，最后原子写入；存在即表示配置已拆到 config/，忽略同名 config.toml）
  config/models.toml               # 模型与路由：providers、routing、plan、[[routing_groups]]、[[profiles]]
  config/agent.toml                # Agent 行为：defaults、agent（含 [[agent.roles]]）、memory、project_compaction、privacy、native_compaction_models
  config/security.toml             # 安全边界：permissions、sandbox、computer、mcp（不进同步默认范围）
  config/app.toml                  # 应用运行：workspace、schedule、notifications、billing、network、gateway、audit、worktree、skills
  config/ui.toml                   # 界面与窗口状态：[ui]
  config.toml.v1.bak               # 首次写入自动迁移时由旧 config.toml 改名而来的备份（若已存在则加序号 .1.bak）
  config.lock                      # 所有配置分片与迁移共用的跨进程排他锁（与旧版同名）
  credentials.json                 # API Key 与 MCP 服务的令牌、密钥环境变量（`mcp:` 开头的键），0600（Windows 没有这一位，靠用户目录本身的访问权限）；账号登录另有 `account:refresh_token`、密钥同步本机 DEK 有 `account:dek`（不同步上传）
  model-prices-cache.json          # 自动模型价格库缓存的 models.dev 原始快照（后台定时更新，解析失败或不存在时回退程序内置快照）
  AGENTS.md                        # 全局指令
  skills/<name>/SKILL.md
  sessions/<id>.lock               # 回合或写入期间持有的跨进程独占锁
  sessions/<id>.jsonl              # 追加写事件日志（snake_case JSON）
  sessions/<id>.meta.json          # 列表用小文件（含 archived_at 归档标记、定时任务会话的 schedule_task_id），写临时文件再改名；会话列表只认它
  sessions/<id>.artifacts/         # 被截断的工具输出全文、工具带回的截图、recovered-* 恢复文件、run-evidence/ 与 tool-intents/
  sessions/<id>.artifacts/checkpoints/  # 恢复点。小文件用原有 JSON，大文件可共享同一路径的 .base，独立的 .delta.json 记录前后版本的变化和全文摘要
  schedules.json                   # 定时任务清单（含 next_run / last_run），写临时文件再改名
  storage-cleanup.{json,lock}      # 本机存储清理时间、最近结果、最近 20 次清理历史（history）与跨进程执行锁
  storage-cleanup-claim.json       # 自动清理认领与进度快照（unexecuted/partial/failed、120s 租约、已完成会话 id），完成后删除
  storage-keep.json                # 会话级「永不自动清理」标记（旁路存储，不改会话 .meta.json 格式）
  cache/storage-scan.json          # 会话存储统计扫描缓存（按会话文件与附件目录签名失效）
  recovered/<会话 id>/             # 手动删除会话时默认保留迁出的 recovered-* 用户恢复文件
  workflow_templates.json          # 自己建的与导入的工作流模板（4.21），写临时文件再改名；没有时只有内置的两个
  workbench/state.sqlite3          # 工作台状态库（4.11、4.12、4.17、4.18、4.19、4.23、4.24）：项目身份、运行记录、价目、请求账本、预算提醒、站内提醒、项目模型偏好、固定的文件与排除规则、项目记忆、多模型比较记录、独立工作目录登记；WAL，旁边有 -wal / -shm
  workbench/state.sqlite3.v<N>.bak # 升级库结构之前留的一致副本（N 是升级前的版本）
  workbench/owners/<随机名>.lock   # 每个进程一把，进程活着就一直持有；别的进程据此认出已经退出的进程留下的未结算请求
  workspace-dirs/<工作区 ID>/       # 独立工作区的默认工作目录（4.27）
  workspaces/<工作区 ID>/workspace.md # 工作区的本机记忆（4.27）
  workspace/                       # 全局任务（不选项目的对话）默认的工作文件夹，可在设置里改
  worktrees/                       # 独立工作目录（4.24）：<仓库名>-<仓库编号>/<时间>-<后缀>/ 是各个 git 工作树；.no-hooks/ 是建目录时用的空钩子目录
  mcp/<服务ID>/                    # MCP 本机程序（4.25）的工作目录，起初是空的
  computer/                        # 电脑操作辅助进程：helper.sock、token、helper.lock、helper.log、设置页「测试截屏」的预览图
  gateway/                         # 本地模型 API 网关数据（0600，沙箱禁读）：audit.jsonl（脱敏审计明细，按策略清理压缩）、usage-rollups.json（每日数值统计汇总，默认永久留存）
  logs/
  sync/state.json                  # 0600：可选账号同步的游标、cloud_epoch、deferred 重试队列、影子快照与类别开关（不存密钥明文或口令）
  sync/{daemon,op,auth}.lock       # 后台自动同步单实例锁、跨进程同步批次/状态写锁与跨进程刷新/登出令牌写锁
  sync/backups/<时间戳>/           # 同步覆盖或删除 AGENTS.md、技能目录前自动备份的本机旧文件（保留最近 20 组）
```

Windows 上数据目录是 `%USERPROFILE%\.dajieguo`。数据目录之外，macOS 上还有一处：`~/Library/Application Support/Dajieguo/大结果 Computer.app`，是电脑操作辅助程序的运行副本（约 2 MB，原因见 4.9）；卸载应用时可以一并删掉。

**配置分片与旧版迁移。** 内存里仍是一份聚合的 `Config`（`djg_plugins::ConfigStore::get()` / `update()` 签名不变，TOML 顶级键与内部字段名全部不变），磁盘拆成上表 5 个分片文件，每个顶级键唯一归属一个分片。分片文件就是旧 `config.toml` 对应顶级段落子集的原样 TOML（如 `models.toml` 里是 `[providers]`、`[routing]`、`[[profiles]]`），合并时从 `Config::default()` 起由各分片的强类型子结构逐字段拼装，绝不拿带默认值的完整 `Config` 互相覆盖。热重载沿用后台线程约 900ms 检查一次与 `get()` 1 秒缓存短路，Stamp 为 `.version` 存在性加各分片 `(mtime, len)`（未迁移时为 `config.toml` 的 `(mtime, len)`）；任一存在的分片解析失败则整批不采用、保留上一份完整 `Config` 并在 `last_error` 里标明出错分片。写入与迁移共用一把 `write_lock` + 跨进程 `config.lock` 排他锁（500ms 宽限）：锁内重读全部目标分片，闭包改完只重写内容有变化的分片（无变化不写文件、不递增 `revision`、不写审计），先序列化成功再逐个 `write_atomic` 原子替换；中途某分片写失败立即从磁盘重载恢复内存一致并返回错误。审计日志 `target` 记具体分片路径（如 `config/models.toml`）。沙箱边界：`config/` 目录与旧版 `config.toml`、`config.lock` 已加入 `sensitive_paths`，沙箱内命令不能读写配置，防止泄露自定义请求头等敏感字段。旧版兼容：迁移前 `config.toml` 正常读取与热重载、仅 `ConfigStore::open` 不改磁盘布局；首次 `update`（或显式 `migrate()`）时在总锁内写出全部 5 个分片 → 最后写 `.version` 提交 → 把旧 `config.toml` 改名为 `config.toml.v1.bak`（改名失败仅告警忽略）；全新安装首次 `update` 直接写分片，不建 `config.toml`。迁移完成后手工新建的 `config.toml` 不读取、不合并（仅告警一次）。降级到老版本二进制的用户需注意：老版本只读 `config.toml`，降级后会看到默认配置，可手工从 `config.toml.v1.bak` 恢复。`config/` 内某分片损坏时，热重载沿用旧快照，`update` 先备份到 `config/<分片>.toml.bak` 再用内存最近有效值重写该分片；备份失败则直接中止写入、不动原件。因单个分片全量序列化，真正修改该分片内容的那次写入仍不保留该文件内的手写注释，但不改该分片的 `update` 不会碰它。

**存储清理、恢复文件保护与容量上限。** `recovered-*`（恢复「新建文件」时保留给用户的文件）独立于普通附件生命周期：`SessionUsage.reclaimable()` 与普通附件清理永不包含它。自动删除归档会话时预览与执行都会复查会话家族附件目录，发现 `recovered-*` 整会话跳过并返回结构化 `CleanupSkipReason`（`code` 为 `recovered_files` 等 `snake_case` 标签）。手动删除会话默认 `RecoveredPolicy::Keep`，先把 `recovered-*` 安全迁到 `<数据目录>/recovered/<根会话 id>/`（删除失败或跳过自动搬回），`RecoveredPolicy::Delete` 须用户明确确认。清理计划按精确候选 `FileCandidate`（路径、大小、`mtime_ns`、首尾采样 SHA-256 指纹与 Unix inode）记录文件，执行逐项复核，新增或变化文件计入 `skipped_files`；预览默认 15 分钟有效并校验会话目录代际，过期、目录替换或大面积失效返回 `StalePlanError`（`code`：`expired`/`root_replaced`/`mass_invalidated`）且不删任何文件。恢复版本空间预估与实际执行共用 `checkpoint::plan_prune` 的基准引用分析（仍被保留 `.delta.json` 引用的 `.base` 不计入可释放）。

`[storage]`（`config/app.toml` 分片的 `storage` 表）在保留天数之外新增三个默认 0（关闭）的字段：`max_total_attachment_bytes`（附件总量上限）、`max_session_attachment_bytes`（单会话普通附件上限）与 `min_free_disk_bytes`（磁盘剩余空间提醒阈值）；超上限按 mtime 从旧到新挑选普通附件加入精确候选，自动清理跳过永不自动清理/受保护/置顶/挂起会话和 `recovered-*`。磁盘可用空间 Unix 用 `statvfs`（`f_bavail * f_frsize`）、Windows 用 `GetDiskFreeSpaceExW`（用户可用字节）计算，其他平台返回 `None`；容量与磁盘提醒状态经 `capacity_status` 查询。自动清理先写 `storage-cleanup-claim.json` 认领（120 秒租约逐会话续期），再写周期时间后执行；崩溃、中断或部分失败留下认领记录，`run_due` 持 flock 后不等下一周期立即恢复未完成项，全部成功才删除认领。`storage::diagnose` 只读报告四类异常（元数据损坏、孤立附件、残留临时文件、不可读目录），`clean_safe_diagnostics` 只清现场复核为安全的孤立附件和超过 1 小时的临时文件，含 `recovered-*` 的目录一律不自动清理。会话统计缓存见 7.1；执行只含纯日志或纯附件项时跳过全量会话复扫。会话标记「永不自动清理」存于旁路 `storage-keep.json`，只约束自动清理并给出 `never_auto_clean` 跳过原因。工作台 SQLite 维护（`workbench/maintenance.rs`）提供 `storage_usage()`（文件分项、空闲页与 `dbstat` 表/索引占用）、`integrity_check()`（`integrity_check` + `foreign_key_check`）与 `reclaim_space()`（持迁移锁、完整性预检与临时 backup 备份后 `wal_checkpoint` + `VACUUM` 再复检，失败保留备份）。故障注入只在 `cfg(test)` 线程局部钩子中提供，生产路径无故障开关。

所有落盘 JSON 字段均为 `snake_case`。落盘格式只增不删：配置（`config/` 分片或迁移前的 `config.toml`）、会话、定时任务清单只能加字段，不能删、不能改含义；工作台库只追加迁移（V12 把从未写入过的空 FTS5 表换成以 `(session_id, seq)` 为主键的正文索引表 `session_fts`，并加只随上下文规则写入递增的单行版本表 `context_rules_rev`）。0.11 新增的字段：`[permissions] require_restore_point`（没有恢复点就不写）、`[ui] onboarding_dismissed`（跳过了首次使用引导）、`[billing]`（单价、预算、单次运行 / 单个会话上限，见 4.12）、定时任务的 `reviewed_recipient`（上次确认的模型接收方）、`workflow`（所属检查组）与运行记录（`last_run` / `recent_runs`）里的 `id`、`retry_of`、`reserved_daily`、`budget_day`。定时任务与会话仍然不带项目编号：项目身份只存在工作台库里，库丢了可以按路径重新登记。通知中心（4.14）之后再加 `[notifications]`（`system` 系统通知总开关、`muted` 静音的提醒种类）。子任务角色（4.20）再加 `[[agent.roles]]`（自己建的角色，用户级、不分项目）与会话元数据里的 `role`（子会话启动时固定下来的角色快照）。工作流模板（4.21）再加 `workflow_templates.json`、定时任务 `workflow`（所属检查组）里的 `template`（建组时用的模板标识、名字与版本）、`confirm`、`confirmed`、`fields`，以及运行记录里的 `template`（这次运行用的模板版本）。任务路由（4.22）再加 `[routing]`（`enabled`、`revision`、`[[routing.rules]]`）、服务商模型的 `tools`（是否支持工具调用，默认支持）与会话事件日志里 `settings_changed` 事件的 `route`（路由留下的记录）。多模型比较（4.23）不加配置项，只在工作台库里加 `comparisons` 表与 `model_requests.comparison_id`。独立工作目录（4.24）再加 `[worktree]`（`enabled`，默认开）与工作台库里的 `worktrees` 表。运行事实记进运行记录之后，定时任务的 `last_run` / `recent_runs` 里再加 `platform_blocked`（命令被「没有沙箱」挡下过；为假时不写）与 `commands`（实际执行的命令数与其中失败的数量；还没结束、没开出会话或旧版本的记录没有这一项，不写）。MCP（4.25）再加 `[mcp]`（`enabled` 总开关默认关，`[[mcp.servers]]` 里每个服务的连接方式、开放的项目、工具规则、超时、调用上限与 `confirmed_fingerprint`），以及凭据库里 `mcp:` 开头的键；不动工作台库和会话格式。

`[ui] app_mode`（`"work"` 办公模式 | `"coding"` 编程模式，未设置时老用户默认按编程模式运行，全新安装首次打开在欢迎页引导选择）。办公模式未显式设置 `workspace.default_dir` 时，`Config::default_workspace()` 默认用系统文稿目录下的 `大结果`（如 `~/Documents/大结果`）而非数据目录里的隐藏 `<home>/workspace`，让用户直接在文件管理器找到产出；显式 `workspace.default_dir` 两种模式都优先。首次选办公或在设置里切回办公都会调 `start_global_chat` 进入该目录，办公模式下全局文件夹标签显示为「办公文件夹」。

`[agent]` 下的 `first_response_timeout_secs` 默认 120 秒，涵盖建连到首个数据块。`turn_timeout_secs` 默认 0，表示不限制整轮时长。`max_model_requests` 和 `max_background_jobs` 在启动时读取，默认分别为 8 和 16。`session_token_budget` 默认不设上限，配置后由普通会话和子任务共享，按预估输入和最大输出预留。定时任务使用自己的预算。

## 6. GUI 设计

**布局**（左侧栏默认 272、右侧栏默认 420，都可折叠；**每条分隔线都能拖**：左侧栏 220–520，右侧栏最窄 280、没有上限，想把对话压窄、右边拉宽都行，对话区至少留 420；双击分隔线回到默认宽度；窗口太窄时先收窄右侧栏、再收窄左侧栏，只是这一帧的摆法，记下的宽度不变）：

```
┌ 顶栏 ──────────────────────────────────────────────────────────────────────────────────────────────┐
│ ● ● ●  [侧栏] [←] [→] [搜索]          项目 / 对话标题                              [设置] [右侧栏] │
├────────────────────┬─────────────────────────────────────┬─────────────────────────────────────────┤
│ [+ 新对话]         │                                     │ [文件][Git][详情][a.rs][终端]     [+][⌄] │
│ [打开文件夹]       │ 当前这一个对话                      ├─────────────────────────────────────────┤
│ 项目A          [+] │ 消息流 / 审批 / 输入框 / 指标栏     │ 文件   项目文件树                       │
│   对话 1           │                                     │ Git    分支 · 提交框 · 暂存/更改 · 历史 │
│   对话 2           │ （中间没有标签条：看哪个对话，      │ 详情   上下文用量 · 待办 · 后台任务     │
│ 项目B          [+] │   就在左侧点哪个）                  │ 文件标签  代码编辑器 / 图片预览         │
│   对话 3           │                                     │ Diff   并排或统一的差异视图             │
│ 已归档             │                                     │ 终端   登录 shell                       │
└────────────────────┴─────────────────────────────────────┴─────────────────────────────────────────┘
                     ↑ 两条分隔线都可以拖（双击回到默认宽度）
```

- **分工**：左侧栏管会话（最上面是「我的工作台」，点一下中间区域换成任务中心，见 4.11；然后是新对话、定时任务、打开文件夹、按项目分组的会话、已归档，不属于任何项目的在「全局任务」组里；定时任务开出的会话带小钟）。**中间永远是当前选中的那一个对话**，没有标签条——想看别的对话就在左侧点它，或者用顶栏的后退 / 前进（⌘[ · ⌘]，像浏览器一样在看过的对话之间走，最多记 50 项）。**右侧栏是带标签的功能区**：文件树、Git、会话详情、打开的文件、Diff 与终端都是它里面的标签；对话需要更多窗口时，一律开在右侧栏里。
  顶栏（`shell.rs::title_bar`）从左到右：左侧栏开关、后退、前进、搜索，中间是「项目 / 对话标题」（悬停看完整路径），右端是设置（⌘,）和右侧栏开关（⌥⌘B，展开 / 收起）。搜索（⌘K）弹出会话搜索面板（`search.rs`）：输入时按标题与项目名筛会话，↑↓ 选择、回车打开；要搜消息正文，就选中最后一行「在对话内容里搜索」按回车（走工作台库里的正文索引表 `session_fts` 预筛再精确核对；中文与 ASCII 不依赖大小写折叠差异的查询直接查索引，含大小写变化的非 ASCII 查询回退扫描记录），Esc 关闭。正文索引由后台记录线程在启动时按各会话 `MAX(seq)` 增量回填、运行中随会话事件实时写入，只索引非子任务的非注入用户正文与助手正文。
  聊天页没有自己的页头：会话标题在顶栏上，上下文用量和手动压缩在右侧栏的「会话详情」标签里，也可以点输入框下面指标栏里的「上下文」在它上方查看、手动压缩。右侧栏默认关着，开合、宽度、里面的标签与前台的那一个都会记住。外观（浅色 / 深色 / 跟随系统）在设置的「通用」里改，也可以从菜单「视图 → 外观」直接切。
- 视觉：中性色 + 品牌蓝（`#4D6BFE`）强调色，亮/暗/跟随系统；圆角卡片、细边框、层级靠底色而非阴影；字体用系统 UI 字体 + 等宽字体。
- **消息流**：Markdown（`TextView`，代码块 syntect 高亮）；思考内容默认折叠，流式中展示 shimmer；工具卡片显示 图标 + 摘要 + 状态 + 耗时，展开看详情
  （`bash` 命令/输出、`edit` 统一 diff 高亮、`read` 范围、`grep` 命中、`todo_write` 清单、`subagent` 子会话进度、`computer` 当时的截图缩略图——点一下在编辑器标签里看原图）。
- **审批 / 提问卡片**：固定在输入框正上方（不随消息滚走，也不会被漏看），左侧色条表示轻重；含命令/diff/路径/风险说明，按钮「允许一次 / 本会话允许 / 始终允许 / 拒绝 / 拒绝并说明…」；提问卡支持单选、多选与自由输入；多个待处理项排队显示。侧栏对应会话显示琥珀色等待点。
- **输入框**：多行，Enter 发送、Shift+Enter 换行；工具栏切换权限模式（Plan/Ask/AutoEdit/Auto）、模型、推理强度。
  模型选择是带搜索框的弹层（`modelpicker.rs`，设置页的默认模型共用，多一项「自动选择」）：输入关键字，下面只留名字匹配的模型（空格隔开的词要全部命中，不分大小写，显示名与模型 id 都算），↑↓ 移动、回车选中、Esc 关闭；弹层高度按全部内容定死，筛选时搜索框不跳。
  助手运行中旁边多一个「停止」，发送键写明这一条的处理方式（排队 / 打断）；排着队的消息列在输入框上方，可拖动消息行调整顺序，每条可撤回修改、立即发送（打断式插队）或删除；⌘↵（或按住 ⌘ 点发送键）让这一条用另一种方式；停止（含 Esc、`/stop`）清掉队列并把没发出去的文字放回输入框。
- **使用模式（办公模式 / 编程模式）**：两者共用同一套 Agent 引擎、工具管线、沙箱与会话数据，切换无数据孤岛。全新首次打开时在居中引导页选择模式，后续可在「设置 → 通用」随时切换、即时生效；老用户升级不弹窗，默认保持编程模式。办公模式在界面上做减法：隐藏终端/Worktree 入口、输入框沙箱/Worktree/路由选择器、底部指标栏、右侧栏 Git 入口以及设置的「模型计价 / Agent」页；左侧栏保留「任务」（即 `task_center`，办公模式下标题「任务中心」，隐藏模型/费用/Token 列与统计看板，保留待处理状态、审批、暂停/停止与结果抽屉，顶部「费用与预算」按钮直达账本）；右侧栏 `Entry::WORK` 为文件、浏览器、费用与预算、旁白提问、打开文件（CostCenter 办公模式隐藏「模型效率」，只显示概览/明细/预算与单价，按 `Tab` 枚举映射选中下标而非 `self.tab as usize`）。办公写工具与 `web_search` 在办公模式自动加载，工具卡片显示通俗动作名，提示词用 `WORK_IDENTITY` + 按需 `# Office workflow`，并内置 5 个办公技能与「个人偏好说明」。欢迎页隐私说明如实写明文件存本机、发送给模型的对话与附件会交模型服务处理。

- **办公文档预览与手动修改**：右侧文件标签遇到 `docx/doc/pptx/ppt/xlsx/xls/xlsm/xlsb/ods/pdf` 时走 `file_parse::preview_sections`（后台线程解析，不经过文本 3 MB 限制），用 `TextView::markdown` 原生渲染当前选中节：`xlsx` 系按工作表分节且每表独立 30 万字上限（后续工作表不被前面大表挤掉），`pptx/ppt` 按 IR 分节逐页展示，PDF 用 `extract_text_from_mem_by_pages` 按 10 页一组并保留真实页码标题（扫描空页也保留页码说明），Word 为全文节。多节时显示横向滚动标签栏，外部文件变化自动重读并优先保持同名选中节。`.csv/.tsv` 在「表格预览」（按当前未保存文本实时渲染表格）与「编辑原文」（原有文本编辑器/草稿/保存）间切换。Word/PPT 预览提供「让 AI 修改」（把文件路径放进输入框并聚焦）与「文字替换」（输入查找/替换后 `replace_text_to_new_file` 用 `office_oxide::edit::EditableDocument` 另存 `<原名>-已修改-N` 新文件并内部打开；源文件不动、0 匹配不落盘、同名不覆盖），另保留「用默认应用打开」（`cx.open_with_system`）。

- **办公交付物与导出**：「本次文件」汇总普通 `write`/`edit` 与 `office_write`/`office_edit`/`office_convert` 的 Diff 结果，显示大小并提供内部预览、「用默认应用打开」与「在访达显示」；头部「打包 ZIP」调 `export::zip_deliverables` 把仍存在的文件打包到用户所选目录（包内路径去掉 `..`/盘符/绝对前缀并去重，解压总量 200 MiB 上限，流式写 `.part` 临时包 + `清单.md` 后原子改名，完成后在系统文件管理器定位）。助手回答页脚提供导出 Word `.docx` / Markdown `.md`（`export::export_markdown_text` 生成 `<首行主题>-<时间>` 唯一文件名，`save_file` 只建新文件不覆盖，导出后自动打开预览）。

- **办公附件块格式与按需读取**：用户附加文档块由 `format_attached_file_block` 生成 `<file name="..." type="..." bytes="N" path="...">`，其中 `bytes` 是正文 UTF-8 字节数、属性做 XML 转义，按字节切片精确定位（不怕正文出现 `\n</file>`，拒绝多字节字符中间切分；无 `bytes` 的历史块仍按旧分隔符解析，`path` 供模型用 `office_read` 读取原文件）。办公模式下有 `source_path` 且超过 24,000 字的附件只内联前 24,000 字节选并附 `office_read` 分页提示（没有本地路径的恢复附件仍全量内联，编程模式维持原上限）。「编辑并重发」与队列「撤回修改」通过 `fill_composer_draft` 恢复干净正文、文件草稿与解码后的图片附件，不再把 `<file>` XML 塞进输入框或静默丢附件。

- **办公定时预设**：办公模式新建定时任务表单顶部提供「每日行业简报」（每天 09:00，Auto + WorkspaceWrite + 允许联网，prompt 指定 `web_search`/`web_fetch`/`office_*` 且不跑 bash）、「每周工作总结」（周五 17:00，Auto + WorkspaceWrite + 断网，汇总本周文档另存 Word 草稿）与「每周整理建议」（周一 09:30，Plan + ReadOnly + 断网只读）三个预设。预设只填表单字段、InputState 文本并调用 `touch` 刷新权限/能力预览，保留当前所选工作目录；用户审阅后自行保存，不自动启用。原生 `office_*` 工具不依赖 bash 沙箱，因此跨平台（含 Win/Linux 定时任务禁 bash 的环境）都能处理文档。
- **指标栏**（`metrics.rs`）：输入框正下方一排五个小按钮，右边留着原来的「Dajieguo 会出错…」提示。从左到右：生成速度（`71.4 t/s`：生成中是最近 2 秒的实时值、蓝色，闲着时是上一步的速度）、轮次与步数（`3 轮 · 14 步`）、token 总量（输入 + 输出，含子 Agent）、缓存命中率（命中缓存的输入占全部输入）、上下文占比（最近一次调用的输入 + 输出占模型窗口，超过 65% 变黄、85% 变红）。
  点任意一项，在它**上方**弹出详情（`Popover`，锚点在左下，向上展开）：速度＝最近 48 步的曲线 + 平均 / 中位数 / 最快 / 最慢 / 首字延迟 / 生成用时；轮次与步数＝正在进行的一轮、平均每轮步数、工具调用数、子任务与压缩次数，再列最近 6 轮的明细；token＝命中缓存的输入 / 未命中的输入 / 输出 / 子任务的堆叠条，以及平均每步输入输出；缓存＝逐步曲线（虚线是整个对话的平均）和未命中量、写入缓存量；上下文＝逐步曲线、模型窗口、离自动压缩阈值还差多少，并带「压缩上下文」按钮。
  数字都是 `Transcript` 对日志的投影（`steps` / `turns` / `live_speed` / `speed_stats()`），没有另外落盘的统计；子 Agent 的用量由 `Model::family_views` 汇总进总数。服务商没回报缓存用量时命中率显示 0%，详情里有说明。每条回答的页脚也带上这一步的速度（`· 71.4 t/s`）。
- **设置**：不是标签页，而是盖在整个窗口之上的模态框（`shell.rs::open_settings`，960×680，窗口小了自己缩）；顶栏齿轮、⌘,、菜单、欢迎页都经 `ModelEvent::OpenSettings` 弹出它，已经开着只翻页；Esc、右上角 ×、点遮罩、⌘W 都能关，上面还能再叠添加服务商之类的二级对话框（Esc 先关最上面一层）。
  页面：模型服务（增删 Provider 并选协议、自定义服务商官网并一键打开、保存密钥、环境变量检测与从其他工具配置文件导入 API（见 4.5 / 4.13）、测试连接/获取模型列表、协议下拉手动切换与「检测协议」（`djg-plugins::protocol_detect` 并发探测 Anthropic Messages、OpenAI Chat Completions、OpenAI Responses、Gemini 原生推理路由，OpenAI/Anthropic 探针只发 `{"model":123}`、Gemini 用假模型路径加 `{}` 空体——不含任何提示词内容，保证在参数/模型查找阶段失败、不产生推理 Token 计费；同根乱写路径作对照，排除路由前全局 400 解析器假阳性；区分路由 404、模型级 404/403 权限与分组未开放协议；每个协议返回与其适配器地址拼接规则兼容的 `base_url`，自动切到推荐协议并改写 `protocol`/`base_url`：多协议支持时优先 Anthropic，不支持 Anthropic 时保留仍受支持的当前协议、否则按 OpenAI Chat → Responses → Gemini 回退；「添加服务商」弹窗也有「检测协议」按钮自动选协议并校准地址）、查询余额（`djg-plugins::balance` 用当前推理 Key 按常见协议顺序探测 `/usage`、`/user/balance`（含 DeepSeek `balance_infos`）、Moonshot `/users/me/balance`、SiliconFlow `/user/info`、OpenRouter `/key`、`dashboard/balance` 与 One API/New API `billing/subscription`+`billing/usage`；不按域名特判，跳过 HTML 回退页与非 0/200 `code` 错误信封，`total_usage` 按美分折算、`hard_limit_usd` 百万以上无限占位值只报累计用量；请求复用代理配置、自定义请求头并记入透明监控。自动刷新按推理请求频率自适应且带防限流保护：首次或手动查询后默认开启并可单独开关，缓存复用上次命中的接口（每次刷新通常只发 1 个请求，仅缓存接口失效才回退全量探测）；空闲（近 1 小时无推理请求）每 6 小时一次，近 1 小时有请求但近 10 分钟安静为 2 小时，近 10 分钟有请求按频率分 30 / 20 / 10 分钟档（硬下限 10 分钟）；每 60 秒只做本地账本计数检查、到期才串行刷新（后台自动并发上限 1），手动与自动刷新完成都重置冷却计时，多站带 0～60 秒稳定抖动；遇到 HTTP 429 立即停止剩余候选探测并按 30 分钟起翻倍退避（尊重 Retry-After、封顶 6 小时），普通连续失败也指数退避）、手动加模型、点眼睛图标标记模型能不能看图）、通用（外观、新对话默认设置、全局任务的默认工作文件夹、代理）、定时任务（任务清单与编辑：规则、提示词、文件夹、模型、权限；立即运行、启停、最近一次运行结果；关窗口后继续运行、登录时自动启动、保留运行记录数）、权限与沙箱（联网开关、额外可写目录、允许/拒绝规则、「没有恢复点就不写」）、电脑操作（总开关、辅助程序状态与重启、屏幕录制 / 辅助功能授权、测试截屏）、Agent（连续发送方式、压缩阈值、步数、重试、单个会话用量上限与单轮时间上限、自定义指令）、技能（只读列表）、存储（4.4）、关于（含「离线演示」入口，见 4.13）；每个控件改动即保存、即时生效。定时任务页里每个任务编辑时显示它的能力摘要预览（4.4），顶部有「检查日报」与新建检查组的入口（4.10）。
- **前后端衔接**：引擎在 tokio 运行时；`HarnessEvent` 通过 `async_channel` 进入 GPUI，UI 侧批量取出再 `notify`，避免逐 token 重绘。

### 6.1 工作台：右侧栏的标签、文件、Git 与终端

「当前项目」就是 `Model.workspace`：点开某个会话它就跟着变，顶栏上的名字、文件树、Git 页、新终端都跟着它；右侧栏文件/Git 页顶部的项目名可以直接换项目（只换根，不动标签）。

- **中间的对话**：`Model.chat`（`None` 是唯一的「新对话」草稿，发出第一条消息后原地变成这个会话），不是标签。看过的对话记在 `ChatHistory` 里供后退 / 前进：后退之后又去了别处，往前的那一截就丢掉；会话被删了从历史里去掉、挨在一起的重复项合并。对话区窄于 560 时输入框工具栏的权限与思考强度只留图标（名字放进悬停提示）。
- **右侧栏的标签**（`tabs.rs` 纯逻辑，`Model.tabs` 持有，可以一个都没有）：种类 = 页面（文件树、Git、会话详情）、文件、Diff、终端；同一对象只开一个标签，再打开就是切过去。
  新标签插在当前标签右边；关掉前台标签后回到最近用过的那个；一个都没有时右侧栏显示启动页（文件 / Git / 会话详情 / 终端 / 打开文件…），栏本身不会自己收起。「本次文件」不在右侧栏 `Entry` 入口里，由会话详情的「查看本次文件」打开；「透明监控」作为设置的一页（`SettingsTab::NetworkMonitor`，两种模式都可见）直接内嵌在设置弹窗右侧，`Entry` 不再提供，通用设置的「透明监控与运行审计」卡片按钮直达该设置页。
  文件与 Diff 从文件树、Git 页单击打开是**预览标签**（斜体，下一次预览原位替换它；双击标签、编辑、双击文件会固定）；页面与终端不做预览。
  标签条（`tabstrip.rs`）右端是「+」（新建：文件 / Git / 会话详情 / 终端 / 打开文件…）和「所有标签」下拉。
  **固定**的标签靠左、不被「关闭其他/全部」关掉；拖动改顺序（固定区与普通区各自内部排序）；右键菜单：关闭 / 关闭其他 / 关闭右侧 / 全部关闭 / 重新打开已关闭的标签 / 固定 / 复制路径 / 在访达中显示；⌘⇧T 重新打开最近关掉的（终端不能重开）。
  有未保存修改的文件标签带圆点，关闭、退出时先问保存。标签太多时横向滚动，切换时自动滚到可见处。
  退出时记下中间正在看的对话（`current_chat`）、右侧栏里的页面与文件标签和前台的那个（`panel_tabs` / `panel_active_tab`）、右侧栏开没开与两条侧栏的宽度（`panel_open` / `panel_width` / `sidebar_width`），下次启动恢复；终端与 Diff 不记（`config.toml` 的 `ui` 里只增字段）。0.8.x 及更早的版本写的 `tabs` / `active_tab` / `panel_page` 只在升级后第一次启动时读来迁移：前台的对话标签成为当前对话，文件标签与当时开着的那一页进到右侧栏，之后不再写。`sidebar_view`（0.3.0 留下的）与 `terminal_height`（终端不再有底部面板）读到也忽略。
- **文件树**：只读已展开的目录（后台线程列目录，目录优先、不分大小写排序），隐藏 `.git`/`.DS_Store`，被 `.gitignore` 忽略的显示成灰色；
  文件名按 Git 状态着色并带 M/A/U/D 角标，含改动的文件夹带小点。单击文件 = 预览标签，双击 = 固定；↑↓←→/回车键盘操作；
  右键：新建文件/文件夹、重命名、移到废纸篓、在访达中显示、复制路径、加入对话（把 `@相对路径` 放进输入框）、在终端中打开。
  目录变化由 `notify` 监听（git 仓库递归监听、其余只监听已展开的目录），去抖后刷新树、Git 状态与已打开的文件。
- **文件标签**：gpui-component 的代码编辑器（syntect 高亮、行号、折叠、⌘F 查找、撤销重做）；UTF-8 文本可编辑，CRLF 保持原样，其他编码或超过 3 MB 只给只读提示；图片直接预览。
  磁盘上的文件变了（比如 Agent 刚改过）：没改动过就静默重载，有未保存修改则提示「重新载入 / 保留我的」。⌘S 保存，磁盘上有更新的版本时先确认。
- **Git 面板**（调系统 `git`，非交互；后台线程执行，`--no-optional-locks` 读状态，避免自己触发自己）：顶部分支名（可切换、新建）与 ↑↓ 数、拉取/推送/刷新；
  提交框（⌘Enter 提交，可勾选修订上一次提交）；「合并冲突 / 暂存的更改 / 更改」三组，每个文件悬停显示暂存、取消暂存、放弃更改，点击在预览标签里打开 Diff；
  底部「历史」列出最近 50 次提交，点开看这次提交的 Diff。不是仓库时给「初始化仓库」。
  **Diff 标签**用 gpui-component 的 `Diff`（语法高亮、并排/统一切换、折叠未改动部分、上一处/下一处），内容随文件变化自动刷新。
- **终端**：右侧栏里的标签（没有底部面板）。终端模拟与伪终端读写交给 `alacritty_terminal`（滚动历史 1 万行、备用屏幕、鼠标上报、括号粘贴、标题 / 颜色查询 / OSC 52 剪贴板），直接起用户的登录 shell（`$SHELL -l`，`TERM=xterm-256color`、`COLORTERM=truecolor`，补全 UTF-8 的 `LANG`；不经 `login`，这样记下的进程号就是 shell 本身）。
  界面（`terminalview.rs`）是自绘的网格：底色、粗体/斜体/下划线/反显/淡色、宽字符、光标形状、选区、滚动位置条、输入法组字；制表符与方块字符不依赖字体，直接画成色块，边框才连得上。
  每个终端是右侧栏里的一个标签；`terminaldock.rs` 是终端的登记处，切走标签、收起右侧栏、关掉窗口之外的任何操作都不会结束里面的 shell，只有真正关掉标签才会。命令在跑时标签取程序设的标题（没设就是命令名）并显示转圈，闲着时取所在目录名；标签的拖动排序与右键菜单同上，终端标签的菜单里还有「在这个目录新建终端」。
  shell 正常退出（退出码 0）自动关掉标签，其他退出保留输出并提示「重新开始 / 关闭」；关闭标签、退出应用时若还有命令在跑先确认。
  交互：⌘C / ⌘V（括号粘贴；剪贴板里是访达文件就贴路径）· ⌘A · ⌘K 清屏 · 拖选、双击选词、三击选行 · ⇧PageUp/PageDown/Home/End 翻滚动历史 · ⌘ 点击网址在浏览器打开 · 拖入文件贴路径 · ⌥ 当 Meta 键（键盘布局需要 ⌥ 打 ASCII 符号时当文字）· ⌘←/→/⌫ 行首、行尾、删整行。
- **快捷键**：⌘K 搜索会话 · ⌘[ / ⌘] 对话后退 / 前进（输入框里也生效，文件编辑器里仍是缩进）· ⌘W：模态框开着就关它，右侧栏开着且有前台标签就关这个标签（终端里还有命令在跑先确认），否则关窗口 · ⌘⇧W 关窗口 · ⌘⇧[ / ⌘⇧] 与 ⌃Tab / ⌃⇧Tab 切右侧栏的标签 · ⌘1…⌘9 跳到第 N 个（⌘9 最后一个）· ⌘⇧T 重开 · ⌘S 保存 ·
  ⌘⇧E 文件 · ⌃⇧G Git · ⌘⇧I 会话详情 · ⌃` 或 ⌘J 终端（前台就是终端时收起右侧栏，否则切到最近用的终端，一个都没有就开一个）· ⌃⇧` 新终端 · ⌃PageUp/PageDown 切换终端 · ⌘B 左侧栏 · ⌥⌘B 右侧栏。Esc 停掉对话里正在跑的任务；终端和右侧栏里的 Esc 归 shell、编辑器与各个页面。终端里除了上面这些和复制粘贴类的 ⌘ 组合键，其余按键都交给 shell。
  这些动作都经全局的动作处理函数；处理函数本身跑在窗口的更新里，需要改窗口的（关标签、保存、最小化、弹确认框）都用 `shell.rs::in_active_window` 推迟到这次更新结束后再做，直接再 `window.update` 会失败、什么也不发生。
- **Windows 和 Linux 的差别**：快捷键里的 ⌘ 在这两个系统上是 Ctrl（绑定写成 GPUI 的 `secondary-`，在 macOS 是 ⌘、别处是 Ctrl，文案里写的快捷键一律按 macOS 的写法，`t!` 取文案时由 `djg_l10n::shortcut` 换成 Ctrl+Shift+E 这样的文字，不经过 `t!` 的要自己调用它），⌘⇧T 是 Ctrl+Shift+T，⌘↵ 是 Ctrl+↵；终端里 Ctrl+C 要留给 shell，所以复制、粘贴、全选、清屏、关闭终端是 Ctrl+Shift+C / V / A / K / W。「移到废纸篓」「在访达中显示」换成「移到回收站」「在文件管理器中显示」（删除走 `trash` crate）。终端标签里的 shell：Windows 用 PowerShell 7（`pwsh`），没有就用系统自带的 Windows PowerShell，再不行 cmd；其余系统用 `$SHELL -l`（没有就查用户记录，再不行 macOS 是 zsh、Linux 是 `/bin/sh`）。Agent 的 `bash` 工具在 Windows 上交给 Git Bash 执行（Git for Windows 自带的，不能用 System32 里的 `bash.exe`——那是 WSL 的入口，看不到 Windows 的路径），没装就退回 PowerShell，给模型的提示词会改成 PowerShell 的写法（`shell_env.rs`）。关窗口就是退出（见 4.10）。
- **焦点**：选了对话、后退 / 前进、收起右侧栏、关掉最后一个标签之后，光标回到对话的输入框；点开终端、文件标签时光标去终端或编辑器；单击文件树里的文件只做预览，焦点留在文件树。
- **线程**：文件监听、`git` 子进程、读目录、读写文件都在后台执行器；终端每个会话一个 IO 线程（读写伪终端并解析进屏幕），界面画的时候短暂锁住屏幕读一遍；前台命令与 shell 所在目录每 1.2 秒向系统问一次。

## 7. 并发与线程模型

- `Harness` 使用 4 个工作线程的 tokio 多线程运行时；Agent 驱动、LLM 流、工具执行都在其上。事件追加的磁盘 I/O 在 agent 异步路径里通过 `append_async` 卸载到阻塞线程池，不在工作线程上直接 fsync。
- GUI 通过事件总线 `Bus` 接收运行进度。`Bus` 为每个订阅者维护有界内存队列（默认 4096，超出淘汰最旧未读项并累计到合并的 `pending_gap`）+ 容量为 1 的唤醒通道，相邻同类的流式增量（`TextDelta` / `ReasoningDelta` / 同下标 `ToolArgs` / 同调用 `ToolProgress`）在队尾原地合并、速度值覆盖最新值，广播只在 `subs` 互斥锁内短暂入队，订阅者列表用 `Weak` 自动回收；后台记账线程订阅跳过逐 token 增量的 `subscribe_low_freq` 通道；SDK 普通运行用 `subscribe_run` 按根运行号定向订阅，慢消费者经 `next_item` 显式感知 `Gap` 并按 `seq` 从已提交存储补读。
- 会话事件由 `meta_save` 串行保护，批量追加走 `append_batch` 一次 `write_all` + 一次 `sync_data`，并复用与当前 `.lock` 锁句柄绑定的 `.jsonl` 句柄。flock 的等待轮询与快照磁盘核对在会话 `state` 互斥锁之外做（双检入表）。压缩候选仍保持先成功落盘再改当前投影的同步语义。
- 会话载入与离线元数据更新锁顺序固定为 `loading` → `session_gates`（按会话）→ `sessions` → 会话内部锁：`loading` 只做共享读锁防删除/回收冲突，改已读/置顶/归档用按会话锁和轻量元数据读写，不再持全局写锁跨 I/O，也不为改标记载入整份事件日志。同进程不同会话对同一文件写入由 `save_file` 内的全局路径级互斥锁串行完成「核对 expected → 写临时文件 → 原子 rename」。
- 同一会话跨进程独占写入，接手时核对日志长度和元数据摘要。过期快照不能覆盖新记录。损坏或重复编号的日志只读保留，可从可解析的事件恢复分支。正常分支沿用事件序号与压缩切点，复制附件和检查点。
- 审批/提问：引擎里 `Interactions` 登记 `oneshot`，发 `LiveEvent`，UI 调 `harness.resolve_*` 完成；所有 resolve 在同一次 `pending` 锁内按类型移除，不再先删后插回。后台任务的 `waiters` 计数与终态写入在同一把 `info` 锁内变更，`job_output` 串行读取共享游标并按「新输出或结束」唤醒。

## 7.1 性能缓存约定（精确失效，不靠短 TTL 糊弄）

- 上下文排除规则（`ContextRules`）缓存按专用单行版本表 `context_rules_rev` + `project_id` 失效：规则写事务里同步递增版本号（跨进程同样精确），账本/运行等无关表的提交不会使缓存失效，也不存在 TTL 窗口期用过期排除规则的风险。
- 工具 schema 按工具注册表缓存；MCP `tools_for` 在自身配置与 `version` 不变时复用结果，但仍执行 `sync()` 与 `maintain()` 维持重连与刷新副作用。
- 存储会话统计扫描（`storage::scan` 默认走 `scan_sessions_cached`）缓存每个会话的占用统计与轻量签名到 `<数据目录>/cache/storage-scan.json`：签名由 jsonl/meta/bak 文件 `(name, len, mtime_ns)` 与 `.artifacts` 顶层和 `checkpoints` 目录直接条目 `(name, len, mtime_ns)` 哈希构成；命中只做顶层目录列举，不递归子目录、不读 `.meta.json`，缓存损坏自动忽略重建，`scan_with_stats` 暴露 `cache_hits` / `scanned_sessions`。
- 每一步 `request_history` 的输出只依赖 `(Session.events_rev, ContextRules 排除项与根目录, workspace, target model)`：`events_rev` 在每次事件 push 或 `repair` 时递增，因此循环内的基底消息在版本未变时直接复用，`validate` 只核对版本号而不再深拷贝整份历史比对；模型 token 估算每次循环最多算一遍（`estimate_json_tokens` 流式统计不分配 JSON 字符串，ASCII 走快速计数），截图 base64 按不可变的附件文件名缓存。

## 8. 验证与发布

使用 `scripts/release-site.sh --check-only` 验证版本一致性、Rust 工作区测试、已开放语言及静态站点构建。正式发布流程在签名之前执行相同的检查。未开放语言的译文继续维护，其发布范围由 `l10n/released.json` 决定。网站语言与应用语言独立。

Windows 和 Linux 包的验证：Windows 版由 GitHub Actions 编译，工作流在打包后把装好的程序真的跑一遍（静默安装 → 启动 → 截图 → 卸载；启动两次，系统语言和简体中文各截一张图，确认中文字体能正常显示），截图和日志在产物 `windows-smoke` 里，发布前要看一眼；`cargo test --workspace` 也在同一个工作流里，失败就整个运行失败、不会发布（Windows 上失败的测试，要么是代码有问题，要么是测试自己假设了 Unix）。Linux 版在 Docker（Ubuntu 22.04）里 `cargo test --workspace`（发布脚本里第一个架构会跑）；包装好之后建议手动在干净的 Ubuntu 容器里装一遍（`apt install ./*.deb`、`install.sh` / `uninstall.sh`），并在 Xvfb 里启动、截图确认界面正常。两种包在 `publish-site.py` 里还会再验一遍：Windows 的 exe 是 x64 的 PE 文件、版本资源里是这个版本；Linux 的程序是对应架构的 64 位 ELF，deb 的包名、版本和架构对得上。

### 持续集成与回归

`.github/workflows/ci.yml` 在向 `main` 推送、发起 PR 或手动触发（`workflow_dispatch`）时自动运行，覆盖：`checks`（`version.sh check`、`cargo fmt --all -- --check`、已发布语言检查、Gitleaks 历史扫描与开源合规、账号服务测试）、`macos`（arm64 Clippy 与单元测试 + x64 交叉类型检查）、`windows`（x64 Clippy 与单元测试）`linux`（Ubuntu 24.04 x64 / ARM64 runner 上使用 `ubuntu:22.04` 容器跑 Clippy 与单元测试，确保 glibc 2.35 兼容）和 `sdk`（在 `ubuntu-24.04`、`macos-latest`、`windows-latest` 构建 `djg-cli` 并运行 `bindings/test_sdk.py` 的 Python、Node、Go 真实子进程测试与共享 fixtures 协议一致性测试）。Windows 的打包与装机冒烟在 `windows.yml`（支持手动触发及 `workflow_call` 复用）。推送 `v*` tag 或手动触发 `.github/workflows/release.yml` 会先通过 `preflight`（同 SHA `ci.yml` 含 Windows 全绿、凭据与防覆盖检查）再并行构建 5 个目标平台产物并发布 GitHub Release：正式 `release` 渠道强制 macOS `--sparkle` 签名公证与 EdDSA 签名 appcast，全部先传草稿、回下载验收后最后才发布并做匿名线上核对；手动 `manual` 渠道只发 Pre-release 手动安装包（缺凭据才允许 ad-hoc），不上传正式 JSON/appcast。`ci.yml` 与 `windows.yml` 仅使用只读权限、不带发布凭据，测试用的数据目录都指到临时目录，不弹系统授权框；仅 `release.yml` 的 `publish` 作业申请 `contents: write`。

回归测试覆盖：会话存储的故障（另一个进程持有写锁时只读查看、不覆盖不重号；老版本元数据续写；坏行与写了一半的尾行不改原文件、只能分支；重复序号重新编号；队列写入失败保持原顺序）；工作台库的迁移（逐版本升级、升级前留备份、两个连接同时迁移只执行一次、遇到更新的库不改动、损坏的库保留原文件）与沙箱受保护路径；账本的并发预留（同时争最后一笔额度只成功一个）、结算幂等、孤儿请求回收、预算跨阈值只提醒一次；调度器的每日份额、检查组并发上限、重试认领；恢复预检与整轮恢复的部分失败；离线演示从提议到恢复的端到端与关窗口后的清理；任务中心、成本中心、检查日报、通知中心、批量导出弹层、引导卡片与演示窗口用 GPUI 无头窗口（`testkit`）测试；项目级模型偏好覆盖：优先级（显式选择 > 项目偏好 > 全局默认）与互不影响、已有对话和分支保留自己的模型、偏好失效的四种情况都不退回全局默认并说明怎么修、服务商以原样回来后自动恢复、读不出偏好时也不开新对话、上限只约束选定的模型且有下限、定时任务的接收方跟着项目偏好变并停下来等确认、任务自己选了模型就不受偏好（连偏好坏了）影响、库里不认识的思考强度当作没选、文件夹移动后偏好跟着项目、启动时接上并确认库里没有密钥或地址、项目设置弹层的保存 / 清除 / 校验和草稿跟随（同项目内手动选的保留）；整轮审查另外覆盖：多次修改串成净差异、前后接不上时退回逐次差异并禁止整体恢复、缺恢复版本 / 恢复版本被清理 / 损坏、文件之后被改 / 已改回 / 已删除 / 不是普通文件 / 移出工作区、编辑器草稿（包括窗口打开之后才出现的）、子任务与孙任务只算发生在这一轮之内的调用、按事件序号范围选轮次、整批恢复预检全拒（窗口开着时磁盘又变了，一个都不写）与中途失败的报告、恢复期间勾选和换轮次不动、过期的重读结果被丢弃、重新检查保留勾选、Git 旁证（非仓库不说话、换行风格不算改动、Agent 自己改的不算别人改的）；批量导出另外覆盖：取消与磁盘写满后临时文件夹整个清掉而目标里别的文件不动、只建新文件不覆盖也不跟随链接、路径只按整段替换、围栏比内容里最长的反引号还长、导出不改动源会话、导出开始之后追加的事件不进文件、损坏的会话尽量导出且读不了的单独列出、预览与导出是同一份渲染、六十个会话的进度从零走到总数。项目上下文管理另外覆盖：排除规则在工具调用之前就拒绝（读、写、改、搜索、列目录都不例外，规则没读出来时一律拒绝而不是放行）、搜索与列目录遍历时跳过被排除的项、被排除的技能不能用也不出现在清单里、指令文件 / 全局指令 / 技能在提示里按规则筛掉且报告和实际发出的是同一批、历史里碰过被排除路径的结果换成占位说明（含加规则之前取得的搜索结果）且调用与结果的配对不变、压缩的摘要输入同样屏蔽、已经压缩进摘要的内容提示新建干净对话、固定项每次重新读（改了文件模型看到新内容、提示已改动、重新读取后清掉提示）、固定项的行范围 / 大小 / 项目之外 / 被排除 / 重复 / 数量上限校验、过期与文件没了的固定项不发送但仍能看到和取消、固定的文件加上系统提示超过窗口时发请求之前就拒绝、子任务不带固定项、规则的写法规范（锚定与任意层级、符号链接写法、项目之外与整个项目被拒绝）、库的 V5 迁移与规则读不出来的几种情况、文件夹移动后规则跟着走，以及弹层里的固定 / 取消 / 重新读取 / 排除 / 恢复和估算随对话更新。项目记忆另外覆盖：记忆进系统提示的位置（项目指令之后、技能之前）与段落开头的权限声明、停用 / 过期 / 删除之后下一次请求立刻不带、已经发出的请求不被改写、同名项目 / 分支 / 全局任务不串数据、总量超过上限时只留最近改过的且面板标出的和实际发的是同一批、读不出来时请求照常发出并在面板说明、子任务也带记忆；`propose_memory` 只在主对话里提供、只建草稿、草稿在用户采纳之前不进任何请求、采纳保留来源、密钥 / 代码块 / 超长 / 重复 / 草稿已满的内容被拒且库里不变；记忆与权限冲突时权限优先（写着「不用审批」的记忆不影响写文件的审批）；库的 V6 迁移（老数据和备份都在）、纠正加版本与历史、删除连历史一起删、别的项目互不相通、不认识的类型让整份记忆读不出来而不是悄悄少一条；以及弹层里写 / 改 / 停用 / 删除、采纳（原样、修改后、丢弃）、写不对的存不进去且保留输入、超出上限的标记、全局任务没有记忆、切换服务商前的清单，上下文面板里记忆各行的估算与「停用」。子任务角色另外覆盖：内置角色的标识与只读属性固定；自建角色逐个判断能不能生效（标识被内置角色或前面的角色占用、超过 20 个、写得不对都不生效且不占名额）；配置文件的写法固定、旧会话没有角色快照也读得出来；只读角色要求修改时拒绝（编辑类工具和电脑操作看不见、直接调用也不执行；权限模式被改成全自动的只读子任务也一样看不见）且只读一路继承给孙任务、子任务的权限模式不跟着根会话的全自动走；找不到的角色直接拒绝而不是悄悄换成通用角色；工具取父任务与角色的交集；启动后的子任务固定角色版本、删除或修改角色不破坏历史、全局层数调小立刻生效；循环委派被层数和用量上限阻断；用量取角色和父任务剩下的较小者且只停这一支、子任务的每次请求同时记在主任务的额度上；步数上限不超过全局的；偏好的模型只有接收方不变才用、否则沿用父任务的模型并记一条提示；角色不能放宽权限（模式和沙箱只跟父任务）；以及管理弹层里新建 / 编辑（改了内容才加版本、工具名单只换排列不加版本）/ 复制 / 删除、写不对的存不进去且配置文件原样不动、20 个的上限、工具名单（只读时去掉会修改文件的工具）、偏好的模型一旦指定就必须选定、手改成不对的角色在列表里标出来。工作流模板另外覆盖：模板里写了权限 / 沙箱 / 命令 / 模型 / 联网 / 路径这类字段整份拒绝（逐个字段名）、不认识的步骤类型与字段、新版本的格式、本机路径与疑似密钥、缺汇总 / 多个汇总 / 汇总漏了某个检查 / 确认接错位置、引用不存在或不是项目的参数、重复的标识、没被用到的参数、个数与长度上限；展开时缺参数、日期 / 选项 / 文本不合格、两项检查同一个文件夹都在建任何任务之前拒绝，文本参数带引号并附「只当作资料」的说明、项目参数只显示文件夹名、花括号的转义；模板库的版本规则（改了内容才加版、内容一样不写盘）、内置模板不能改不能删只能复制、自己的数量上限、导入重名换标识且版本从 1 开始且不覆盖、读不懂 / 有写坏的 / 来自更新版本的文件如何保留原文件并拒绝保存；用同一个模板在两个项目上各建一组互不影响，建出来的任务停用、只读规划、不联网、记着模板版本，编辑或删除模板不改已有的组，启用整组遇到被放宽权限的成员整体拒绝，运行记录带着当时的模板版本，人工确认只在整批跑完后记录、每个成员各记一份、重复点不重复记、没跑完或没设置时拒绝；检查日报里的模板标签、回复摘要 / 用时 / 命令条数、不同版本逐行标出；以及弹层里新建 / 编辑 / 复制 / 删除 / 导入 / 使用表单的各步校验，写坏的存不进去且库文件原样不动。MCP 另外覆盖：新版与旧版两条协商路径（新版不认时退回旧版、版本不支持的错误带着服务支持的版本）；stdio 的握手 / 列清单 / 调用 / 取消与超时、夹在标准输出里的非协议内容、超长的行、启动就退出和调用中途退出（带着退出原因与最后的输出）、不肯退出时先请它退再按进程组强杀；HTTP 的请求头与参数镜像、令牌只发给服务、旧版的会话与流式回应、会话过期后重连、认证失败不回退旧版、重定向不跟随、超时与取消；工具定义的解析（说明截断、参数过大丢弃、分页与缓存时间、摘要只看内容）、别名（合规的原样、不合规的换字符并加摘要、不撞名）与结果渲染（文字、图片的格式与大小、音频与二进制资源、服务报告的错误）；确认指纹（改程序 / 参数 / 环境变量 / 地址 / 令牌的键都要重新确认，改名字 / 项目 / 规则 / 超时不用，直接改 `config.toml` 同样生效）与配置校验；令牌的键指到别的密钥时服务不启动、那把密钥不会发出去；总开关与项目开放，子任务、定时任务、探索子任务、规划模式里看不到工具、调用也被拒绝，被禁止的工具不给模型；权限判断（默认每次问、本会话与始终允许绑定说明摘要、服务换了工具后重新问、禁止与越界一律拒绝、全自动不弹卡片）与审批版本跟着 MCP 设置变；调用前的再核对（审批之后被关、被改、工具变了）与调用次数上限；程序中途退出后下一次调用自动重连、手动重启与退出时的清理；设置页的状态文字、确认弹窗的内容与「确认之后又改过」、规则下拉、移除时清凭据，编辑弹窗只改自己的字段并保留当前的启用与规则、令牌和密钥只进凭据库。界面测试不真的启动服务（GPUI 测试调度器不允许别的线程唤醒界面任务），设置页对运行中服务状态的实时刷新只能手动验证。「存储满」（会话 JSONL 写入中途失败、`sync_data` 失败、`set_len` 回滚失败的回滚与后续续写，恢复版本 `.base` / 目标文件写失败清理与整批恢复中途失败）已有跨平台线程局部故障注入自动化测试（不依赖 chmod，root 下也可运行）；真实物理磁盘耗尽仍需发布前人工抽查。

### 权限、持久化与任务运行

- 自动审批仍受有效沙箱、访问目标和持久化状态约束。切换权限会取消未处理的旧审批。沙箱不可用时停止受影响的命令。命令仅继承必要变量。
- 文件修改前核对磁盘状态。受支持的 Agent 文件写入保存可恢复版本。现有文件后续发生变化时停止恢复。编辑器单独保存未保存的草稿。清理会话前先导出内容，清理数据前先备份工作目录。
- 无人值守任务默认只读，按任务开放工具联网。应用持有数据目录的调度锁，通过原子替换提交计划和运行状态。旧版高权限计划升级后暂停，用户检查并保存后才能恢复。失去调度锁的实例不运行任务。
- 会话关联已确认的模型接收方。地址变更也需要确认。模型服务测试仅使用固定短句，用户主动确认后才会发送。定时任务预算基于请求的预估输入与最大输出，与服务商实际账单可能有差异。
- 定时任务运行中即使没有未来计划，应用也保持运行，直至记录结束。系统通知需用户主动开启，通知不包含任务内容。默认保留定时会话，用户可以归档或删除。
- 逐步确认和自动编辑模式下，电脑操作按会话批准，截屏额外确认。全自动模式按设置直接执行。默认只允许指定区域，整屏权限由用户在设置中开启。定时任务和子任务不可使用电脑操作。

### 候选包验证

在临时数据目录装入 0.5.x、0.6.x 和 0.7.0 的测试副本。分别覆盖正常升级、重复启动、会话文件损坏、权限变更、调度器退出和失败恢复。核对会话、密钥设置、附件和任务，使用两个不同的临时工作区验证文件未被误删。用户自己的目录不能用作升级测试。

双架构验收需要 Apple 芯片与 Intel 上实际运行，并覆盖最低系统和电脑操作最低系统。后台冒烟使用本地模拟模型，分别让唯一一次性任务和周期任务保持流式 38 秒和 90 秒。核对响应结束、任务完成、会话正常关闭及应用退出时点。调度重复触发和写入失败用测试目录注入故障。候选包的更新源独立于官网。

### 分发中断与恢复

官网（`site/`）与 R2 / Cloudflare 发布编排脚本（`build-site.py`、`publish-site.py`、`release-site.sh`、`cloudflare.config.ts`）维护在独立的私有运营仓库中；本地预览可通过该仓库的 `publish-site.py --preview-to <新目录>` 读取当前更新源生成。生产部署会保留拟发布站点及发布前的更新源快照。官网故障时恢复对应的一组静态产物与元数据。应用故障时先暂停问题架构的更新推荐，保留既有包及其校验值，记录受影响版本和绕行方式。已安装用户通过更高版本的修复包恢复。保护升级后新增的会话和文件，迁移数据只在经过验证的副本上回演。最终用匿名请求核对线上版本与更新源。

## 9. 版本沿革与路线图

| 版本 | 内容 |
| --- | --- |
| v0.1 | 内核 + openai-chat 适配器 + 核心工具 + 权限/Seatbelt 沙箱 + JSONL 会话 + 压缩 + 技能 + 子 Agent/后台任务 + CLI + 完整 GUI（会话、聊天、审批、设置） |
| v0.2 | 会话归档、全自动模式免审批、侧栏项目可折叠、整体审查修复 |
| v0.3 | 工作台：多标签管理、文件树与代码编辑器、Git 面板与 Diff、终端面板 |
| v0.4 | 界面整理：左侧栏只放会话，文件 / Git / 会话详情搬到右侧栏并用标题栏图标切换，去掉聊天页页头与侧栏页脚的重复入口，设置页去重 |
| v0.5 | 设置改为全局前置的模态框；电脑操作：独立辅助进程 `Dajieguo Computer.app` 申请屏幕录制 / 辅助功能授权，截图 + 界面结构 + 鼠标键盘，视觉模型走截图、其他模型走界面文字 |
| v0.6 | 全局任务（新对话可不选项目）；Anthropic Messages / OpenAI Responses / Gemini 三种协议适配器；定时任务（到点开会话执行、后台常驻、登录自启）；官网改名「大结果」、十种语言、SEO 与 GEO |
| v0.7 | 对话底部指标栏（生成速度与曲线、轮次与步数、token 用量、缓存命中率、上下文占比，点开在上方看详情）；官网按浏览器语言自动切换、SEO / GEO 升级（IndexNow、更完整的结构化数据与 `llms.txt`）、重写宣传文案 |
| v0.8 | 应用改名为「大结果」：`.app`、DMG 卷名、辅助程序（`大结果 Computer.app`）与各语言 `InfoPlist.strings`；界面支持十种语言（`djg-l10n` + `l10n/`，设置里可选、默认跟随系统，目前开放简体中文和 English，安装包文件名保持 ASCII）；授权拖拽小窗；安全加固：全自动只管沙箱和工作区之内、命令环境变量白名单、写文件前核对磁盘并留可恢复的检查点、会话保存失败保护、定时任务默认只读与预算；发布前检查（`release-site.sh --check-only`）与官网快照；0.8.1：辅助程序改为复制到包外面再启动，屏幕录制授权才会认到它（见 4.9） |
| v0.9 | 会话分支、对话导出、置顶与未读管理、模型试聊及诊断摘要。0.9.1 调整了全自动模式，详见 4.4 节 |
| v0.10 | Windows 与 Linux 版：同一套代码跨平台编译（Windows 在 GitHub Actions、Linux 在 Docker），NSIS 安装程序 / zip、tar.gz / deb 与官网五个下载目标；快捷键按系统换成 Ctrl，Windows 与 Linux 暂时没有命令沙箱、电脑操作和后台常驻；非 macOS 上的更新提示（读官网的 `releases/<目标>.json`，提示去下载页）；官网下载页、帮助页和十种语言文案改成三平台（见 10 节） |
| v0.11 | 多项目工作台：项目身份与工作台状态库（4.11）；任务中心「我的工作台」跨项目看状态、审批、暂停、停止；请求级账本与成本与效率中心（预算、单价、对账导出，4.12）；检查组与检查日报、定时任务的每日预算按份额预留与模型接收方确认（4.10）；权限能力摘要与审批身份核对、改动前的恢复预检与「没有恢复点就不写」、整轮恢复、存储页（4.4）；首次使用引导与离线演示（4.13）；补上 LICENSE / NOTICE、持续集成工作流与更多故障回归（8 节） |
| v0.12 | 十二项工作台专业能力（通知中心、批量导出、整轮审查、项目模型偏好、上下文管理、项目记忆、子任务角色、工作流模板、任务路由、多模型比较、Worktree 隔离、MCP 外部工具）全部落地；我的工作台新增 LLM 调用、延迟、首 Token 与趋势看板；大 `AGENTS.md` 阈值提醒与交互优化 |
| **v0.13 – v0.21** | 办公模式与纯 Rust 原生办公文档工具（读写 Word/Excel/PPT/CSV、读取和预览 PDF）及免密钥网页搜索；内置 WebView 浏览器与批处理工具；路由组与多 API Key 账号轮换及故障转移、隐私脱敏、透明监控；旁白提问（`/btw`）；四档工具模式（完整/纯编程/极简 Pi/纯对话）与上下文效率优化；从 Codex / Claude Code / OpenCode / Gemini CLI 一键导入 API（敏感请求头进凭据库）；可靠性加固（会话修复并发校验与版本备份、删除同步清理全文索引与备份、旁白跨会话隔离、复读中止状态区分 `FinishReason::LoopAborted`、CLI 审查含未跟踪文件） |

三个阶段依次验收独立工程无人值守交付、跨入口一致性、可验证的交付与恢复。

### 接口兼容与稳定边界

| 层级 | 接口与数据格式 | 兼容承诺 |
| --- | --- | --- |
| **稳定（Stable）** | `djg run --json` 机器字段（`type`、`status`、`session_id`、`delta`）、配置分片 TOML 与旧版 `config.toml`、会话 JSONL 事件日志 | 机器字段与落盘键名只增不删；未知可选字段可忽略，中英文环境下机器值保持一致 |
| **预览（Preview）** | `djg-protocol`（驱动协议 `VERSION = 1.0`、客户端协议 `CLIENT_VERSION = 1.0`、`WireRevision`）、`djg-sdk`（`Client`、`run_unattended_and_verify`、`shipping` 夹具）、`HarnessProfile` v1、`djg serve` stdio | 主版本不同直接拒绝，次版本仅追加；`HarnessProfile` 拒绝未知字段防止静默提权；外部工程与历史样本验证后再升为稳定 |
| **实验（Experimental）** | `AgentDriver` 自定义回合扩展、运行监控脱敏摘要与导出结构 | 可在预览期内根据真实接入反馈调整，变更需同步样本测试与设计文档 |
| **内部（Internal）** | `djg-core` 内部调度/压缩实现、`djg-plugins` 具体适配器/工具/存储内部类型、`djg-app` GPUI 视图状态 | 不对外部调用方做跨版本源码兼容承诺 |

## 10. 分发、更新与官网

官网上有五个下载目标：`macos-arm64`、`macos-x64`、`windows-x64`、`linux-x64`、`linux-arm64`（官网与发布编排脚本维护在独立私有运营仓库）。同一套代码，各平台分别编译、打包：

- **macOS 安装包**：`scripts/macos/build.sh` 编译，`scripts/macos/package.sh` 组装 `大结果.app`（图标、`licenses.html`、Info.plist 与十种语言的 `InfoPlist.strings`——系统弹窗、Dock、访达里按系统语言显示「大结果 / Dajieguo」，由 `scripts/l10n.py plist` 生成，以及 `Contents/Helpers/大结果 Computer.app`——电脑操作辅助程序，模板 `packaging/macos/Helper-Info.plist`，最低 macOS 13，`build.sh` 一并编译）、先给辅助程序再给主程序用同一个 Developer ID 签名（加固运行时，由里到外）、公证并盖章，产出 `Dajieguo-<版本>-macos-<arm64|x64>.dmg`（安装包文件名刻意保持 ASCII——它同时是下载网址与 Sparkle 更新源里的地址，`scripts/lib/common.sh` 的 `PACKAGE_NAME` 可改但需先验证发布链路）；加 `--sparkle` 会嵌入 Sparkle，并额外产出更新用的 `.zip` 与同名 `.html` 更新说明。签名与公证凭据只走环境变量（`APPLE_*`），见 `package.sh --help`。
- **Windows 安装包**：只能在 GitHub Actions 的 `windows-latest` 上编译——GPUI 在 Windows 上要用 Windows SDK 里的 `fxc.exe` 编着色器，Mac 和 Linux 上出不了可发布的包（`cargo xwin check` 能在 Mac 上做类型检查）。`.github/workflows/windows.yml`（支持手动触发 `workflow_dispatch` 及被 `release.yml` 通过 `workflow_call` 复用）依次：检查版本号 → `cargo build --release --locked -p djg-app -p djg-cli` → `cargo test --workspace`（失败就整个运行失败）→ `cargo-about` 生成许可清单 → 装 NSIS → `scripts/windows/package.sh` 打包 → 把装好的程序真的跑一遍（静默安装、启动并截图——系统语言和简体中文各一次、卸载）；产物 `windows-x64`（`Dajieguo-<版本>-windows-x64-setup.exe` 与 `.zip`）和 `windows-smoke`（截图与日志）。安装程序（`packaging/windows/installer.nsi`）装给当前用户：`RequestExecutionLevel user`、`%LOCALAPPDATA%\Programs\Dajieguo`、HKCU 的卸载项，开始菜单快捷方式的名字随安装时的界面语言（简体中文「大结果」、繁体「大結果」，其余「Dajieguo」）；zip 是免安装版。`crates/djg-app/build.rs` 用 `winresource` 嵌图标和版本信息，程序用 `windows_subsystem = "windows"`；**不要再嵌应用清单**：GPUI 默认已经嵌了一份（高分屏逐显示器缩放、Windows 10 兼容声明、通用控件 6.0），再嵌一份会在链接时报 `CVT1100 duplicate resource MANIFEST`。`scripts/windows/ci.sh` 为当前提交（必须就是 `origin/main` 的最新提交）找到已成功的运行（已经在跑的就等它，都没有才触发一次并等待），把 `windows-x64` 下载到 `dist/`。安装包暂未做代码签名：SmartScreen 会提示，官网下载页写了处理方法并列出 SHA-256。
- **Linux 安装包**：`scripts/linux/build.sh` 在 Docker（`scripts/linux/Dockerfile`，Ubuntu 22.04、glibc 2.35：在老系统上编出的程序，比它新的发行版都能跑）里编出 `dajieguo` 与 `djg`，本机架构与目标不同时 Docker 用模拟运行，会慢；`scripts/linux/package.sh` 在同一镜像里打成 `Dajieguo-<版本>-linux-<x64|arm64>.tar.gz`（`bin/`、`install.sh`、`.desktop`、各尺寸图标、`licenses.html`；`./install.sh` 装到 `~/.local`，或 `--prefix`，装好后在 `share/dajieguo/uninstall.sh` 留一份卸载脚本）和 `.deb`（`Depends: libc6 (>= 2.35), libgcc-s1, libxcb1, libxkbcommon0, libxkbcommon-x11-0`，打包要用 `dpkg-deb`，所以也在容器里做）。运行时要支持 Vulkan 的显卡驱动（Mesa 的软件渲染也行，只是慢）和 X11 或 Wayland。同样暂未签名。
- **自动更新（macOS）**：Sparkle 2.9.0，应用在 `updates.rs` 里用 `dlopen` + `objc2` 加载 `Contents/Frameworks/Sparkle.framework`。`SUFeedURL` 是 `https://dajieguo.dev/releases/appcast-<架构>.xml`（源文件由 GitHub Releases 发布，经 Cloudflare Worker `dajieguo-releases` 转发），更新包用 EdDSA 签名，公钥在 `packaging/macos/sparkle-public-key.txt`（打包时写进 Info.plist 的 `SUPublicEDKey`）。私钥在发布机的钥匙串里（账号 `com.xwzy.dajieguo`），GitHub Actions 自动生成 appcast 时也可通过 `SPARKLE_PRIVATE_KEY` secret 经 stdin 传入，丢了就再也发不出老用户接受的更新，务必备份：`generate_keys --account com.xwzy.dajieguo -x <文件>`。`cargo run` 的开发版没有 Sparkle，「检查更新」只会打开下载页。
- **更新提示（Windows、Linux）**：没有 Sparkle，应用只负责「告诉你有新版本」。`djg_plugins::update_feed` 读 `https://dajieguo.dev/releases/<目标>.json`（`windows-x64`、`linux-x64`、`linux-arm64`，由 GitHub Releases 发布并经 `dajieguo-releases` Worker 转发），启动时查一次、之后每 24 小时一次（`config.toml` 的 `auto_check_updates`，默认开，设置 → 关于里可以关，也可以手动检查；已经提示过的版本记在 `notified_update`，不重复打扰）。发现更高的版本就弹窗问要不要打开下载页，装上新版就是升级；应用自己不下载、不安装。入口在 `crates/djg-app/src/updates.rs`（macOS 与其余系统各一套实现）。
- **下载、GitHub Releases 与 Cloudflare 转发**：软件更新源与安装包统一发布在 **GitHub Releases**（`dajieguo-dev/dajieguo`），同时通过 Cloudflare Worker `dajieguo-releases`（代码在 `packaging/release-proxy/`，使用 `cf deploy` 部署）保持原有域名不变：
  - `dajieguo.dev/releases/<file>`（及 `www.`）对白名单元数据（5 个 `<目标>.json`、`appcast-arm64.xml`、`appcast-x64.xml`、`SHA256SUMS.txt`）代理最新 GitHub 正式 Release（以 `200` 返回避免浏览器 CORS 限制，并校验内容与该 tag 版本一致）；GitHub latest 存在但附件缺失/异常/版本不符时返回 `503` 而不回退旧站旧版清单，仅在解析不到 GitHub latest 时回退 `dajieguo-site` Service Binding；
  - `dajieguo.dev/download/<目标>`（及 `www.`）由 Cloudflare Worker 服务端拉取最新 GitHub Release 对应安装包并流式回传 `200`/`206`（支持 Range，不跳转到 GitHub；Linux 的 deb 在 `/download/linux-<架构>-deb`），已知 tag 但附件缺失时返回 `503`，仅解析不到正式 tag 时回退 `dajieguo-site`；`/download` HTML 下载页本身不受影响；
  - `download.dajieguo.dev/dajieguo/<版本>/<文件>` 在 GitHub Release `v<版本>` 存在对应附件时由 Cloudflare 流式代理返回 `200`/`206`，否则回退原有 R2 桶以兼容旧版本；`download.dajieguo.dev/latest/<文件>` 同样由 Cloudflare 流式代理最新 GitHub Release 对应附件。
  响应头 `X-Release-Source` 标识来源（`github`、`origin-fallback`、`r2-fallback`）。
- **发布**：在本仓改好根 `Cargo.toml` 的版本号，写好 `packaging/release-notes/<版本>.html`，提交并推到 `origin/main`（Windows 版在 GitHub Actions 上编译，只认已经推上去的提交）。推送 `v<版本>` tag 会触发 `.github/workflows/release.yml`：preflight 强制校验 `SPARKLE_PRIVATE_KEY` 与 Apple 签名/公证凭据并检查目标提交 CI 全绿，构建后用 `sign_update` 为两个 Mac 架构的 zip 生成 edSignature，由 `scripts/generate-release-feeds.py --require-complete` 生成五份 `<目标>.json` 与两份 `appcast-<架构>.xml`，连同 `SHA256SUMS.txt` 先上传到草稿 Release、回下载交叉验收一致后最后才发布（`--draft=false`），发布后匿名执行 `scripts/verify_release.py --online` 验收 latest、五 JSON、两 appcast 与七个下载入口。
- **官网的多语言、SEO 与 GEO**：软件的中文名是「大结果」（英文 / 拼音名 Dajieguo），官网十种语言：简体中文（根路径 `/`）、`/en/`、`/zh-tw/`、`/ja/`、`/ko/`、`/es/`、`/fr/`、`/de/`、`/pt-br/`、`/ru/`（页面模板、文案与生成器维护在独立私有运营仓库中）。应用界面也支持同样的十种语言：`crates/djg-l10n` 是小内核（十种语言的表、系统语言检测、`t!` 宏），简体中文原文写在代码里，`l10n/<语言>.json` 是「原文 → 译文」对照表、编译时嵌进程序，缺译文时回退原文；`scripts/l10n.py` 负责 rewrite（把中文字串包进 `t!`）、check（自检缺译与占位符）、merge（合并翻译）、plist（生成 `.app` 里各语言的 `InfoPlist.strings`，Dock、访达、系统授权弹窗按系统语言显示「大结果 / Dajieguo」和授权说明）。设置 → 通用里可选语言（默认 `ui.locale = "auto"` 跟随系统），改完立刻生效；辅助进程由主程序用 `--locale` 告知。
  - SEO：每页独立的 `title` / `description` / canonical、`hreflang`（含 `x-default` → 英文）、Open Graph 与 Twitter 卡片（每种语言一张 1200×630 分享图）、JSON-LD（`WebSite`、`SoftwareApplication`、`WebPage` + `BreadcrumbList`，首页另有 `FAQPage`）、站点地图（多语言页面、`/licenses` 和 `/updates/` 下的版本记录页；多语言页面带 `xhtml:link` 备用语言）、语言切换菜单。
  - 语言自动切换（`site/assets/lang.js`，放在 `<head>` 里同步执行，页面画出来之前就切好）：先看你自己选过的语言（点过语言菜单或提示条里的链接，记在 `localStorage` 的 `djg-lang`），没有就取 `navigator.languages` 里第一个本站有的语言（中文按繁简分，`pt` 归巴西葡语），浏览器的语言本站都没有时，只在根地址（简体中文）上改去英文、别的页面原样不动。搜索引擎与各类爬虫（按 User-Agent）和自动化浏览器（`navigator.webdriver`）不切换，永远看到页面本身；切换保留查询串与锚点，用 `location.replace`，不在历史里留一条。按浏览器语言切过去之后，页面底部提示一句并给一个改回去的链接（原来的语言只在这个标签页的 `sessionStorage` 的 `djg-from` 里留到提示出现为止）；按你自己的选择切的不提示。这两个键只存在浏览器里、不会发往任何地方，隐私说明里写明了。
  - GEO（让 AI 助手和 AI 搜索说得准）：`/llms.txt`（简要）与 `/llms-full.txt`（完整，含定义、能力、边界、下载与校验方法）；`robots.txt` 明确允许常见的 AI 爬虫与搜索爬虫，只拦 `/releases/`；FAQ 里写明「大结果 = Dajieguo」这个实体对应关系；发布时把最新版本号、各安装包大小、SHA-256 与下载地址直接写进静态 HTML，不跑脚本的爬虫也读得到。`site/assets/site.js` 只负责把下载信息刷新到线上的最新版本、推荐芯片版本。
  - IndexNow 与上线核对流程由独立私有运营仓库维护（相关密钥文件与生成脚本不在开源主仓中）。
