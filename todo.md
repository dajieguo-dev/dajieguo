# 大结果 · 未来 90 天开发清单

对应[开源路线图](docs/roadmap.md)的首个季度。以 `485f887` 为规划基线，D1 为实际启动日。以下均为待办，新增命令、文件和 API 是拟议交付物。现有模块用链接标出。每项完成时勾选并附 PR、测试或复现记录。

**季度目标**：外部开发者在独立工程里启动 Agent，通过编辑器或脚本审批一次真实修改，替换决策驱动，再用同一套离线任务验证效果。桌面用户能在 [Harness 运行监控面板](docs/roadmap.md#harness-monitor)定位当前步骤、等待对象与失败原因。全程可在临时目录完成，无需登录、模型密钥或触碰真实项目。

| 优先级 | 排期规则 |
| --- | --- |
| P0 | 对应里程碑的必过项。优先修复不兼容、越权、数据泄漏和重复执行 |
| P1 | 本季度计划交付。若延期，记录未满足的验收项及影响，不计入已支持能力 |
| P2 | P0、P1 通过后再启动的探索，不阻塞季度验收 |

| 检查点 | 必须能现场演示 | 建议保留的证据 |
| --- | --- | --- |
| D30 | 独立 Rust 程序用脚本模型运行、取消、替换组件，旧协议样本仍可读。运行中打开面板定位待审批项 | 独立工程、依赖树、兼容性测试结果、面板状态截图 |
| D60 | 通过 stdio 完成创建、拒绝、批准、取消和重连补读。通过 ACP 测试客户端跑通同一审批。在桌面端定位模型退避、工具等待与子任务阻塞 | 对话报文样本、文件前后摘要、断线和过期请求测试、并行时间线 |
| D90 | 在 Zed 和独立 TypeScript 客户端完成真实文件演示，按 Profile 切换两种驱动并比较离线结果。用面板解释费用与上下文变化 | 编辑器复现步骤、两份评测报告、三平台测试矩阵、监控隐私与性能报告 |

主线为 T02 → T04 → T06 → T11 → T12 → T13 → T14 → T18 → T21。配置与评测可在 SDK 和协议样本确定后并行推进。监控单独编号，依次交付[实时状态](#harness-tasks)、[排障时间线](#harness-timeline)和[诊断验收](#harness-acceptance)。桌面直接使用本机引擎，无需启动 `djg serve`。

## D1–D30 · 可嵌入内核与协议基线

### D1–D7 · 先固定兼容边界

- [ ] **T01 · P0 · 修正开发者入口**（无依赖）
  - 修改 [英文 README](README.md)、[中文 README](README.zh-CN.md)、[插件指南](docs/plugin-development.md)和[设计文档](docs/design.md)的现状描述。列出 `djg-protocol`，区分已发布版本和 main。核对旧计划链接，单独跟踪社区插件仓库同步。
  - **验收**：两个 README 均能到达路线图、贡献指南和可运行示例。用隔离目录运行 `djg plugins list`，文档与四个随包附加插件一致。新手路径不再要求安装已退役的 Codex、DSH、Pi 工作流。保留历史发布说明。

- [ ] **T02 · P0 · 划分公共接口与版本承诺**（无依赖）
  - 盘点 [core 导出](crates/djg-core/src/lib.rs)、[协议版本](crates/djg-protocol/src/lib.rs)、[驱动消息](crates/djg-protocol/src/driver.rs)和 [Wasm 运行时](crates/djg-plugins/src/community/runtime.rs)。列出稳定、预览、实验、内部四级表，明确客户端协议与驱动协议的独立版本。
  - **验收**：为新增可选字段、未知动作、未知方法、主版本冲突、次版本超前各给一组输入与预期。明确新增 Rust 枚举成员和落盘字段的迁移处理。已有 `djg_core` 重导出继续可编译。

- [x] **T03 · P0 · 建立跨版本消息样本**（依赖 T02）
  - 已在 [compat_samples.rs](crates/djg-protocol/tests/compat_samples.rs) 新增跨版本样本测试，覆盖 `ProtocolVersion` 主/次版本协商、`ToolCall` 合法与截断参数往返、`FinishReason` 全部稳定枚举值、`ToolIdentity` / `ToolCapabilities`、驱动 `Transition` 与未知动作拒绝。
  - 验证：`cargo test -p djg-protocol` 全过（2 unit + 4 样本测试）。

### D8–D20 · 提供最小 Rust SDK

- [x] **T04 · P0 · 建立轻量 SDK 入口**（依赖 T02）
  - 已在 [Cargo.toml](Cargo.toml) 新增 [djg-sdk](crates/djg-sdk/Cargo.toml) / [lib.rs](crates/djg-sdk/src/lib.rs)，提供 `minimal_builder` 与封装的 `Client`（`subscribe`、`new_session`、`send_text`、`send_message`、`run_snapshot`、`run_diagnostics`、`control`、`cancel_run`），离线 `MemoryStore` + `ScriptedAdapter` 单测通过。
  - 验证：`cargo test -p djg-sdk --no-default-features` 通过；`cargo tree -p djg-sdk --no-default-features -e normal` 不含 `gpui`、`office_oxide`、`djg-computer`、`djg-plugins`。

- [x] **T05 · P0 · 封装会话、事件、取消和结果**（依赖 T04）
  - 已在 [djg-sdk/src/lib.rs](crates/djg-sdk/src/lib.rs) 封装 `RunOutcome` 与 `Client::run_text`（先订阅再发送，按 `session_id` 匹配 `TurnFinished` 与 `LoopAborted`），以及 `run_snapshot`、`control`、`cancel_run`。
  - 验证：`cargo test -p djg-sdk --no-default-features` 全过（2/2，含两个并发会话隔离获取各自终态）。

- [ ] **T06 · P0 · 复用宿主权限和请求账本**（依赖 T04）
  - 对照 [boot_with_plugins](crates/djg-plugins/src/boot.rs)、[权限扩展](crates/djg-plugins/src/permission/extension.rs)和[请求账本接口](crates/djg-core/src/billing.rs)。最小示例只开放测试工具。完整模式由宿主最终绑定审批和账本，扩展只能收窄权限。
  - **验收**：对同一受控工具执行拒绝、允许一次、预算不足、工具定义变更四例。拒绝与旧身份产生零次写入；一次批准只写一次；预算不足时模型调用计数为零。通过带测试账本的宿主核对预留、结算与取消释放，不能以无账本的离线演示替代。

- [ ] **T07 · P0 · 验证外部项目接入**（依赖 T05、T06）
  - 在 [examples](examples/README.md) 增加最小 Agent、替换工具和替换驱动示例。复用[插件测试](crates/djg-plugins/tests/plugins.rs)里的替换方式。测试时将示例复制到 workspace 外的临时目录，用本地路径或固定提交引用 SDK。
  - **验收**：独立 Cargo 工程不继承主仓库 workspace 配置，不访问私有模块。分别替换模型、工具、驱动和存储后断言实际行为发生变化。依赖已缓存的环境中按文档 10 分钟内完成首轮，记录实测耗时。

### D21–D30 · 确定客户端契约与离线测试环境

- [x] **T08 · P0 · 定义客户端消息与事件投影**（依赖 T03、T05）
  - 已新增 [djg-protocol/src/client.rs](crates/djg-protocol/src/client.rs) 并在 [lib.rs](crates/djg-protocol/src/lib.rs) 导出，独立定义 `CLIENT_VERSION`、`WireRevision`（十进制字符串，大于 JS 安全整数无损往返）、`ClientRequest`、`ClientResponse`、`ClientNotification`、`ClientError` / `ClientErrorCode`。
  - 验证：`cargo test --locked -p djg-protocol` 全过（4 unit + 4 样本测试，覆盖 `> 2^53` 修订号往返与敏感字段排除）。

- [ ] **T09 · P0 · 建立共用离线测试场景**（依赖 T05、T06）
  - 参考[离线演示](crates/djg-plugins/src/demo.rs)、[驱动测试](crates/djg-core/tests/driver.rs)和[模型回放](crates/djg-plugins/tests/provider_replay.rs)，构造脚本模型、临时文件、可暂停工具和调用计数器。提供稳定的等待点，避免依赖固定睡眠。
  - **验收**：可稳定触发拒绝、重试批准、流重置、工具身份变更、取消、预算耗尽和模型失败。连续运行三次，文件摘要、终态和调用次数一致。测试结束清理临时数据。

- [ ] **T10 · P1 · 验证包发布和升级路径**（依赖 T07）
  - 核对 [Cargo.toml](Cargo.toml) 的 `publish = false`、内部路径依赖、版本继承和许可证。列出 SDK 所需的最小包集合、发布顺序、打包资源和旧 API 迁移示例。
  - **验收**：在临时副本或本地测试注册表验证包内容和下游解析，外部示例能从打包产物编译。记录阻塞项和固定 Git 版本的预览用法。本任务不向公共注册表发布包。

<a id="harness-tasks"></a>

### D1–D30 · Harness 监控一：当前在做什么

- [x] **H01 · P0 · 定义运行诊断快照和活动编号**（依赖 T02）
  - 已在 [diagnostics.rs](crates/djg-core/src/diagnostics.rs) 增加只读诊断类型（`ActivityKey`、`DataSource`、`MonitorPhase`、`WaitTarget`、`ActivityKind`、`ActivityState`、`MonitorActivity`、`RunDiagnosticSnapshot` 与 `classify_phase`），经 [lib.rs](crates/djg-core/src/lib.rs) 导出。
  - 验证：`cargo test --locked -p djg-core --lib diagnostics` 通过（4/4，覆盖状态分类、跨会话/跨运行隔离、`Reset` 与有界裁剪）。

- [x] **H02 · P0 · 实现中途接入与有界增量更新**（依赖 H01）
  - 已在 [diagnostics.rs](crates/djg-core/src/diagnostics.rs) 实现 `DiagnosticTracker`（快照基准对齐、按 `seq` 去重、跨运行隔离、`Reset` 仅清当前步临时统计、有界缓冲与 `Gap` 标记），并在 [harness/mod.rs](crates/djg-core/src/harness/mod.rs) 提供 `Harness::run_diagnostics`。
  - 验证：`djg-core` 单测覆盖边界序号去重、迟到增量隔离与缓冲裁剪。

- [x] **H03 · P0 · 加入右侧运行监控标签与状态摘要**（依赖 H02、T09）
  - 已新增 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs)，接入 [tabs.rs](crates/djg-app/src/tabs.rs)、[workbench.rs](crates/djg-app/src/workbench.rs)、[rightpanel.rs](crates/djg-app/src/rightpanel.rs)、[model.rs](crates/djg-app/src/model.rs)、[kit.rs](crates/djg-app/src/kit.rs)，并从[指标栏](crates/djg-app/src/metrics.rs)、[会话详情](crates/djg-app/src/sessionpanel.rs)、[任务中心](crates/djg-app/src/task_center.rs) 打开（跟随 / 固定本轮，单例复用，办公模式默认折叠技术详情）。
  - 验证：`cargo check --locked -p djg-app`（0 警告）与 `python3 -B scripts/l10n.py check --released`（4865 条全过）。

## D31–D60 · 双向控制和 ACP

### D31–D45 · 先跑通一次受控执行

- [ ] **T11 · P0 · 分离无界面宿主启动路径**（依赖 T06、T08、T09）
  - 从 [CLI main](crates/djg-cli/src/main.rs) 和 [boot.rs](crates/djg-plugins/src/boot.rs) 提取服务入口共用的启动与关闭逻辑。明确工作区、可见会话、模型接收方和服务生命周期。保留现有 `doctor`、`demo` 等提前返回路径。
  - **验收**：未初始化时不会运行工具或启动可选外部服务。会话枚举和读取限于授权范围，越界路径和跨工作区 ID 均被拒绝。继续会话时切换历史接收方仍要求明确确认。退出时只清理当前进程管理的资源。

- [x] **T12 · P0 · 实现 djg serve --stdio**（依赖 T11）
  - 已新增 [crates/djg-cli/src/serve.rs](crates/djg-cli/src/serve.rs) 并在 [main.rs](crates/djg-cli/src/main.rs) 接入 `djg serve --stdio`（启动前提前返回，不开任何网络端口），支持 `initialize` 能力与版本协商、`ping`、`shutdown`，限制单行上限 1 MiB，拒绝畸形 JSON / 超长消息 / 重复初始化 / 未知方法且错误不泄漏请求正文。
  - 验证：`cargo test -p djg-cli` 全过（4 unit + 5 onboarding）；会话/运行/审批/订阅接线见后续 T13–T15。

- [ ] **T13 · P0 · 实现会话与运行生命周期**（依赖 T12）
  - 映射 `session/create`、`session/list`、`session/resume`、`run/start`、`run/cancel` 到 [Harness](crates/djg-core/src/harness/mod.rs)。使用 `RunTarget` 绑定根会话、运行编号与修订号，保留 [ControlResult](crates/djg-core/src/control.rs) 的差异。
  - **验收**：并发会话不串流。上一轮的取消不能停止新一轮；其他进程持有的任务只读；重复取消无额外副作用。每次接受的运行恰有一个终态，执行中断不会被展示为成功。

- [ ] **T14 · P0 · 接入审批和提问往返**（依赖 T13）
  - 对接 `pending_interactions`、`resolve_approval_checked`、`resolve_question_checked`。宿主保存 [InteractionGuard](crates/djg-core/src/interaction.rs) 与连接的对应关系。将拒绝、允许一次和取消提问分别映射。
  - **验收**：先拒绝后文件逐字节不变，再提议并批准后只修改一次。跨会话、重复、过期和权限变更后的响应不会执行工具。等待审批时关闭输入，未决写入不会自动获准，进程可退出。

### D46–D60 · 重连与编辑器协议

- [ ] **T15 · P0 · 支持历史补读与实时订阅**（依赖 T13）
  - 实现 `event/subscribe`，按 `session_id + seq` 补读[已提交事件](crates/djg-plugins/src/store_jsonl.rs)。处理订阅与历史读取之间的竞争。临时文本、进度、`reset` 与已提交记录分开传递。慢消费者有界排队。
  - **验收**：从第 N 条重连，N 后已提交记录不重不漏；补读期间新写入一条也能收到。无效游标返回明确错误或要求重建视图。重启 stdio 进程后能读取历史，不重跑工具，不声称恢复了内存中的驱动。

- [ ] **T16 · P1 · 增加暂停、继续与执行中引导**（依赖 T13、T15）
  - 复用 [RunAction](crates/djg-core/src/control.rs) 实现 `run/pause` 与 `run/resume`，区分请求暂停与实际暂停。[SendMode](crates/djg-core/src/settings.rs) 现有排队和打断两种语义。为 `run/steer` 单独设计绑定当前运行的用户输入，保留用户来源。
  - **验收**：正在执行的工具完成后不再派发下一步，继续后只执行一次。引导在下一步生效，不作为系统通知注入，不消费下一轮排队消息。陈旧目标或不支持的任务返回明确结果。

- [ ] **T17 · P0 · 生成 TypeScript 消息类型**（依赖 T08、T12）
  - 由客户端契约生成或校验 Schema 和 TS 数据类型。共享 T03、T08 样本，固定生成工具版本。在 [CI](.github/workflows/ci.yml) 中加入生成差异检查。
  - **验收**：重新生成无差异。TS 可读写所有稳定样本，正确保留修订号、空值和未知可选字段。破坏性字段变更会使兼容性测试失败。

- [ ] **T18 · P0 · 实现 djg acp 最小适配器**（依赖 T14、T15）
  - 采用 [ACP Rust SDK](https://github.com/agentclientprotocol/rust-sdk) 的稳定 v1，复用 T11 的宿主逻辑，映射初始化、新会话、提示、文本与工具更新、权限请求、取消。仅声明实际实现的能力。
  - **验收**：测试客户端能在临时项目完成一次拒绝、允许一次和取消。客户端不支持某项能力时不自动放宽授权。取消后无后续写入或悬挂审批；客户端提供的外部服务未经授权不会自动运行。

- [ ] **T19 · P0 · 建立跨入口一致性测试**（依赖 T14、T15、T18）
  - 对 CLI、完整 SDK 宿主、stdio 和 ACP 运行相同的 T09 场景。比较文件摘要、工具次数、审批结论、请求账本和终态。保留 [run_control](crates/djg-core/tests/run_control.rs) 与 [plugins](crates/djg-plugins/tests/plugins.rs) 回归。
  - **验收**：同策略下拒绝、取消、超预算和工具身份变更的实际效果一致。现有 `run --json` 输出样本兼容。交互能力缺失时应拒绝或返回不支持，不能默许执行。

<a id="harness-timeline"></a>

### D31–D60 · Harness 监控二：为什么还没继续

- [x] **H04 · P0 · 记录驱动动作、模型尝试与退避**（依赖 H02、T09）
  - 已在 [diagnostics.rs](crates/djg-core/src/diagnostics.rs) / [event.rs](crates/djg-core/src/event.rs) 新增低频 `LiveEvent::Diagnostic(DiagnosticEvent)`，在 [agent.rs](crates/djg-core/src/agent.rs) 的 `stream_once` 与重试退避处发出 `ModelAttemptStarted`、`ModelFirstChunk`、`ModelAttemptEnded`、`BackoffStarted`（不含提示正文或错误消息文本）。
  - 验证：`cargo test --locked -p djg-core --lib diagnostics`（5/5）与 `--test driver --test run_control` 全过。

- [x] **H05 · P0 · 拆分工具耗时与阻塞关系**（依赖 H02、T09）
  - 已在 [dispatch.rs](crates/djg-core/src/agent/dispatch.rs) 发出 `ToolDispatched`、`ToolExecuted`、`ToolWaiting`（区分 `ConcurrencyLimit`、`ExclusiveBarrier`、`OrderCommit { blocker_call_id }`、`Hook`）和 `ToolCommitted`，将 `exec_ms` 与 `wait_commit_ms` 分开记录。
  - 验证：`tracker_separates_model_attempts_backoff_and_tool_wait_commit` 单测验证 #2 等 #1 提交与两段耗时拆分；`djg-core` 回归全过。

- [x] **H06 · P0 · 渲染时间线、模型请求和工具子树**（依赖 H03、H04、H05）
  - 已将 [Model::diagnostics](crates/djg-app/src/model.rs) 接到低频诊断事件与会话事件（独立于聊天卡片可见性），并升级 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs) 渲染活动时间线、状态筛选（全部/未完成/异常）、暂停/继续跟随（只冻结视图并提示新增条数）、模型首块耗时及工具执行/待提交两段耗时与阻塞原因。
  - 验证：`cargo check --locked -p djg-app` 与 `python3 -B scripts/l10n.py check --released` 通过。

- [x] **H07 · P0 · 将等待原因连接到已有操作**（依赖 H06）
  - 已在 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs) 接入 `RunTarget` + `expected_revision` 的暂停/继续/停止控制（冻结、只读、历史或无活跃 `run_id` 时自动禁用），按需打开 `TabKind::NetworkMonitor`（不自动开启记录），并提供待审批/提问会话定位按钮。
  - 验证：`cargo check --locked -p djg-app` 通过。

