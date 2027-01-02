# Dajieguo SDK 客户端

Python、TypeScript／JavaScript 和 Go 客户端使用客户端协议 1.0（`CLIENT_VERSION = { major: 1, minor: 0 }`），通过本机 `djg serve --stdio` 连接引擎。三个客户端支持握手、会话管理与分页、启动（含幂等键）和取消运行、跨缓存淘汰与跨进程重启的运行状态/终态查询、带显式缺口报告与按序号补读的流式事件订阅、审批/提问回复以及终态用量/费用统计。修订号与序号（`seq`、`after_seq`、`from_seq`、`to_seq` 等）在 wire 上都使用十进制字符串，避免超过 JS 安全整数（`2^53 - 1`）后丢精度。

先在仓库根目录构建 CLI。把 `target/debug/djg` 放到 PATH，或在客户端选项里传入它的绝对路径。Windows 下可执行文件为 `djg.exe`（未带 `.exe` 时客户端会自动补全查找；`.cmd`/`.bat` 包装脚本在各客户端中也有对应启动处理）。

```sh
cargo build --locked -p djg-cli
```

stdio 会话事件落盘到 `<DAJIEGUO_HOME>/sessions/`（`JsonlStore`，带跨进程写锁）。`djg serve` 退出或被重启后，原会话仍可用 `session/resume`、`session/list` 找回，已提交的持久事件仍可按序号回放/补读，已完成轮次仍返回原终态；重启时仍标记 Running 但没有本进程活跃运行、也没有 `TurnFinished` 的轮次，会明确返回 `status: "interrupted"` 与 `failure: "process_interrupted"`，不会永远卡在 Running。工作区必须在启动目录内。stdio 复用本机模型、账本和权限配置，调用模型可能产生费用。当前 stdio 预览支持模型消息、运行终态、历史分页/补读、流式事件订阅、取消和审批/提问回复协议；内嵌工具执行和独立交付验证由 Rust SDK 提供（headless stdio 不注册工具、MCP、工作区提示或桌面服务）。

## 支持范围、安装与版本兼容承诺

| 语言 | 运行要求 | 安装方式 | 包/模块版本与协议对齐 |
| --- | --- | --- | --- |
| Python | Python 3.10+（异步 asyncio） | `python3 -m pip install ./bindings/python`（开发期也可把 `bindings/python` 加入 `PYTHONPATH`） | 包版本 `0.1.0`（预览），实现客户端协议 `1.0` |
| TypeScript／JS | Node.js 22+（ESM） | `npm install ./bindings/typescript`（包名 `@dajieguo/sdk`） | 包版本 `0.1.0`（预览），实现客户端协议 `1.0` |
| Go | Go 1.22+ | 在调用方 `go.mod` 中 `require github.com/dajieguo-dev/dajieguo/bindings/go@v0.0.0` 并加 `replace ... => /path/to/repo/bindings/go` | 模块源码版本（示例 `@v0.0.0` 配合本地 `replace`），实现客户端协议 `1.0` |

- **兼容策略**：驱动协议 `VERSION = 1.0` 与客户端协议 `CLIENT_VERSION = 1.0` 独立协商。规则与 `ProtocolVersion::supports` 一致：`host.major == client.major && host.minor >= client.minor`。主版本不同服务端直接拒绝（`-32001`）；同一主版本内次版本只追加可选字段与方法，并通过 `initialize` 应答的 `capabilities` 数组广告方法。客户端必须先按 `capabilities` 判断可选方法（SDK 内部对 `run/status` 无能力时会退回 `run/result`），并忽略未知的可选字段。`event/subscribe` 新增的 `replay_limit`、`approval/resolve`、`question/resolve` 与 `queue_limits` 都属于协议 1.0 内的向后兼容新增。
- **预览（Preview）承诺边界**：`djg serve` stdio、`djg-protocol` 客户端类型和上述三个语言绑定仍处预览期。同一主版本内机器字段与落盘 JSON 键名只增不删（`snake_case`），不承诺跨大版本源码兼容，也不把实验性扩展字段当作稳定契约。稳定承诺目前覆盖 `djg run --json` 指定机器字段、配置分片 TOML 与旧 `config.toml`、会话 JSONL 事件日志。
- **支持平台**：跟随 CLI 发布目标——macOS（arm64 / x86_64，最低 macOS 11）、Windows 10+（x64，`djg.exe` 或 `.cmd` 包装脚本均受支持）、Linux（x64 / arm64，glibc ≥ 2.35）。三语言 CI 覆盖 Linux、macOS、Windows 的真实子进程测试（有 gcc 的非 Windows 环境跑 `go test -race`）。绑定不硬编码 POSIX `kill -9`（Windows 用 `Process.Kill()` / `process.kill()`）。

