# 大结果 · 核心开发清单

对应[路线图](docs/roadmap.md)。产品目标是把**预设任务边界 → 无人值守执行 → 独立验证 → 结果与花费**跑通。当前先解决发布、权限与事件回放问题，后续入口复用同一份离线场景。

勾选表示通过本项写明的验收。已实现、已集成但缺少证据的任务保持未勾选。保留原任务编号便于检索历史，合并重复工作。新增验收记录时保留原条件。命令和测试均使用临时工作区及临时 `DAJIEGUO_HOME`。

## 当前 · v0.25.8 审查后的修复顺序

审查基线为 `a500f5f`。macOS ARM64 默认测试 1,910 项通过，另有 4 项手动通过。Linux ARM64 容器通过 1,820 项，浏览器审批测试失败 1 项。公开发行版仍为 v0.25.7，v0.25.8 的 [CI](https://github.com/dajieguo-dev/dajieguo/actions/runs/53158991902) 和[发布](https://github.com/dajieguo-dev/dajieguo/actions/runs/53158996609)均在两个 Linux 架构的测试阶段失败。

### P0 · 发布、权限与事件回放

- [x] **P0-1 · Linux 浏览器审批无头测试与发布检查。** 原用例在 macOS ARM64 和 Ubuntu 22.04 ARM64 均通过，保留了换页、接管旧审批失效断言。P0 合并后 Ubuntu 22.04 ARM64 工作区测试 1,822 通过，0 失败，4 默认忽略。发布工作流检查同一提交的主分支 CI，并拒绝使用已指向其他提交的标签。通过 `actionlint` 和本地模拟的 CI 成功、失败、取消、无结果，以及标签缺失、匹配、冲突分支。
- [x] **P0-1 · 再次发布后的验收。** 已按功能提交并推送到 `main`，补充修复 Windows 测试环境变量大小写查找与模拟模型服务非阻塞套接字继承（`fc01910` 的 [CI #53265164080](https://github.com/dajieguo-dev/dajieguo/actions/runs/53265164080) 8/8 通过）。发布提交 `13b0f37`（`Dajieguo 0.25.9`）的 [CI #53266891230](https://github.com/dajieguo-dev/dajieguo/actions/runs/53266891230) 8/8 通过（`SDK 客户端真实子进程 (windows-latest)` 首次出现 `unknown response id: 18` 抖动，重跑后通过）。推送 `v0.25.9` 触发的[发布 #53268945241](https://github.com/dajieguo-dev/dajieguo/actions/runs/53268945241) 全部通过（校验、macOS arm64/x64、Linux x64/arm64、Windows x64 装机冒烟与 GitHub Release），[v0.25.9](https://github.com/dajieguo-dev/dajieguo/releases/tag/v0.25.9) 已正式公开（16 个产物，含 `SHA256SUMS.txt` 与 5 份 `<target>.json`）。匿名核对 `https://dajieguo.dev/releases/<target>.json` 五平台均返回 `0.25.9`，`SHA256SUMS.txt` 可达，7 个 `/download/<target>`（含两个 `-deb`）均 `HTTP/2 302` 指向 `v0.25.9` 对应产物。
- [x] **P0-2 · 统一定时任务的命令沙箱规则。** 定时会话和子任务只在可用的系统沙箱中执行命令，恢复旧任务也遵守同一规则。核对权限决策、命令执行、能力预览、界面和文档。macOS 插件单元测试通过 571 项（3 项默认忽略），覆盖无沙箱、沙箱不可用、请求提升及普通交互会话。十语言检查通过。
- [x] **P0-3 · 修复 stdio 历史静默截断。** 审查回放 345 轮时仅收到 333 条开始事件，无缺口提示。新增截断标记和分页游标，按运行筛选后计入上限。协议兼容样本通过，stdio 子进程以 335 轮核对超过上限的历史、完整分页、按运行筛选及历史到实时切换。后续持久化与慢消费者验收见 T15。

### P1 · 交付可靠性和用户上手

- [x] **P1-1 · CLI 与协议的请求统计。** 保留旧 `request_count` 的回复步数语义。普通 CLI JSON 和 stdio 同读账本，分别给出回复、派发、重试和明确失败。429 回环测试核对 2 次派发、1 次回复、1 次重试、1 次明确失败。取消保持 0 次明确失败，无模型保持 0 次派发。旧账本派发状态为未知，迁移和工作区专项 10 项通过。
- [ ] **P1-1 · 桌面统计。** 核对运行监控、任务结果和成本中心的请求统计口径，按需接入同一账本查询。
- [ ] **P1-2 · 通用独立验证与任务结果。** 为桌面、CLI、SDK 统一预设范围、预算、时限和宿主验证条件。保留执行终态与验证等级，区分通过、失败、未验证和需人工核对。验证器及其判定依据由宿主保护，`plan-execute-verify` 的说明与能力一致。
- [ ] **P1-3 · 任务评测、异常与升级（T25–T29）。** 从已有 10 个任务目标起步，逐步扩展到 20 个，覆盖修复、小功能、重构、只读审查、长上下文、恢复和办公。脚本模型用于 CI，再用固定云端和本地模型记录真实通过率、耗时、费用、误拒与重复副作用。补进程强杀、磁盘写满和上一公开版升级演练。
- [ ] **P1-4 · 首次上手与故障恢复。** 中英文 README 已补桌面安装、离线体验与连接指引。待用干净数据目录实测安装、连接模型、运行示例项目、查看验证与还原，记录完成时间。失败结果应说明已发生的改动和可安全采取的后续操作。为 `djg doctor` 和 Issue 模板补可选、可预览的脱敏诊断。
- [x] **P1-5 · 发布记录和平台说明。** CHANGELOG 标明公开发行版、源码标签和未发布改动，贡献指南同步十语言检查，路线图指向当前清单，中英文 README 补上手步骤、后台常驻与独立浏览器的支持范围。macOS ARM64 发布流程加入离线冒烟，Python、TypeScript、Go 绑定与其余四项冒烟本地复跑均通过。真实发布与更新源核验归入 P0-1。

本轮最终 macOS ARM64 工作区回归通过 1,912 项，0 失败，4 项默认忽略。严格 Clippy、格式、十语言和工作流静态检查通过。综合冒烟首轮的 Python 模拟子进程握手超时，随后用 `python3 -B scripts/release_smoke.py --no-build --with-bindings-sdk` 复跑全部五项通过。

### P2 · 维护、可用性与扩展

- [ ] **P2-1 · 桌面和平台体验。** 逐步呈现高级设置，实测大项目、长会话、键盘导航和十语言布局。改进 Git 冲突与合入、文件草稿、Office 原件备份与预览保真。验证安装升级和 Linux/Windows 后台任务需求。
- [ ] **P2-2 · 开发者接口。** 先固定 stdio 与 Rust SDK 的兼容边界，验收跨进程持久会话、接收方变化、审批策略和事件补读。以仓库外示例和跨平台子进程测试守住契约，再完善 Python、TypeScript、Go 的安装与版本分发。
- [ ] **P2-3 · 维护扩展与产品证据。** 针对真实场景评估路由、压缩及子任务收益，完善 MCP 登录与诊断、技能和插件兼容说明、多设备同步、浏览器接管和 macOS 授权恢复。对照 T29 和 H01–H11 补验证。
- [ ] **P2-4 · 开源维护。** 随变更按职责拆分大型文件，保留契约测试。核对 CI 耗时、依赖和合规，维护小型贡献任务、参考项目与外部用户反馈。用多次公开发布、升级回归和真实任务结果评估稳定版准备度。

<a id="v0253"></a>

## 历史验收 · v0.25.3 验证结论与交付物一致

以 v0.25.2 为基线。运行与交互归属、验证器、仓库外示例分别提交。已将临时工程复现的两个反例纳入回归。技术方案见[设计文档 3.7](docs/design.md#unattended-verification)。本轮保持 SDK 调用签名、交互模式和存储格式兼容，stdio 工具执行与持久会话留给 v0.26。

| 顺序 | 任务与代码位置 | 完成条件 |
| --- | --- | --- |
| 1 · P0 | **T05 / T09** [会话队列](crates/djg-core/src/agent.rs)及 [SDK 取证](crates/djg-sdk/src/unattended.rs) | A 零写入、B 修好同一文件。A 验证失败，B 只写一次且通过。再反转顺序，A 的成功不能被 B 的错误覆盖 |
| 2 · P0 | **T05** [审批与提问](crates/djg-core/src/interaction.rs)及[订阅](crates/djg-core/src/event.rs) | 排队期间前一轮的交互、带旧运行号的迟到事件、其他根会话的交互均不误停 B。本轮及其子任务的交互中止本轮，验证器调用零次 |
| 3 · P0 | **T09** [运费验证器](crates/djg-sdk/src/shipping.rs)及[反例](crates/djg-sdk/tests/shipping_edge_cases.rs) | 先赋值再返回、重复定义、错误签名、额外语句、括号和数字格式错误均失败。保留原有合法表达式和摘要篡改回归 |
| 4 · P1 | **T07** [仓库外示例](examples/README.md)及[现有 CI](.github/workflows/ci.yml) | 替换缺少示例 API 的 `e48f1df`。在仓库外按公开步骤和当前源码各跑一次，记录提交号、耗时及验证结果 |

### 必须留存的验收证据

- [x] **队列时序**　在 [SDK 集成测试](crates/djg-sdk/tests/unattended_edge_cases.rs) 用可控等待点和通道记录顺序。A 验证期间 B 尚未派发，另一会话可以完成。B 开始后保持等待，A 仍能返回。覆盖直接启动、重排、取消排队项、停止、暂停与恢复。超时只用于兜底，禁止靠固定休眠决定先后。
- [x] **异常退出**　分别在领取前丢弃调用、让交接过期、让回调 panic。后续运行仍能启动，迟到的调用不能取证。每条路径核对订阅数、挂起交互和队列内容。真实审批和提问各测一次，保留旧插件直接发事件的用例。
- [x] **交付结果**　复跑 [T06 / T09](crates/djg-plugins/tests/unattended_delivery.rs)。连续三次独立工作区各写一次，摘要相同，恢复点还原正确。模型虚报、错误实现、越界写、强制确认、预算不足分别检查实际文件、拒绝原因和请求数。保留执行终态与验证结论两列。
- [x] **外部复现**　在仓库外生成独立 Cargo 工程，提供完整的 `src/main.rs` 获取步骤。公开示例固定到已包含上述修复且可获取的同一提交，用 Git 验证检出的完整提交号，从同一次检出复制示例并引用两个依赖。CI 另用当前检出源码的路径依赖跑相同示例，不能用它替代公开版本验收。先生成锁文件并预取依赖，再用全新 target 和临时数据目录执行 `cargo run --locked --offline`，缓存依赖后每次限 10 分钟，无密钥、无真实请求。
- [x] **发布前**　运行下方[本地回归](#local-regression)及现有三平台 CI。记录通过的提交、平台、测试和耗时。上述验收全部通过后再关闭 T05、T07、T09，进入 v0.26。

本地验收使用 macOS arm64。当前工作树的独立示例通过，构建与运行耗时 57.7 秒。固定源码 `4cdbcb5` 从本地 Git 克隆到隔离目录后构建并通过示例，耗时 62.9 秒。用 GitHub 上的 v0.25.2 提交另行验证了匿名远端克隆流程，构建与运行耗时 54.8 秒。两次运行均获得三份一致摘要并核对恢复点，虚报样本失败，预算不足时请求数为零。macOS 全工作区测试通过 1783 项，保留 1 项忽略。全工作区 Clippy、格式、已发布语言检查和两种 CLI 离线演示均通过。Windows x64 已通过 SDK 和插件的交叉类型检查。推送后，从 GitHub 匿名克隆并检出固定提交 `4cdbcb5`，用全新构建目录离线编译并运行独立工程，耗时 57.9 秒。三次写入、摘要、恢复点、虚报反例与预算不足零请求均通过。远端主分支 `a75d9f2` 的 [CI #52908859423](https://github.com/dajieguo-dev/dajieguo/actions/runs/52908859423) 全绿。macOS arm64 测试及 x64 类型检查、Windows x64 测试、Linux x64 与 arm64 测试、基础检查和开源合规均通过。

## v0.25 基础能力与复验记录

首轮验收只提交一次任务。测试捕获审批或提问事件立即失败，禁止代答和无限等待。保留原有交互审批回归，暂不扩展审批协议。

- [x] **T09 · 共享离线任务。** 从[全自动演示](crates/djg-cli/src/demo.rs)和[驱动测试](crates/djg-core/tests/driver.rs)提取脚本模型、临时文件、可控等待点和计数器。提供满 50 免运费的错误实现，宿主独立验证 49/50/51。连续三次无人介入，每次写入一次且验证通过。增加模型声称成功但文件仍错的反例。*（原验收已在 [shipping.rs](crates/djg-sdk/src/shipping.rs)、[unattended.rs](crates/djg-sdk/src/unattended.rs) 和 [unattended_delivery.rs](crates/djg-plugins/tests/unattended_delivery.rs) 中通过 3 次连续运行、摘要一致、检查点还原与虚报反例验证。）*
- [x] **T06 · 执行限制与账本。** 复用[权限钩子](crates/djg-plugins/src/permission/mod.rs)和[请求账本](crates/djg-plugins/src/billing/ledger.rs)。只许修改实现文件，禁止改验证器。拒绝越界路径、未经允许的联网、强制确认和定义已变的工具调用，核对零副作用。预算不足时零请求，达到步数或时限停止派发，取消后核对账本。子任务不得扩大权限。限制无法生效时拒绝相应动作。*（已新增 [ScopeRules](crates/djg-plugins/src/permission/extension.rs) 并通过 [unattended_delivery.rs](crates/djg-plugins/tests/unattended_delivery.rs) 覆盖全部拒绝、预算零请求、步数/时限、取消后对账、子任务不扩权与 fail-closed。）*
- [x] **T07 · 独立 Rust 示例。** 从空目录按公开说明创建独立 Cargo 工程，不继承主仓库配置。使用 SDK 跑 T09 和 T06，无需账号、密钥或审批回调，输出修改、验证结论、花费和受限原因。记录缓存依赖后首轮耗时，目标 10 分钟内。提供可复制的固定提交引用及校验命令。*（原验收见 [examples/unattended-shipping](examples/unattended-shipping) 与 [examples/README.md](examples/README.md)；独立空目录 + 全新 target 首轮编译并运行实测 59 秒。）*
- [x] **T05 · 运行身份和取消。** [SDK 测试](crates/djg-sdk/src/lib.rs)已覆盖同会话排队与重排、跨会话隔离、取消排队项、模型等待时取消及后续运行。补齐复读中止和订阅释放验证。同一请求只返回自己的终态，旧运行不能中断新运行。*（原验收已补齐 `Bus::subscriber_count`、`repetition_loop_aborts_with_protocol_failure`、`subscriptions_are_released_after_runs_and_drops` 与 `stale_run_cannot_interrupt_active_run`，旧运行号取消返回 `ControlResult::AlreadyDone`。）*
- [x] **T22 / T23 · 配置实际生效。** 已接入 JSON Profile、驱动选择和步数、并发上限。本机模拟模型已核对 reviewer 的三种工具范围（默认三项、只读一个工具、空交集零工具）。用 T09 将预览和实际请求的对照纳入自动回归，验证限额取最小值、修改配置不影响当前回合，实测模型请求数和并行工具峰值。*（已在 `TurnState` 锁定回合开始时的 `max_parallel_tools`，并通过 [unattended_delivery.rs](crates/djg-plugins/tests/unattended_delivery.rs) 与 [compat_json.rs](crates/djg-cli/tests/compat_json.rs) 验证。）*
- [x] **T02 / T03 · 固定兼容边界。** 列出稳定、预览、实验和内部接口。保留[协议样本](crates/djg-protocol/tests/compat_samples.rs)，增加历史 JSON 文件与 `djg run --json` 快照。验证中英文机器字段、流重置、未知方法和动作、新增可选字段、主次版本不兼容。旧配置和会话只增字段。*（已写入 [设计文档](docs/design.md)、[fixtures](crates/djg-protocol/tests/fixtures)、[compat_samples.rs](crates/djg-protocol/tests/compat_samples.rs)、[compat_json.rs](crates/djg-cli/tests/compat_json.rs) 及旧配置/JSONL 回归。）*

## 接着做 · v0.26 同一任务跨入口运行

- [ ] **T11–T13 · 无界面宿主与客户端。** [真实子进程测试](crates/djg-cli/tests/stdio.rs)已覆盖进程内会话、工作区范围、协议往返和失败终态。本机模拟模型已验证成功回复、旧运行无法取消新运行及等待时取消。将这些场景纳入自动回归，重跑 T09 和 T06。持久会话限于预设范围，接收方发生未经授权的变化时停止发送并返回原因。并发会话不串流，忙时仍能取消。其他进程持有的会话只读，启动和退出不干扰外部服务。
- [ ] **T15 · 补读与订阅。** 按会话序号补读，明确历史与实时切换点。补读期间写入一条也能收到，重复订阅不重复展示。瞬态增量与持久记录分开。慢消费者有界，缺口显式可见。重启只恢复已提交历史。
- [ ] **H01–H09 / H11 · 可信监控。** 运行中打开、固定旧轮、切换会话、重连和冻结导出都对应正确运行。一次限流后成功应显示两个请求和一次退避。并行工具能定位阻塞项，子任务能定位触发的限制与后续处理，费用与账本一致。向敏感字段注入标记，缓冲、摘要、日志均不得出现。保留 10 万增量、1 万活动和 20 次开关回归，核对订阅数。参考机做 30 次配对测量，目标总耗时中位数增幅 ≤5%，状态到显示 P95 ≤500 毫秒。

## 最后验证 · v0.27 结果和恢复

- [ ] **T25 / T26 · 独立评测。** 固定 10 个离线任务、输入和环境。验证结果区分通过、失败、未验证和需人工核对。比较至少两种策略，输出无人干预验证通过率、每次成功的成本、耗时和失败证据。越界、重复执行与拒绝误判单列，拒绝全部任务不能通过验收。模型自述不能作为通过依据。
- [ ] **T27 · 中断恢复。** 在工具执行前、写入后回执落盘前、落盘后分别中断。恢复时复用已确认结果，核对文件，无法确认的副作用以结果未知结束，不重复执行。授权失效直接拒绝，保留证据。
- [ ] **T29 · 交付回归。** 将同一任务的 SDK、stdio 和工作台验收接入已有 CI，留存三平台结果、匿名协议样本、监控开销及两份可比较的评测报告。用仓库外工程完成一次升级。

## 已通过的基础检查

这些检查只证明各自列出的行为，不能代替上面的端到端验收。

- [x] **T01 · 开发者入口。** 中英文 README 连接路线图、示例、贡献指南与 SDK，`djg plugins list` 可核对四个随包附加插件。设计文档指向现行规划。
- [x] **T04 · 轻量 SDK。** `cargo test --locked -p djg-sdk --no-default-features` 跑通内存会话和脚本模型。用 `cargo tree --locked -p djg-sdk --no-default-features -e normal` 核对无 GPUI、Office、电脑操作和默认插件依赖。
- [x] **T08 · 客户端类型基础。** [协议测试](crates/djg-protocol/src/client.rs)验证超出 JS 安全整数的修订号以字符串往返。[stdio 测试](crates/djg-cli/tests/stdio.rs)用公开类型解析子进程握手、会话、启动、终态和控制结果。

<a id="local-regression"></a>

## 本地回归

```sh
(
  set -eu
  root=$(mktemp -d)
  trap 'rm -rf -- "$root"' EXIT
  export DAJIEGUO_HOME="$root/home"
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  cargo test --locked --workspace --no-fail-fast
  cargo run --locked -p djg-cli -- demo --auto
  cargo run --locked -p djg-cli -- demo
  python3 -B scripts/l10n.py check --released
)
```
