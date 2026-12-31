# Dajieguo SDK 客户端

Python、TypeScript／JavaScript 和 Go 客户端使用客户端协议 1.0，通过本机 `djg serve --stdio` 连接引擎。三个客户端都支持握手、会话管理、启动和取消运行，以及等待指定运行结束。修订号在各语言中都保留为十进制字符串。

先在仓库根目录构建 CLI。把 `target/debug/djg` 放到 PATH，或在客户端选项里传入它的绝对路径。Windows 下可执行文件为 `djg.exe`。

```sh
cargo build --locked -p djg-cli
```

stdio 服务为每个进程创建独立的会话，退出后结束这些会话。它会读取本机模型和账本配置，调用模型可能产生费用。当前 stdio 预览支持模型消息和运行终态。内嵌工具、独立交付验证和持久订阅由 Rust SDK 或后续协议版本提供。参见[协议范围](../docs/design.md#runtime-preview)。

## Python 3.10+

```sh
python3 -m pip install ./bindings/python
```

```python
import asyncio
from dajieguo_sdk import Client

async def main():
    async with await Client.connect(".") as client:
        session = await client.create_session()
        target = await client.start_run(session["session_id"], "Summarize these requirements.")
        print(await client.wait_run(target, timeout=60))

asyncio.run(main())
```

## TypeScript／JavaScript on Node.js 22+

```sh
npm install ./bindings/typescript
```

```ts
import { Client } from "@dajieguo/sdk";

const client = await Client.connect({ workspace: "." });
try {
  const session = await client.createSession();
  const target = await client.startRun(session.session_id, "Summarize these requirements.");
  console.log(await client.waitRun(target, { timeoutMs: 60_000 }));
} finally {
  await client.close();
}
```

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
    client, err := dajieguo.Connect(ctx, dajieguo.Options{Workspace: "."})
    if err != nil {
        log.Fatal(err)
    }
    defer client.Close()
    session, err := client.CreateSession(ctx, ".")
    if err != nil {
        fmt.Println(err)
        return
    }
    target, err := client.StartRun(ctx, session.ID, "Summarize these requirements.")
    if err != nil {
        fmt.Println(err)
        return
    }
    result, err := client.WaitRun(ctx, target)
    fmt.Println(result, err)
}
```

等待超时只结束本地等待。用同一个运行目标调用 `cancel_run`、`cancelRun` 或 `CancelRun` 可请求停止服务端运行。客户端保留最近 128 个终态，方便在收到快速响应后再等待结果。

## 离线回归

下列测试通过真实子进程握手、打开两个会话并匹配各自的终态，同时校验工作区范围和进程退出。测试用临时数据目录，分别覆盖未配置模型、回环模型成功和取消活动运行。需要 Python、Node.js 和 Go。

```sh
python3 -B bindings/test_sdk.py target/debug/djg
```