## 协议能力与 wire 格式

所有帧为 JSON-RPC 2.0 单行 JSON（`\n` 或 `\r\n` 分隔），通知帧没有 `id`，与响应帧严格分开。服务端单行输入上限 1 MiB，输入队列 32 帧；SDK 单行接收上限为 8 MiB。

- `initialize`：应答含 `protocol_version`、`capabilities` 与 `queue_limits`：
  ```json
  {
    "max_event_queue_bytes": 4194304,
    "max_event_queue_items": 1024,
    "max_transient_queued": 512,
    "max_control_queue_bytes": 16777216,
    "max_control_queue_items": 1024
  }
  ```
- `run/start`：`params` 为 `{ "session_id", "text", "idempotency_key"? }`。服务端在同一进程内对相同 key 去重（加锁保护）：重发相同 key 且 `session_id`/`text` 一致时直接返回原 `target`，不重复执行；参数不一致返回 `client_code = "invalid_request"` 的 `-32602` 错误。
- `run/status` 与 `run/result`：`params` 为 `{ "run_id", "session_id"? }`。返回的 `result` 与 `run/finished` 通知的 `params` 同构（含 `"event": "run_finished"`、`session_id`、`run_id`、`status` 等），运行未结束时 `status` 为 `"running"`。服务端保留权威终态记录（默认 4096 条，`--result-capacity` 可配，测试也可用环境变量 `DJG_SERVE_RESULT_CAPACITY`）；找不到运行返回 `-32010` + `client_code = "run_not_found"`；被淘汰终态返回 `result_expired`。对非本进程启动的持久会话运行，`run/status`/`run/result` 会从会话事件日志重建结果（`session_id` 省略时按 run_id 扫描本地会话定位）。
- `session/list`：不带分页参数返回全部会话列表（结构不变）；传 `{ "limit"?, "cursor"? }` 分页时返回 `sessions` 与可选 `next_cursor`。
- `event/subscribe`：`params` 为 `{ "session_id", "run_id"?, "after_seq"?, "replay_until_seq"?, "replay_limit"?, "subscription_id"? }`（`session_id` 支持 `"*"` 实时通配）。
  - 应答：`{"type":"subscribed","session_id","watermark_seq","subscription_id","replay"?}`。回放帧排在订阅应答之后，且实时持久帧序号大于水位。
  - 指定 `after_seq` 时服务端回放其后匹配事件：普通订阅取最新一页（最多 `replay_limit` 条，默认/上限 1000），`replay.truncated` 表示还有更早匹配事件，`replay.first_seq` 为本页首帧序号。
  - 显式补页：带 `replay_until_seq`（含）调用时按序号升序从 `after_seq` 之后取一页，通过 `replay.next_after_seq` 继续下一页（`next_after_seq` 省略表示没有更多）。补读不会创建或替换实时订阅。三端 SDK 的 `read_events_page` 默认把 `replay_until_seq` 设为 `u64::MAX`（服务端按会话当前水位截断）来实现前向自动翻页。
  - `replay_limit`（可选整数，1..=1000，默认 1000）控制单页条数上限。
  - `event/unsubscribe`（`{ "subscription_id"? , "session_id"? }`）退订。
