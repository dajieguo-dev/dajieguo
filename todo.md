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

- [ ] **T03 · P0 · 建立跨版本消息样本**（依赖 T02）
  - 在 `crates/djg-protocol/tests/` 增加可供 Rust、TS、Python 共用的 JSON 样本。覆盖 [工具身份](crates/djg-protocol/src/tool_identity.rs)、驱动状态转移、模型结束原因和旧工具调用。保留 [CLI](crates/djg-cli/src/main.rs) 的 JSON Lines 输出快照。
  - **验收**：旧消息可反序列化并按语义往返，未协商动作和不兼容版本在首次执行前失败。根会话 `reset` 仅清除当前步骤增量。中英文环境的机器字段、错误码和枚举值一致。

### D8–D20 · 提供最小 Rust SDK

- [ ] **T04 · P0 · 建立轻量 SDK 入口**（依赖 T02）
  - 在 [workspace](Cargo.toml) 新增拟议的 `djg-sdk`。基于 [HarnessBuilder](crates/djg-core/src/harness/mod.rs)、[MemoryStore](crates/djg-core/src/store.rs) 和脚本模型构建最小实例。把[完整宿主](crates/djg-plugins/src/boot.rs)作为可选组装路径。
  - **验收**：`cargo check --locked -p djg-sdk --no-default-features` 通过。检查同配置下的 `cargo tree -e normal`，不含 `gpui`、`office_oxide`、`djg-computer`、`djg-plugins`。最小实例不读取用户配置、启动 MCP 或发起网络请求。

- [ ] **T05 · P0 · 封装会话、事件、取消和结果**（依赖 T04）
  - 复用 `new_session`、`subscribe`、`send_message`、`run_snapshot`、`control` 和 [Session](crates/djg-core/src/session.rs)。先订阅再发送，按会话和运行编号匹配终态。区分正常结束、失败、取消及复读中止。
  - **验收**：两个并发会话各自只收到自己的结果；立即返回的模型不会丢终态；等待模型时取消能退出，下一轮可正常运行。实例释放后无残留监听任务。

- [ ] **T06 · P0 · 复用宿主权限和请求账本**（依赖 T04）
  - 对照 [boot_with_plugins](crates/djg-plugins/src/boot.rs)、[权限扩展](crates/djg-plugins/src/permission/extension.rs)和[请求账本接口](crates/djg-core/src/billing.rs)。最小示例只开放测试工具。完整模式由宿主最终绑定审批和账本，扩展只能收窄权限。
  - **验收**：对同一受控工具执行拒绝、允许一次、预算不足、工具定义变更四例。拒绝与旧身份产生零次写入；一次批准只写一次；预算不足时模型调用计数为零。通过带测试账本的宿主核对预留、结算与取消释放，不能以无账本的离线演示替代。

- [ ] **T07 · P0 · 验证外部项目接入**（依赖 T05、T06）
  - 在 [examples](examples/README.md) 增加最小 Agent、替换工具和替换驱动示例。复用[插件测试](crates/djg-plugins/tests/plugins.rs)里的替换方式。测试时将示例复制到 workspace 外的临时目录，用本地路径或固定提交引用 SDK。
  - **验收**：独立 Cargo 工程不继承主仓库 workspace 配置，不访问私有模块。分别替换模型、工具、驱动和存储后断言实际行为发生变化。依赖已缓存的环境中按文档 10 分钟内完成首轮，记录实测耗时。

### D21–D30 · 确定客户端契约与离线测试环境

- [ ] **T08 · P0 · 定义客户端消息与事件投影**（依赖 T03、T05）
  - 为 `djg-protocol` 增加独立客户端模块。基于 [SessionEvent / LiveEvent](crates/djg-core/src/event.rs)、[RunTarget](crates/djg-core/src/control.rs)、[PendingInteraction](crates/djg-core/src/interaction.rs)定义请求、响应、通知和结构化错误。规定大整数在 JS 中无损传输的表示。
  - **验收**：提供初始化、会话、运行、控制、审批、提问、事件订阅的请求与响应样本。用大于 JS 安全整数范围的修订号做往返测试。合成凭据、完整配置和内部推理不出现在默认消息或错误中。

