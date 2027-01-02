# Dajieguo SDK 客户端

Python、TypeScript／JavaScript 和 Go 客户端使用客户端协议 1.0，通过本机 `djg serve --stdio` 连接引擎。三个客户端支持握手、会话管理与分页、启动（含幂等键）和取消运行、跨缓存淘汰的运行状态/结果查询、流式事件订阅以及终态用量/费用统计。修订号在各语言中都保留为十进制字符串。

先在仓库根目录构建 CLI。把 `target/debug/djg` 放到 PATH，或在客户端选项里传入它的绝对路径。Windows 下可执行文件为 `djg.exe`（未带 `.exe` 时客户端会自动补全查找；`.cmd`/`.bat` 包装脚本在各客户端中也有对应启动处理）。

```sh
cargo build --locked -p djg-cli
```

stdio 服务为每个进程创建独立的会话，退出后结束这些会话。它会读取本机模型和账本配置，调用模型可能产生费用。当前 stdio 预览支持模型消息和运行终态、运行查询与流式事件订阅。内嵌工具和独立交付验证由 Rust SDK 提供。

## 协议能力（`initialize` 的 `capabilities` 广告）

所有帧为 JSON-RPC 2.0 单行 JSON（`\n` 或 `\r\n` 分隔），通知帧没有 `id`，与响应帧严格分开：

- `run/start`：`params` 为 `{ "session_id", "text", "idempotency_key"? }`。wire 字段名为 `idempotency_key`（Python `idempotency_key`、TS `idempotencyKey`、Go `StartRunOptions.IdempotencyKey`）。服务端在同一进程内对相同 key 去重（去重表加锁保护）：重发相同 key 且 `session_id`/`text` 一致时直接返回原 `target`，不重复执行、不重复调用模型；参数不一致返回 `client_code = "invalid_request"` 的 `-32602` 错误。
- `run/status` 与 `run/result`：`params` 为 `{ "run_id", "session_id"? }`。返回的 `result` 与 `run/finished` 通知的 `params` 同构（含 `"event": "run_finished"`、`session_id`、`run_id`、`status` 等），运行未结束时 `status` 为 `"running"`。服务端保留权威终态记录（默认 4096 条，`--result-capacity` 可配，测试也可用环境变量 `DJG_SERVE_RESULT_CAPACITY`），远大于客户端本地缓存；只淘汰最旧终态，活跃运行不淘汰。找不到运行返回 `-32010` + `data.client_code = "run_not_found"`；服务端已淘汰终态返回 `-32010` + `client_code = "result_expired"`。
- `session/list`：不带 `params` 或不带分页参数的老调用仍得到 `{"type":"sessions","sessions":[...]}` 全部列表，结构不变；传 `{ "limit"?, "cursor"? }` 分页时保留 `sessions` 键并追加可选的 `"next_cursor"` 字符串（偏移游标，最后一页省略该键）。
- `event/subscribe`：`params` 为 `{ "session_id", "run_id"?, "after_seq"?, "subscription_id"? }`（`session_id` 支持 `"*"` 表示全部会话）。应答为 `{"type":"subscribed","session_id","watermark_seq","subscription_id"}`；应答之后服务端按过滤条件推送 `method = "session/event"` 的通知帧（若带 `after_seq` 还会先回放其后事件，且回放帧排在订阅应答之后）。`event/unsubscribe`（`{ "subscription_id"? , "session_id"? }`）退订。
  - 指定 `after_seq` 时，应答的 `replay.count` 给出随后回放的帧数。持久帧（包括终态）带十进制字符串 `seq`。普通订阅最多回放最近 1,000 条匹配事件，`replay.truncated` 表示还有较早的匹配事件，`replay.first_seq` 是本次首帧序号。应答之后依次收到回放，随后实时持久帧的序号大于订阅水位。
  - 直接调用 JSON-RPC 时，可再发送带 `replay_until_seq`（含）的 `event/subscribe` 来补读较早历史。缺少 `after_seq` 时从序号 0 开始。一次性补读按顺序返回最早的一页，通过 `replay.next_after_seq` 继续下一页，固定原来的上限。补读不会创建或替换实时订阅。补齐截断部分时可将 `replay_until_seq` 设为原 `replay.first_seq` 减一（使用整数精度）。通配会话只支持实时订阅。
  - `event/gap` 表示服务端事件总线出现积压缺口，`skipped` 是跳过的事件数。直接使用 JSON-RPC 的客户端可以对关心的会话按最近已处理的持久序号补读，同时通过 `run/result` 核对终态。
  - `session/event` 的 `params` 含 `category`（`delta`、`tool`、`status`、`usage`、`result`）、`kind`（如 `text_delta`、`tool_start`、`tool_progress`、`tool_end`、`run_started`、`usage`、`run_finished`）、`session_id`、`run_id`、`subscription_id` 以及对应的 `delta`、`chunk`、`status`、`input_tokens`/`output_tokens`/`total_tokens`/`cost` 等字段。文本增量与工具进度属于可丢弃瞬态事件，慢 stdout 下积压超限会被合并/丢弃；stdout 写队列不会为瞬态通知丢弃应答、`run/finished` 与 `category: "result"` 终态帧。
  - 旧客户端依赖的 `run/finished` 通知仍对所有连接广播，不订阅也会照常收到；不带 `id` 的 `session/event` 会被旧客户端忽略，互不影响。