- `event/gap` 通知：`params` 包含 `skipped`、`reason` 与可选的 `from_seq`、`to_seq`、`after_seq`、`session_id`、`subscription_id`。
  - `after_seq` 含义：推荐用于补读/恢复的游标——有丢失区间时等于 `from_seq - 1`（从 0 起按 `after_seq` 补读即可覆盖丢失区间）。
  - `from_seq`/`to_seq` 含义：丢失的持久事件序号最小/最大边界（合并压缩多个相邻丢失片段后区间可能包含已送达的序号；按序号补读加 `(session_id, seq)` 去重即可精确补齐，不会重复展示）。瞬态增量丢失没有持久序号，因此只给 `skipped` 与 `reason`。
  - `reason` 取值：`"slow_consumer"`（持久事件因队列满被丢弃）、`"bus_overflow"`（内核总线消费队列溢出）、`"transient_overflow"` / `"transient_evicted"`（瞬态帧超限被丢弃或为持久事件腾位被驱逐）。SDK 在本地订阅缓冲溢出时还会合成 `reason: "local_buffer_overflow"`，在检测到持久序号跳变时合成 `reason: "sequence_gap"`。
- `session/event` 的 `params` 含 `category`、`kind`、`session_id`、`run_id`、`subscription_id` 及对应字段。持久投影帧带 `seq`（`category: "status" | "tool" | "usage" | "result"` 等，`event` 为 `committed_event` 或终态 `run_finished`），瞬态帧为 `live_text_delta` / `live_tool_progress`（无 `seq`）。
- 审批与提问：`approval/resolve` 参数 `{ "interaction_id", "call_id", "root_session_id", "policy_revision", "decision" }`（`decision` 为 `"allow_once"` 或 `{"deny":{"feedback":...}}`），返回 `{"result":"accepted"|"stale"|"already_done"|...}`；`question/resolve` 参数 `{ "interaction_id", "call_id", "root_session_id", "answers" }`。服务端核对交互存在性、`call_id`、`root_session_id`、参数摘要与权限版本，不会把 A 会话的回复应用到 B 会话。审批/提问请求通知（`session/event` 中 `kind` 为 `approval_requested` / `question_requested`）走控制车道。
- 取消归属：`run/cancel` 只作用于 `target.root_session_id` 与 `target.run_id` 共同标识的那一轮；对已经终态的轮次直接返回 `already_done`。传错 `root_session_id` 或别的轮次 `run_id` 不会取消目标会话正在运行的轮次。
- 终态与用量字段（D09）：`run/finished`、`run/status`/`run/result` 与 result 事件附带 `request_count`（兼容字段，同 `model_reply_count`）、`model_request_count`、`retry_count`、`failed_request_count`、`input_tokens`、`output_tokens`、`total_tokens`，以及有定价时的 `cost`/`currency`、`restrictions`、`failure`。
- 接收方与配置变化边界：`run_start` 在会话模型对应的数据接收方改变且未确认时返回 `unauthorized`（`"model recipient changed"`）；会话忙且收尾未完成时返回 `invalid_request`（`"session busy"`）。

## 有界队列、慢消费者与终态通道不饿死

服务端 stdout 由独立 writer 线程写出，分为两条车道（协议默认值见上表）：

1. **控制车道**（`max_control_queue_items` 1024 条、`max_control_queue_bytes` 16 MiB 硬上限，超出硬上限主动断开防无限涨内存）：RPC 请求响应（含 `run/status`、`run/result`、`initialize`、`shutdown`）、广播 `run/finished`、`category: "result"` 终态 `session/event`、审批/提问请求和显式 `event/gap`。writer 每次优先取控制车道，因此**无论事件队列多满，终态查询接口与取消响应都不会被事件队列饿死**。请求循环和事件泵分离，批次内 `run/cancel` 优先排序。
2. **事件车道**（`max_event_queue_bytes` 默认 4 MiB = 4,194,304 字节，`max_event_queue_items` 默认 1,024 条，`max_transient_queued` 默认 512 条瞬态）：同时受字节数和条数双重约束（协议类型 `StdioQueueLimits` 与常量定义在 `crates/djg-protocol/src/client.rs`）。
   - 瞬态增量超限直接丢弃并合并成 `event/gap`（`reason: "transient_overflow"`）走控制车道，绝不无限积压，也不会挤掉控制帧。
   - 持久事件入队前先腾退队列里已有的瞬态帧；若仍超字节/条数上限，丢弃该持久帧并立即（合并去重）通过控制车道发送显式 `event/gap`（含 `after_seq`/`from_seq`/`to_seq`）。持久事件不会被静默丢弃；合并后的 `event/gap` 在事件流中有序送达。