- [ ] **T09 · P0 · 建立共用离线测试场景**（依赖 T05、T06）
  - 参考[离线演示](crates/djg-plugins/src/demo.rs)、[驱动测试](crates/djg-core/tests/driver.rs)和[模型回放](crates/djg-plugins/tests/provider_replay.rs)，构造脚本模型、临时文件、可暂停工具和调用计数器。提供稳定的等待点，避免依赖固定睡眠。
  - **验收**：可稳定触发拒绝、重试批准、流重置、工具身份变更、取消、预算耗尽和模型失败。连续运行三次，文件摘要、终态和调用次数一致。测试结束清理临时数据。

- [ ] **T10 · P1 · 验证包发布和升级路径**（依赖 T07）
  - 核对 [Cargo.toml](Cargo.toml) 的 `publish = false`、内部路径依赖、版本继承和许可证。列出 SDK 所需的最小包集合、发布顺序、打包资源和旧 API 迁移示例。
  - **验收**：在临时副本或本地测试注册表验证包内容和下游解析，外部示例能从打包产物编译。记录阻塞项和固定 Git 版本的预览用法。本任务不向公共注册表发布包。

<a id="harness-tasks"></a>

### D1–D30 · Harness 监控一：当前在做什么

- [ ] **H01 · P0 · 定义运行诊断快照和活动编号**（依赖 T02）
  - 在 `djg-core` 增加只读诊断类型。复用 [RunSnapshot](crates/djg-core/src/control.rs)、[RunFacts 与 classify](crates/djg-core/src/runstate.rs) 和[事件定义](crates/djg-core/src/event.rs)。区分运行控制、实际阶段、待处理交互和数据来源。定义根会话、运行、子会话、活动、父活动、驱动步、请求和工具调用的关联规则。
  - **验收**：状态表覆盖空闲、等模型、运行工具、待批、待答、压缩、睡眠、请求暂停、已暂停、停止中和终态。队列暂停与当前运行各自显示。两个会话复用同一调用 ID 不串联。旧数据缺字段显示未知；诊断类型不含任意 JSON 载荷或正文。

- [ ] **H02 · P0 · 实现中途接入与有界增量更新**（依赖 H01）
  - 从 [Harness](crates/djg-core/src/harness/mod.rs) 读取运行归属、待处理交互与后台任务。组合快照和后续增量，记录切换点。给 [Model](crates/djg-app/src/model.rs) 增加独立于聊天卡片可见性的状态更新路径，避免为监控复制每个 Token 或工具输出。
  - **验收**：分别在等待审批、生成中、步骤切换和回合刚结束时打开面板，都能看到正确状态。订阅交界处的事件只计一次。切换运行后迟到增量不会污染新轮，`Reset` 仅清除该步的临时统计。缓冲溢出时能识别缺口并重取快照。

- [ ] **H03 · P0 · 加入右侧运行监控标签与状态摘要**（依赖 H02、T09）
  - 在 [tabs.rs](crates/djg-app/src/tabs.rs)、[rightpanel.rs](crates/djg-app/src/rightpanel.rs) 接入拟新增的 `harness_monitor.rs`。从[指标栏](crates/djg-app/src/metrics.rs)、[会话详情](crates/djg-app/src/sessionpanel.rs)、[任务中心](crates/djg-app/src/task_center.rs) 打开。显示目标、当前步、阶段、耗时、上次进展、等待对象及跳转按钮。
  - **验收**：从三个入口定位同一次运行，重复打开不增加重复订阅。跟随模式随会话切换，固定模式保持原运行。对无运行、已结束、其他进程持有和记录缺失均有明确提示。窄栏、宽栏和办公模式下能定位待处理事项；面板不会自动开启透明监控。

## D31–D60 · 双向控制和 ACP

### D31–D45 · 先跑通一次受控执行

- [ ] **T11 · P0 · 分离无界面宿主启动路径**（依赖 T06、T08、T09）
  - 从 [CLI main](crates/djg-cli/src/main.rs) 和 [boot.rs](crates/djg-plugins/src/boot.rs) 提取服务入口共用的启动与关闭逻辑。明确工作区、可见会话、模型接收方和服务生命周期。保留现有 `doctor`、`demo` 等提前返回路径。
  - **验收**：未初始化时不会运行工具或启动可选外部服务。会话枚举和读取限于授权范围，越界路径和跨工作区 ID 均被拒绝。继续会话时切换历史接收方仍要求明确确认。退出时只清理当前进程管理的资源。