## D61–D90 · 真实接入、可组合驱动和效果评测

### D61–D72 · 验证外部用户的工作流

- [ ] **T20 · P0 · 交付独立 TypeScript 客户端示例**（依赖 T14、T15、T17）
  - 从独立 Node 工程启动 `djg serve --stdio`，实现事件迭代、审批、取消、进程退出和历史补读。提供锁文件、启动命令及测试用脚本模型。
  - **验收**：外部工程不导入 Rust 源文件。一次测试覆盖创建、拒绝、再批准、取消下一轮、重新启动和补读。标准错误输出不影响解析，异常退出后无孤儿进程。

- [ ] **T21 · P0 · Zed 真实编辑器验收**（依赖 T18、T19）
  - 按 [Zed 自定义 Agent](https://zed.dev/docs/ai/external-agents) 提供可复制配置，在隔离的临时项目和测试配置中运行。记录编辑器、系统、二进制版本及各能力的支持情况。
  - **验收**：从编辑器发起任务，查看工具信息，拒绝并核对原文件，再允许一次并查看 Diff，最后取消新任务。保存不含私有数据的操作记录。没有真实编辑器证据时标为待验证；目录上架单独评估。

- [x] **T22 · P0 · 定义 Harness Profile 的最小格式**（依赖 T02、T06）
  - 已新增 [crates/djg-core/src/harness_profile.rs](crates/djg-core/src/harness_profile.rs)（与 `ModelProfile` / `template.rs` 独立），支持 `version`、`name`、`driver`、`allow_tools` / `deny_tools` / `confirm_tools`、`max_steps`、`max_parallel_tools`，启用 `deny_unknown_fields`，内置 `minimal`、`reviewer`、`plan-execute-verify` 三份预设及 `validate` / `allows_tool` / `intersect`。
  - 验证：`cargo test --locked -p djg-core --lib harness_profile` 全过（3/3）；TOML 入口与 `djg run --profile` 接线见后续 T23。

- [x] **T23 · P0 · 把 Profile 接到运行入口**（依赖 T22、T11）
  - 已新增 [crates/djg-cli/src/profile_cli.rs](crates/djg-cli/src/profile_cli.rs) 并在 [main.rs](crates/djg-cli/src/main.rs) 接入 `djg run --profile <名称或路径>` 与只读 `--preview-profile`，复用 `ToolRules` 与 CLI 参数取交集/并集（空交集返回 `Some(空集)` 禁用全部工具，不写回用户默认设置）。
  - 验证：`cargo test -p djg-cli` 全过（6 unit + 5 onboarding）与 `python3 -B scripts/l10n.py check --released`（4901 条全过）。

### D73–D84 · 驱动与可验证评测

- [ ] **T24 · P0 · 实现两个行为不同的示例驱动**（依赖 T07、T09、T23）
  - 基于 [AgentDriver](crates/djg-protocol/src/driver.rs) 和[宿主适配](crates/djg-core/src/agent/driver.rs)实现只读审查与规划、执行、验证两种流程。保留内置默认循环作为对照。验证步骤使用可观察的工具结果。
  - **验收**：同一任务下审查驱动只给建议，执行驱动经审批修改后调用验证器。验证失败时最多修复一次，再失败给出明确未通过结果。驱动异常、非法动作、步数耗尽和取消不会留下未结算调用。

- [ ] **T25 · P0 · 定义离线任务与验证结果格式**（依赖 T09）
  - 在 [benchmarks](benchmarks/README.md) 下新增任务目录，定义初始文件、输入、脚本响应、允许操作、期望终态、验证器和数据版本。保留 [strategy-bench](benchmarks/strategy-bench/src/lib.rs) 的原有六组实验。
  - **验收**：至少八例，覆盖边界错误修复、拒绝写入、只读审查、预算耗尽、工具变更、审批中取消、流重置和模型误报成功。每例有独立断言；故意保留错误文件时，即使文本声称成功也判失败。

- [ ] **T26 · P0 · 提供 djg eval run 和 compare**（依赖 T24、T25）
  - 在 [CLI](crates/djg-cli/src/main.rs) 增加离线评测入口。每次试验独立创建工作区，输出任务与配置版本、执行状态、验证结果、工具次数、请求次数、耗时和可用的成本数据。区分适用与不适用的任务。
  - **验收**：两个驱动运行同一任务集，各重复三次。确定性结果一致，耗时单独展示。报告分列成功、失败、未验证、跳过及原因，注明分母；无单价时费用显示未知。验证失败返回非零退出码，不能覆盖已有基线。

- [ ] **T27 · P1 · 验证中断恢复边界**（依赖 T15、T25）
  - 对照 [DriverRun](crates/djg-core/src/agent/driver.rs)、[会话存储](crates/djg-plugins/src/store_jsonl.rs)和[文件恢复点](crates/djg-plugins/src/checkpoint.rs)。使用带独立计数器的模拟工具，在执行前、写入后回执前、回执落盘后三处中断测试进程。
  - **验收**：列出各中断点可恢复的状态和缺失证据。重新打开历史不会重复写入，结果未知的操作不得自动补发。提交恢复设计与失败样本，明确驱动快照、版本校验和预算核对留待后续阶段。

<a id="harness-acceptance"></a>

### D61–D84 · Harness 监控三：核对资源与诊断证据

- [x] **H08 · P0 · 对照请求账本和上下文快照**（依赖 H06、T23）
  - 已在 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs) 接入「对照账本」（后台调用 `core.workbench.run_requests` 并按代次防竞态），按币种分列已结算与预留金额、区分未知用量与零值，并标注当前上下文估算（非历史请求快照）；提供跳转[成本中心](crates/djg-app/src/cost_center.rs)与[上下文管理](crates/djg-app/src/context_manager.rs)入口。
  - 验证：`cargo check --locked -p djg-app`（0 警告）与 `python3 -B scripts/l10n.py check --released`（4897 条全过）。