队列配置方式：CLI 参数 `--event-queue-max-bytes` / `--event-queue-max-items`，或环境变量 `DJG_SERVE_MAX_EVENT_QUEUE_BYTES` / `DJG_SERVE_MAX_EVENT_QUEUE_ITEMS` / `DJG_SERVE_MAX_TRANSIENT_QUEUED`（环境变量优先，供测试压测小队列溢出）。当前 `StdioQueueLimits` 中的上限值经 `initialize` 应答的 `queue_limits` 字段向客户端声明。

## 三语言事件恢复 API 对照与统一语义

| 能力 | Python（`dajieguo_sdk`） | TypeScript（`@dajieguo/sdk`） | Go（`dajieguo`） |
| --- | --- | --- | --- |
| 连接与三预算 | `await Client.connect(ws, executable=..., timeout=..., startup_timeout=..., initialize_timeout=...)` | `await Client.connect({ workspace, executable, timeoutMs, startupTimeoutMs, initializeTimeoutMs })` | `Connect(ctx, Options{ Workspace, Executable, Timeout, StartupTimeout, InitializeTimeout })` |
| 订阅 | `sub = await client.subscribe_events(session_id, run_id=None, after_seq=None, max_buffer=512)` | `sub = await client.subscribeEvents({ sessionId, runId, afterSeq, maxBuffer })` 或 `subscribeEvents(sid, {...})` | `sub, err := client.SubscribeEvents(ctx, EventFilter{SessionID, RunID, AfterSeq, ReplayLimit, BufferSize})` |
| 消费方式 | `async for ev in sub:` 或 `await sub.next(timeout=...)` / `sub.__anext__()` | `for await (const ev of sub)` 或 `await sub.next()` | `for ev := range sub.Events()` 或 `ev, err := sub.Next(ctx)` |
| 缺口识别 | `ev.get("category") == "gap"`（同时 `ev["event"] == "event_gap"`） | `ev.category === "gap"`（同时 `ev.event === "event_gap"`） | `ev.IsGap()`（`ev.Category == "gap"`，`ev.Event == "event_gap"`） |
| 单页补读 | `await client.read_events_page(sid, after_seq=..., limit=..., run_id=..., until_seq=..., cursor=...)` | `await client.readEventsPage(sid, { afterSeq, limit, runId, untilSeq, cursor })` | `c.ReadEventsPage(ctx, EventPageFilter{SessionID, AfterSeq, Cursor, Limit, RunID, UntilSeq, Timeout})` |
| 自动翻页补读 | `await client.read_events(sid, after_seq=..., limit=..., run_id=..., max_pages=None)` | `await client.readEvents(sid, { afterSeq, limit, runId, maxPages })` | `c.ReadEvents(ctx, EventPageFilter{..., MaxPages})`（`MaxPages <= 0` 读完全部） |
| 独立核对终态 | `await client.get_terminal(target_or_run_id, session_id=None)` → dict 或 `None` | `await client.getTerminal(targetOrRunId, { sessionId })` → 对象或 `null` | `c.GetTerminal(ctx, sessionID, runID)` → `(*RunFinished, error)`，运行中返回 `(nil, nil)` |
| 审批/提问回复 | `await client.resolve_approval(...)` / `resolve_question(...)` | `await client.resolveApproval({...})` / `resolveQuestion({...})` | `c.ResolveApproval(ctx, ApprovalResolveParams{...})` |
| 关闭订阅 | `await sub.close()`（幂等） | `await sub.close()` / `sub.unsubscribe()`（幂等） | `sub.Close()`（幂等） |