- 终态与用量字段（D09）：`run/finished` 终态、`run/status`/`run/result` 终态结果与订阅的 result 事件附带 `request_count`（模型回复步数）、`input_tokens`、`output_tokens`、`total_tokens`，以及有定价时的 `cost`（按 `currency` 计价，通常 `currency: "USD"`，单位为该货币主单位）和 `currency`。未定价时省略 `cost`/`currency`（客户端字段为缺省值/None）。`restrictions` 为限制原因列表（如 `budget`、`step_limit`、`length`、`loop_aborted` 等，空时省略），`failure` 为失败类别机器码。
- `model_reply_count` 与旧 `request_count` 都表示已记录的助手回复步数。`model_request_count` 统计账本中已交给适配器的调用，包含明确被拒的调用，排除未发出的预留。一次适配器调用内部可能进行多次 HTTP 往返。`retry_count` 统计已派发的非首次尝试，`failed_request_count` 统计适配器明确报告错误的已派发请求。取消或无法确定结果的请求不计为明确失败。旧版账本记录缺少派发信息时省略账本统计。普通 CLI 的 `--json` 终态提供同样的新字段。
- 取消响应（D10）：stdout 由独立 writer 线程批量写出，请求处理循环将帧放入内存队列，瞬态帧积压有上限。请求读取循环和事件泵分别运行，批次内 `run/cancel` 优先处理，慢 stdout 消费者不会阻塞取消。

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

超时退休的请求 id 会被短暂记住，迟到的响应不会误触发“未知响应 id”协议错误，而是被安全忽略；真正未知的响应 id 才会判定 `ProtocolError` 并终止连接。

## Python 3.10+

```sh
python3 -m pip install ./bindings/python
```

```python
import asyncio
from dajieguo_sdk import Client

async def main():
    async with await Client.connect(
        ".", cache_capacity=128, wait_timeout=60.0
    ) as client:
        session = await client.create_session()
        target = await client.start_run(
            session["session_id"], "Summarize these requirements.", idempotency_key="req-001"
        )
        print(await client.wait_run(target, timeout=60))

asyncio.run(main())
```

- 结果查询与等待：`wait_run(target, timeout=..., raise_on_failure=False)` 本地缓存命中直接返回；未命中时查询 `run/status`（无该能力的老服务端退回纯事件等待），结合本地 `run/finished` 推送即时唤醒与有界轮询直到完成或超时，绝不无限挂起已结束/不存在的任务。`timeout=None` 用构造时的 `wait_timeout`（默认 60 秒）；单次 `timeout` 覆盖默认值。`raise_on_failure=True` 在 `status == "failed"` 时抛出 `TaskFailedError`。也可直接调 `run_status(...)` / `run_result(...)`。
- 分页：`list_sessions(limit=None, cursor=None)` 返回列表；`list_sessions_page(limit=..., cursor=...)` 返回含 `next_cursor` 的分页对象；`async for s in client.iter_sessions(limit=100)` 自动遍历所有页。
- 流式订阅：`sub = await client.subscribe_events(session_id, run_id=None)`，`async for ev in sub` 异步迭代事件字典；`await sub.close()` 或 `async with sub` 幂等退订关闭。
- 事件循环内多协程并发 `await client.close()` 幂等安全；子进程被外部 kill 后挂起请求与 `wait_run` 立即以 `DisconnectedError` 失败。

## TypeScript／JavaScript on Node.js 22+

```sh
npm install ./bindings/typescript
```

```ts
import { Client } from "@dajieguo/sdk";

const client = await Client.connect({
  workspace: ".",
  cacheCapacity: 128,
  waitTimeoutMs: 60_000,
});
try {
  const session = await client.createSession();
  const target = await client.startRun(session.session_id, "Summarize these requirements.", {
    idempotencyKey: "req-001",
  });
  console.log(await client.waitRun(target, { timeoutMs: 60_000 }));

  const sub = await client.subscribeEvents(session.session_id);
  for await (const ev of sub) {
    if (ev.category === "delta") process.stdout.write(String(ev.delta ?? ""));
    if (ev.category === "result") break;
  }
  await sub.close();
} finally {
  await client.close();
}
```