- [x] **H09 · P0 · 做好历史补读与诊断摘要脱敏**（依赖 H06、T15）
  - 已在 [diagnostics.rs](crates/djg-core/src/diagnostics.rs) 实现 `seed_from_history`（按 `seq` 去重，不伪造瞬态状态）与 `build_redacted_summary`（`RedactedDiagnosticSummary` 仅含允许字段与临时别名 `sess-N`/`run-N`/`req-N`/`call-N`），并在 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs) 加入复制前预览（取消不改剪贴板）。
  - 验证：`redacted_summary_aliases_ids_and_strips_sensitive_markers` 单测确认所有注入标记均被剥离且重复补读去重；`djg-core` 诊断单测 6/6 通过。

- [x] **H10 · P1 · 导出可复核的本地诊断文件**（依赖 H08、H09）
  - 已在 [harness_monitor.rs](crates/djg-app/src/harness_monitor.rs) 的脱敏预览面板新增「导出 JSON」，复用 H09 的允许字段与别名编号，经 `kit::save_text` 原子写入（取消不产生文件，失败不留半份报告）。
  - 验证：`cargo check --locked -p djg-app` 与 `redacted_summary_aliases_ids_and_strips_sensitive_markers` 通过。

- [ ] **H11 · P0 · 验收诊断准确性和开销**（依赖 H07、H08、H09）
  - 进展：已通过 `stress_100k_deltas_and_10k_activities_stays_bounded`（10 万流式增量 + 1 万活动，内存严格受 `DEFAULT_ACTIVITY_CAPACITY` 上限约束、`dropped_activities` 精确计数、`mark_gap` 可见，0.03s）与 GPUI 无头窗口测试 `harness_monitor::tests::toggle_monitor_20_times_reuses_singleton_view`（连续开关 20 次始终复用同一单例视图，0.13s）。
  - 待补：参考机 30 次配对运行的中位数/P95 延迟基准记录。