统一语义细则：

- **显式缺口事件格式**：三端交付到订阅迭代器/channel 的缺口元素都是统一字典/结构：
  - `event: "event_gap"`，`kind: "event_gap"`，`category: "gap"`，`session_id`，`subscription_id`（该订阅的 ID）；
  - `skipped`（整数，跳过的帧数），`reason`（机器码字符串）；
  - 有持久序号范围时带十进制字符串 `from_seq`、`to_seq` 与补读游标 `after_seq`。
  - 缺口来源统一包括：服务端 wire `event/gap` 通知、内核总线溢出、服务端事件队列慢消费者溢出、SDK 本地订阅缓冲溢出，以及 SDK 观察到的持久 `seq` 前向跳变（`seq > last_seq + 1`）。客户端已收到 `event/gap` 并把区间上界 `to_seq` 记入已见序号下界时，随后的 `to_seq + 1` 不会再重复报告一次相同区间。
  - 持久事件与缺口事件在订阅内按因果顺序交付；因本地缓冲满丢弃已排队事件时，合并后的缺口排在所有幸存的更高序号事件之前，确保消费者**先看到缺口报告，再看到序号更大的后续事件**。
- **去重键与范围**：
  - 订阅流内去重键为 **`(session_id, seq)`**（`session_id` 是会话 ID，`seq` 为十进制规范字符串/整数）。同一 `(session_id, seq)` 持久事件在一个订阅内只投递一次，即使它因回放、实时推送、重订阅或手动补读重复出现。保留最近 16,384 个已见键。
  - 不用 `(run_id, seq)` 做全局键：同一 session 内 `seq` 本身跨轮次单调唯一；跨会话合并时键必须带 `session_id`（跨会话补读 `read_events` 固定要求具体 `session_id`，返回列表同样按 `(session_id, seq)` 去重）。
  - 去重作用域是**单个订阅实例**（或单次 `read_events` 调用）。故意建立两个独立订阅时，两个订阅各自收到完整事件流，互不吞事件。序号大整数在 Go 中用 `uint64` 解析、TS 内部用 `BigInt` 比较，避免 `u64` 精度截断。
- **补读语义**：`read_events_page` 返回 `{ events, count, next_after_seq, watermark_seq, first_seq, truncated }`（Go 为 `EventPage` 同名字段）。`limit` 默认 200、范围 1..1000；`after_seq` 缺省为 `"0"`（也接受 `cursor` 别名）；`until_seq` 为可选含上界（缺省传 `u64::MAX` 由服务端按会话水位截断）。`read_events` 按 `next_after_seq` 自动翻页直到游标耗尽或达到 `max_pages`/`MaxPages`（Python/TS `None`、Go `<=0` 表示不限页数）。补读走固定上界回放，不会创建或替换实时订阅；通配 `"*"` 不支持按序号补读（SDK 抛参数错误）。
- **终态核对语义**：`get_terminal` / `getTerminal` / `GetTerminal` 每次直接请求服务端 `run/status`（无能力时 `run/result`），不依赖实时事件流或本地缓存是否还保留该终态。返回终态时状态字段为非 `"running"`（如 `done`、`failed`、`interrupted`），运行中返回空值（Python `None` / TS `null` / Go `nil`）。Python/TS 参数接受 `RunTarget` 或 `run_id`（可配 `session_id`）；Go 接受 `sessionID, runID`（`sessionID` 可传 `""` 让服务端按 run_id 定位持久会话）。

## 握手三阶段预算与超时诊断

三端把「子进程启动」「协议 `initialize` 就绪」「普通 RPC 请求」分为三个独立预算，超时报错全部是统一的超时类型（Python `TimeoutError`、TS `TimeoutError`、Go `*TimeoutError` / `ErrTimeout` / `context.DeadlineExceeded`），并附带：