- [ ] **T12 · P0 · 实现 djg serve --stdio**（依赖 T11）
  - 新增 CLI 子命令与按行传输的 JSON-RPC 2.0 适配器。实现 `initialize`、能力协商、请求 ID 对应、消息长度和队列上限。标准输出只传协议帧，诊断写入标准错误。
  - **验收**：子进程测试覆盖分片读取、连续请求、畸形 JSON、超长消息、未知方法、重复初始化和 EOF。错误有稳定代码，不泄漏请求正文；阻塞中的请求不妨碍接收取消。默认不开网络端口。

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

- [ ] **H04 · P0 · 记录驱动动作、模型尝试与退避**（依赖 H02、T09）
  - 在[默认循环](crates/djg-core/src/agent.rs)、[驱动推进](crates/djg-core/src/agent/driver.rs)和[模型请求](crates/djg-core/src/harness/llm.rs)边界记录输入事件类型、动作类型、宿主裁决、请求 ID、尝试序号、首块到达、重置、退避期限及终态。日志文本不参与状态判断。
  - **验收**：脚本模型首请求限流、退避、第二次成功，面板数据中有一个逻辑步骤、两个不同请求和一段退避。退避中取消不再发包。覆盖驱动直接完成、请求被预算阻止和长时间等首块，未发出的请求不计为已发送。

- [ ] **H05 · P0 · 拆分工具耗时与阻塞关系**（依赖 H02、T09）
  - 在[调度器](crates/djg-core/src/agent/dispatch.rs)的准备、审批、派发、实际执行结束、结果就绪与提交处记录单调时间。区分并发上限、独占屏障、等待前序提交和 Hook 等待。复用 [ToolIdentity](crates/djg-protocol/src/tool_identity.rs)，通过父调用关联子会话与后台任务。
  - **验收**：使用可控等待点让 #2 先于 #1 完成，#3 独占。界面可识别 #2 等 #1 提交、#3 等待排空。工具执行耗时不包含待提交时间。审批被拒时执行次数为零。对比[调度基准](benchmarks/strategy-bench/src/lib.rs)，开关监控前后的审批与提交顺序一致。