### D85–D90 · 第三方复现和季度验收

- [ ] **T28 · P1 · 提供扩展模板与兼容检查**（依赖 T07、T22、T24）
  - 在 [examples](examples/README.md) 和[插件指南](docs/plugin-development.md)提供工具、Profile、驱动模板及对应检查命令。标注可信代码、所需权限、版本、离线验证和停用方法。
  - **验收**：复制模板到主仓库外，修改 ID 即可运行；重复 ID、缺失依赖、非法动作和越权请求分别有失败示例。只依赖主仓库的示例无需另外克隆社区仓库。

- [ ] **T29 · P0 · 接入回归检查并完成季度演示**（依赖 T01、T19、T20、T21、T26、H11）
  - 在[现有 CI](.github/workflows/ci.yml)中加入协议样本、外部工程、stdio、ACP 客户端与离线评测检查。复用 push、PR 和手动触发。整理三平台结果、实机验收和已知限制，回填 [roadmap](docs/roadmap.md) 的里程碑进展。
  - **验收**：macOS、Windows、Linux 各有可追溯的自动化结果；编辑器实机情况单列。用干净检出复现 D30、D60、D90 三段演示。保持原始日志关闭，由测试者仅凭面板指出一次退避、一次工具阻塞及一次子任务待批的准确对象，与脚本记录比对。未测平台不得标为通过；P0 未完成时保留预览标记。P1 如延期，列出影响及后续任务。