- 阶段 `phase`：`"startup"`、`"initialize"` 或 `"request"`（报错文本均含 `phase=<值>`）；
- 已等待时长与预算（`waited` / `budget`，消息中同时写出秒数文本）；
- 子进程是否已退出及退出码（`child_exited=false` 或 `child_exited=true(returncode=N)`）；
- `stderr_tail`（子进程 stderr 末尾最多 2000 字符；消息中以 `stderr_tail=...` 写出）。

stderr 处理：三端 SDK 都把子进程 stderr 接到 `PIPE` 并**从进程启动后立即用独立线程/协程持续排空**，只保留最后 64 KiB 环形尾部。因此即使服务端启动阶段输出数 MiB 日志，stderr 管道也不会因无人读取而填满卡死握手（有 `stderr_flood` 专项回归测试）。

默认预算：

- 普通请求 `timeout` / `Timeout` / `timeoutMs`：默认 **10 秒**。
- 子进程启动 `startup_timeout` / `StartupTimeout` / `startupTimeoutMs`：默认 **30 秒**（Python/Go 对子进程创建/exec 与启动事件限时；TS 等待 Node `'spawn'` 事件限时）。
- `initialize` 就绪 `initialize_timeout` / `InitializeTimeout` / `initializeTimeoutMs`：默认 **30 秒**，与普通请求 `timeout` 彻底独立。给普通请求设置较小的 `timeout`（例如 0.2s 或 3s）不会缩短握手初始化预算；需要调整 initialize 预算时显式传 `initialize_timeout`。
- `run/status`/`run/result` 的 RPC 超时仍受普通请求预算约束；`wait_run`/`waitRun`/`WaitRun` 的整体等待预算默认 60s（`wait_timeout`/`WaitTimeout`/`waitTimeoutMs` 或单次调用覆盖）。

## 统一错误分类（D03）

| 类别（`category`） | Python | TypeScript | Go（`errors.Is` / `errors.As`） |
| --- | --- | --- | --- |
| 超时 | `TimeoutError`（也是 `asyncio.TimeoutError`） | `TimeoutError`（`code: "timeout"`） | `*TimeoutError`，`ErrTimeout`（同时匹配 `context.DeadlineExceeded`） |
| 连接断开（含半帧 EOF） | `DisconnectedError`（也是内建 `ConnectionError`，别名 `ConnectionClosedError`） | `DisconnectedError`（别名 `ConnectionClosedError`） | `*DisconnectedError`，`ErrDisconnected` |
| 协议异常（非法 JSON、超 8 MiB 行、未知响应 id 等） | `ProtocolError` | `ProtocolError`（`code: "protocol"`） | `*ProtocolError`，`ErrProtocol` |
| 任务失败 | `TaskFailedError`（`RpcError` 子类，带 `.result`） | `TaskFailedError`（`RpcError` 子类，带 `result`） | `*TaskFailedError`，`ErrTaskFailed` |
| 结果过期 | `ResultExpiredError`（`RpcError` 子类） | `ResultExpiredError` | `*ResultExpiredError`，`ErrResultExpired` |
| 运行不存在 | `RunNotFoundError`（`RpcError` 子类） | `RunNotFoundError` | `*RunNotFoundError`，`ErrRunNotFound` |
| 通用服务端 RPC 错误 | `RpcError`（`code`、`client_code`、`message`、`data`） | `RpcError`（数字 `code`、`rpcCode`、`clientCode`、`data`） | `*RPCError`（`Code`、`ClientCode`、`Message`、`Data`） |

超时退休的请求 id 会被短暂记住（上限 1024），迟到的响应不会误触发「未知响应 id」协议错误，而是被安全忽略；真正未知的响应 id 才会判定 `ProtocolError` 并终止连接。超时断开错误文本同样附带 stderr 尾部上下文。

## Python 用法