- [ ] **H06 · P0 · 渲染时间线、模型请求和工具子树**（依赖 H03、H04、H05）
  - 按[面板设计](docs/roadmap.md#harness-monitor)实现可展开步骤、并行耗时条、详情和异常定位。按工具名、编号、状态筛选。显示最后可证实的进展、退避或唤醒时间，区分持续等待和已恢复异常。滚动查阅时暂停跟随，显示新增条数。
  - **验收**：能从根运行定位一次失败重试、待提交工具和子任务审批，并返回选中行。两个并行 5 秒任务的阶段墙钟耗时约 5 秒。单个分支等待不掩盖其他分支的进展。冻结与恢复视图不触发任何运行控制；无信号不误报死锁。

- [ ] **H07 · P0 · 将等待原因连接到已有操作**（依赖 H06）
  - 跳转到 [PendingPanel](crates/djg-app/src/pending.rs) 的具体审批或问题。暂停、继续、停止复用任务中心的 `RunTarget` 与版本检查。历史、已冻结、只读或过期目标禁用变更操作。按需打开[透明监控](crates/djg-app/src/network_monitor.rs)，没有可靠关联编号时不声称命中某条日志。
  - **验收**：子任务等待时能定位正确卡片，拒绝后状态消失且文件不变。并发切换运行、修改权限或重复点击后，旧操作不会作用到新目标。暂停请求期间显示尚未结束的工具。审计和网络记录均关闭时上述流程仍可完成。

## D61–D90 · 真实接入、可组合驱动和效果评测

### D61–D72 · 验证外部用户的工作流

- [ ] **T20 · P0 · 交付独立 TypeScript 客户端示例**（依赖 T14、T15、T17）
  - 从独立 Node 工程启动 `djg serve --stdio`，实现事件迭代、审批、取消、进程退出和历史补读。提供锁文件、启动命令及测试用脚本模型。
  - **验收**：外部工程不导入 Rust 源文件。一次测试覆盖创建、拒绝、再批准、取消下一轮、重新启动和补读。标准错误输出不影响解析，异常退出后无孤儿进程。

- [ ] **T21 · P0 · Zed 真实编辑器验收**（依赖 T18、T19）
  - 按 [Zed 自定义 Agent](https://zed.dev/docs/ai/external-agents) 提供可复制配置，在隔离的临时项目和测试配置中运行。记录编辑器、系统、二进制版本及各能力的支持情况。
  - **验收**：从编辑器发起任务，查看工具信息，拒绝并核对原文件，再允许一次并查看 Diff，最后取消新任务。保存不含私有数据的操作记录。没有真实编辑器证据时标为待验证；目录上架单独评估。

- [ ] **T22 · P0 · 定义 Harness Profile 的最小格式**（依赖 T02、T06）
  - 新建独立的 Harness Profile 类型，与 [ModelProfile](crates/djg-core/src/profile.rs) 和[工作流模板](crates/djg-core/src/template.rs) 分开。首版只支持版本、名称、已注册驱动 ID、工具限制、步数和并发上限。给出 `minimal`、`reviewer`、`plan-execute-verify` 三份配置。
  - **验收**：显式指定的 TOML 可解析；未知版本、驱动、字段和非法限额有带字段名的错误。不能通过配置安装代码、提供密钥、放宽沙箱或启动服务。未指定时行为与旧版一致。

- [ ] **T23 · P0 · 把 Profile 接到运行入口**（依赖 T22、T11）
  - 增加 `djg run --profile <文件>` 和只读配置预览。复用 [ToolRules](crates/djg-plugins/src/permission/extension.rs)、[RuntimeSettings](crates/djg-core/src/settings.rs) 与[插件组装](crates/djg-plugins/src/plugins.rs)。按现有单例约束在构建宿主时选择一个驱动。
  - **验收**：Profile、CLI 和宿主限制取交集，空交集禁用所有工具，限额取最小值。测试 MCP 延迟入口与子任务不能绕过限制。修改文件不影响当前回合，不写回用户默认设置。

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

- [ ] **H08 · P0 · 对照请求账本和上下文快照**（依赖 H06、T23）
  - 后台读取 [run_requests](crates/djg-plugins/src/billing/report.rs)，用请求 ID 关联 H04 的尝试记录和账本用量。[StepTiming](crates/djg-core/src/message.rs) 仅用于步骤汇总。请求构建时从[提示分项](crates/djg-core/src/prompt.rs)提取各类 Token 估算值，连同[上下文预算](crates/djg-core/src/context.rs)、压缩统计和生效策略保留在内存中。支持跳转[成本中心](crates/djg-app/src/cost_center.rs)与[上下文管理](crates/djg-app/src/context_manager.rs)。
  - **验收**：含重试、子任务和压缩的样本逐项对得上账本。预留与结算不相加，币种分列，未知用量与零值分开。只知道步骤总耗时时，不能将它填入各次尝试。切换模型或 Profile 后历史步骤不被新配置覆盖。缺少原始快照时明确标为当前估算或未采集。

- [ ] **H09 · P0 · 做好历史补读与诊断摘要脱敏**（依赖 H06、T15）
  - 用 [SessionEvent](crates/djg-core/src/event.rs) 和运行摘要恢复持久部分，按会话序号去重。缺失的瞬态区间单独标记。复制前预览允许字段，给运行、请求和工具编号分配本次摘要内一致的别名。限制错误类别、耗时、状态和计数的输出范围。
  - **验收**：重连无重复，旧会话无伪造的耗时或实时状态，查看历史不执行工具。向提示、私有驱动状态、路径、命令、异常文本和认证头注入不同测试标记，诊断缓冲、复制内容与新增日志均不含标记。取消预览不改剪贴板。

- [ ] **H10 · P1 · 导出可复核的本地诊断文件**（依赖 H08、H09）
  - 复用 H09 的允许字段和预览，显式选择运行与范围后导出带格式版本的 JSON。包含缺口说明、相对时间与关联别名，避免写入原始网络和审计记录。
  - **验收**：离线读取可还原失败尝试、阻塞关系与阶段顺序。未选会话、正文和真实路径不在文件中。用户取消不产生文件，写入失败不会留下半份报告。

- [ ] **H11 · P0 · 验收诊断准确性和开销**（依赖 H07、H08、H09）
  - 使用 [GPUI 测试窗口](crates/djg-app/src/testkit.rs)、T09 离线场景及策略基准，覆盖晚打开、切换、重连、关闭与再次打开。记录机器、构建模式、样本量和开关监控前的基线。
  - **验收**：模拟 10 万条流式增量与 1 万条活动，历史列表按需渲染，内存保留不超过声明的缓冲上限，缺口可见。连续开关面板 20 次，订阅数回到基线。参考机上以 30 次配对运行测试，目标为开启面板后总耗时中位数增幅不超过 5%，状态变化至面板显示的 P95 不超过 500 毫秒。保存测量结果，超标时标注未达标。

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