## P2 · 预留工作

- [ ] **T30 · P2 · Python 客户端原型**（依赖 T20）
  - 复用 T20 的协议样本和 stdio 服务，增加 Python 事件迭代与子进程管理示例。
  - **验收**：同一场景的创建、拒绝、取消及历史补读与 TS 示例终态一致，异常退出后没有残留进程。

- [ ] **T31 · P2 · ACP 目录资格评估**（依赖 T21）
  - 逐项核对[认证要求](https://github.com/agentclientprotocol/registry/blob/main/AUTHENTICATION.md)和分发格式，保留免账号的手动配置路径。
  - **验收**：用真实握手结果标注每项要求是否满足，注明缺口和复现步骤。只评估兼容性，不自动上架。

- [ ] **T32 · P2 · MCP 一致性试跑**（依赖 T19）
  - 对照[现有版本协商](crates/djg-plugins/src/mcp/wire.rs)选择[官方测试](https://github.com/modelcontextprotocol/conformance)适用的客户端用例，固定套件版本。
  - **验收**：分别记录新版和旧版协议的通过、失败和未覆盖项，跳过的用例不计入通过数。每一项失败都能单独复现。

## 每项开发任务的完成条件

1. 关联任务编号，写明改动入口、正向场景、失败场景和验证结果。涉及公共接口时补可运行样本，涉及设计变更时更新 [design.md](docs/design.md)。旧配置和会话采用增量兼容。
2. 在临时 `DAJIEGUO_HOME` 和临时工作区测试。离线用例不访问生产服务、不调用真实系统授权、不读写个人配置。用户可见文字走 `djg_l10n::t!`，耗时和 Token 展示复用统一单位。
3. 对变更 crate 跑 `cargo check --locked -p <crate>`、相关测试及 Clippy。新增依赖检查许可；跨平台改动按 [AGENTS.md](AGENTS.md) 验证。新增测试随功能提交，未实现的计划命令不作为现有测试记录。

### 当前即可运行的基线检查

以下命令适用于仓库根目录的 POSIX shell。测试结束后仅清理本次创建的临时目录。完整发布前检查见[贡献指南](CONTRIBUTING.md)。

```sh
(
  set -eu
  root=$(mktemp -d)
  trap 'rm -rf -- "$root"' EXIT
  export DAJIEGUO_HOME="$root/home"
  cargo test --locked -p djg-protocol
  cargo test --locked -p djg-core --test driver --test run_control
  cargo test --locked -p djg-plugins --test plugins --test provider_replay
  cargo test --locked -p djg-cli
  cargo test --locked -p djg-strategy-bench
  cargo run --locked -p djg-cli -- demo
  python3 -B scripts/l10n.py check --released
)
```