```python
import asyncio
from dajieguo_sdk import Client

async def main():
    async with await Client.connect(
        ".", cache_capacity=128, wait_timeout=60.0,
        startup_timeout=30.0, initialize_timeout=30.0,
    ) as client:
        session = await client.create_session()
        sub = await client.subscribe_events(session["session_id"])
        target = await client.start_run(
            session["session_id"], "Summarize these requirements.", idempotency_key="req-001"
        )
        print(await client.wait_run(target, timeout=60))
        # 独立核对终态（即使断连/未订阅也能查）
        terminal = await client.get_terminal(target)
        # 缺口事件显式出现在迭代器中，可用补读补齐并去重
        async for ev in sub:
            if ev.get("category") == "gap":
                missing = await client.read_events(
                    session["session_id"], after_seq=ev["after_seq"],
                )
                print("gap backfilled", len(missing))
            if ev.get("category") == "result" and ev.get("run_id") == target["run_id"]:
                break
        await sub.close()

asyncio.run(main())
```

- `wait_run(target, timeout=..., raise_on_failure=False)`：本地缓存未命中时查询 `run/status` 并等待推送/有界轮询直到完成或超时；`raise_on_failure=True` 在 `status == "failed"` 时抛 `TaskFailedError`。也可直接调 `run_status(...)` / `run_result(...)` / `get_terminal(...)`。
- 分页：`list_sessions` / `list_sessions_page` / `iter_sessions`。
- 并发关闭幂等安全；子进程被 kill 后挂起请求、`wait_run` 与订阅迭代立即以 `DisconnectedError` 失败（已缓冲在订阅队列中的事件会先按序交付再结束/报错）。

## TypeScript／JavaScript 用法

```ts
import { Client } from "@dajieguo/sdk";

const client = await Client.connect({
  workspace: ".",
  cacheCapacity: 128,
  waitTimeoutMs: 60_000,
  startupTimeoutMs: 30_000,
  initializeTimeoutMs: 30_000,
});
try {
  const session = await client.createSession();
  const target = await client.startRun(session.session_id, "Summarize these requirements.", {
    idempotencyKey: "req-001",
  });
  const sub = await client.subscribeEvents({ sessionId: session.session_id });
  console.log(await client.getTerminal(target));
  for await (const ev of sub) {
    if (ev.category === "gap") {
      const recovered = await client.readEvents(session.session_id, { afterSeq: ev.after_seq });
      console.log(recovered.length);
    }
    if (ev.category === "delta") process.stdout.write(String(ev.delta ?? ""));
    if (ev.category === "result") break;
  }
  await sub.close();
} finally {
  await client.close();
}
```

- 分页：`listSessions` / `listSessionsPage` / `iterSessions`。
- 单行接收上限 `8 * 1024 * 1024`：按换行在原始 `Buffer` 上切分统计字节数，UTF-8 多字节跨 chunk 不会误判；超限时 `ProtocolError` 并终止子进程。
- 并发 `close()` 共享同一个关闭 Promise，幂等且不抛异常。

## Go 用法

```go
ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
defer cancel()
client, err := dajieguo.Connect(ctx, dajieguo.Options{
    Workspace: ".", CacheCapacity: 128, WaitTimeout: time.Minute,
    StartupTimeout: 30 * time.Second, InitializeTimeout: 30 * time.Second,
})
if err != nil {
    log.Fatal(err)
}
defer client.Close()

session, err := client.CreateSession(ctx, ".")
target, err := client.StartRunWithOptions(ctx, session.ID, "Summarize these requirements.", dajieguo.StartRunOptions{
    IdempotencyKey: "req-001",
})
result, err := client.WaitRun(ctx, target)
term, err := client.GetTerminal(ctx, session.ID, target.RunID) // term != nil 且 term.Status != "running"
sub, err := client.SubscribeEvents(ctx, dajieguo.EventFilter{SessionID: session.ID})
for ev := range sub.Events() {
    if ev.IsGap() {
        page, _ := client.ReadEventsPage(ctx, dajieguo.EventPageFilter{SessionID: session.ID, AfterSeq: ev.AfterSeq})
        _ = page
    }
    if ev.Category == "result" {
        break
    }
}
_ = result
_ = term
_ = sub.Close()
```