- 分页：`listSessions({ limit, cursor })` / `listSessions(limit, cursor)` 返回当前页数组；`listSessionsPage(...)` 返回 `{ sessions, next_cursor }`；`for await (const s of client.iterSessions({ limit: 100 }))` 遍历全部页。
- 单行接收上限统一为 `8 * 1024 * 1024`（8 MiB）：按换行在原始 `Buffer` 上切分统计字节数，UTF-8 多字节跨 chunk 不会按字符数误判。超限时以 `ProtocolError` 拒绝挂起请求并关闭/终止子进程连接，不会挂死。
- 并发 `close()` 共享同一个关闭 Promise，幂等且不抛异常。

## Go 1.22+

在自己的 Go 模块中引用检出的客户端。把示例里的路径替换为实际仓库路径。

```sh
go mod edit -require=github.com/dajieguo-dev/dajieguo/bindings/go@v0.0.0
go mod edit -replace=github.com/dajieguo-dev/dajieguo/bindings/go=/path/to/dajieguo/bindings/go
```

```go
package main

import (
    "context"
    "fmt"
    "log"
    "time"

    "github.com/dajieguo-dev/dajieguo/bindings/go"
)

func main() {
    ctx, cancel := context.WithTimeout(context.Background(), time.Minute)
    defer cancel()
    client, err := dajieguo.Connect(ctx, dajieguo.Options{
        Workspace: ".", CacheCapacity: 128, WaitTimeout: time.Minute,
    })
    if err != nil {
        log.Fatal(err)
    }
    defer client.Close()
    session, err := client.CreateSession(ctx, ".")
    if err != nil {
        log.Fatal(err)
    }
    target, err := client.StartRunWithOptions(ctx, session.ID, "Summarize these requirements.", dajieguo.StartRunOptions{
        IdempotencyKey: "req-001",
    })
    if err != nil {
        log.Fatal(err)
    }
    result, err := client.WaitRun(ctx, target)
    fmt.Println(result.Text, err)
}
```

- `WaitRun(ctx, target)` 在缓存未命中时查询服务端 `run/status` 并等待事件或超时；外层 ctx 或 `Options.WaitTimeout` 限制最长等待，超时时返回的 `*TimeoutError` 同时匹配 `errors.Is(err, context.DeadlineExceeded)` 与 `ErrTimeout`。`WaitRunStrict` 在终态失败时额外返回 `*TaskFailedError`。
- 分页：`ListSessionsPage(ctx, PageOptions{Limit, Cursor})` 返回 `SessionPage{Sessions, NextCursor}`；`IterSessions(ctx, pageSize, fn)` 遍历全部页；`ListSessions(ctx)` 不带分页参数保持原行为。
- 订阅：`sub, err := client.SubscribeEvents(ctx, EventFilter{SessionID: sid, RunID: rid})`，通过 `for ev := range sub.Events()` 或 `sub.Next(ctx)` 消费，结束后 `sub.Close()`（可重复调用）。

## 资源回收与跨平台说明

- 三客户端连接关闭、超时或协议失败都会清理挂起请求表；半帧 EOF（输出半行 JSON 后退出）归类为 `DisconnectedError`/`Disconnected` 类错误；协议畸形与超大行归类为 `ProtocolError`。
- 测试避免硬编码 POSIX `kill -9`：POSIX 下验证 SIGKILL 路径，Windows 下使用 `process.kill()` / `Process.Kill()` / 子进程自退出等跨平台方式终止进程。路径测试覆盖 Windows 反斜杠路径字符串、中文目录与带空格目录（含复制到中文/空格目录的可执行文件作为 `cwd`/可执行路径启动）。

## 离线回归与共享一致性样本

三语言共用 `bindings/fixtures/` 下的 JSON 样本：

- `sdk_protocol_samples.json`：历史 JSON 样本、未知可选字段容忍、`last_seq` 大整数十进制字符串往返、幂等参数 wire 字段名。
- `sdk_error_cases.json`：结构化错误码 → 各语言异常/错误类型、`category` 映射用例（通过假子进程走真实 JSON-RPC 错误帧映射验证）。
- `sdk_version_cases.json`：与 `djg_protocol::ProtocolVersion::supports` 一致的版本兼容矩阵。Rust 侧 `crates/djg-protocol/tests/sdk_fixtures.rs` 也加载同一目录文件断言。
- `fake_stdio_server.py`：各语言测试共用的可控假 stdio 服务端，用于模拟超大行、半帧 EOF、非法 JSON、未知/迟到响应 id、无响应进程与异常退出。

一条命令跑完三语言真实子进程测试（分别跑无模型配置、回环模型成功与取消活动运行两个阶段）：

```sh
cargo build --locked -p djg-cli
python3 -B bindings/test_sdk.py target/debug/djg
```

不传参数时默认查找 `target/debug/djg`（Windows 自动查找 `djg.exe`）。测试全部使用临时数据目录 `DAJIEGUO_HOME`，不会读写真实 `~/.dajieguo`。CI 的 `sdk` job 在 Linux、macOS、Windows 上自动执行这套回归（macOS/Linux 与有 gcc 的环境跑 `go test -race`）。