- `WaitRun(ctx, target)` / `WaitRunStrict`：缓存未命中查询 `run/status`，超时时返回的 `*TimeoutError` 同时匹配 `errors.Is(err, context.DeadlineExceeded)` 与 `ErrTimeout`。
- 分页：`ListSessionsPage` / `IterSessions` / `ListSessions`。
- 订阅过滤：`EventFilter` 支持 `SessionID`、`RunID`、`AfterSeq`（十进制字符串）、`ReplayLimit`、`BufferSize`（本地普通事件缓冲条数，默认 512，最小 1）。

## 资源回收与跨平台说明

- 连接关闭、超时或协议失败都会清理挂起请求表与订阅资源；半帧 EOF 归类为 `DisconnectedError`；协议畸形与超大行归类为 `ProtocolError`。
- `bindings/fixtures/fake_stdio_server.py` 是可控假子进程，支持正常、错误映射、幂等慢启动、未知/迟到 id、8 MiB 行边界、半帧 EOF、崩溃、`unresponsive`，以及新增的握手回归模式（`stderr_flood` 2 MiB 洪峰、`slow_init_ok` 0.8s 慢握手、`init_hang` 不答 initialize 但保留 stderr 标记、`init_exit` 写 stderr 后退出码 7）与共享契约模式（`contract` / `contract_burst`，通过 `FAKE_CONTRACT_FIXTURE` 读取契约 JSON）。

## 离线回归、共享一致性样本与发布冒烟

三语言共用 `bindings/fixtures/` 下的 JSON 样本，各自测试套件直接消费同一份文件：

- `sdk_protocol_samples.json`：历史 JSON 样本、未知可选字段容忍、`last_seq` 大整数十进制字符串往返、幂等参数 wire 字段名。
- `sdk_error_cases.json`：结构化错误码 → 各语言异常/错误类型、`category` 映射用例。
- `sdk_version_cases.json`：与 `djg_protocol::ProtocolVersion::supports` 一致的版本兼容矩阵。Rust 侧 `crates/djg-protocol/tests/sdk_fixtures.rs` 也加载同一目录文件断言。
- `sdk_event_recovery_cases.json`：跨语言共享的事件恢复契约样本——实时订阅含重复帧（去重）、显式 `event/gap`（`from_seq`/`to_seq`/`after_seq`/`reason`）、序号跳变合成缺口、取消返回、按 `after_seq`/`replay_limit` 分页与游标翻页、`run_id` 过滤补读、`running` 返回空终态，以及进程断开退出后新建连接按 `run_id` 查询完成终态与中断终态。三端测试还各自以 1500 条突发事件压满小缓冲（以及默认 512 缓冲），断言「无重复交付、无静默丢序号、消费者按顺序看到的每个空缺都已被先前的显式 gap 覆盖」。
- Rust 侧 `crates/djg-cli/tests/stdio_stream_recovery.rs`（跨进程重启持久恢复、孤儿 Running 中断、双会话并发不串流、忙时取消与归属隔离）以及 `--bin djg` 内队列双上限/双车道单测、审批归属与模型接收方边界单测覆盖服务端契约。

一条命令跑完三语言真实子进程测试（分别跑无模型配置、回环模型成功与取消活动运行两个阶段；Python 解释器遵循包要求 3.10+，macOS 上若系统 `python3` 为 3.9 可用 `/opt/homebrew/bin/python3.12` 或设置 `PYTHON`）：

```sh
cargo build --locked -p djg-cli
python3 -B bindings/test_sdk.py target/debug/djg
```

发布冒烟（四合一基础上包含默认开启的 `bindings-handshake` 步骤，用 Python SDK 与 Go SDK 跑真 `djg` 多轮串行/并发握手与五类模拟子进程握手异常/洪峰；`--handshake-rounds` 可调至 20–50 做压测，`--with-bindings-sdk` 追加完整 `bindings/test_sdk.py`）：

```sh
python3 -B scripts/release_smoke.py --handshake-rounds 20
python3 -B scripts/release_smoke.py --with-bindings-sdk --handshake-rounds 30
```

不传参数时默认查找 `target/debug/djg`（Windows 自动查找 `djg.exe`）。测试全部使用临时数据目录 `DAJIEGUO_HOME`，不会读写真实 `~/.dajieguo`。
