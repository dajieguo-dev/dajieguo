# 主循环策略基准测试（`djg-strategy-bench`）

在真实的 `djg_core::Harness` 与 `Agent` 循环上，对比大结果主循环各项执行与恢复策略的延迟、顺序一致性、上下文保留与恢复开销。测试结果用于确定 `RuntimeSettings::default()` 的默认策略；用户也可以在桌面端「设置 → Agent → 执行与恢复策略」中自行调整或一键恢复默认。

## 运行方式

```bash
# 运行全部 6 组对比测试并输出 Markdown 表格
cargo run -p djg-strategy-bench

# 输出 JSON 供脚本或后续回归比较使用
cargo run -p djg-strategy-bench -- --json

# 校验默认配置是否与基准测试胜出策略一致
cargo test -p djg-strategy-bench
```

## 最新实测结果

### 1. 工具并发调度（`tool_dispatch_strategy`）

场景：同一批包含 4 个异构延迟只读工具（`90ms` / `15ms` / `20ms` / `15ms`）+ 1 个独占屏障工具（`25ms`）+ 1 个尾随只读工具（`15ms`），`max_parallel_tools = 2`。

| Scenario | Strategy | Default | Wall (ms) | Ordered Commit | Ordered Approval | Overlapping Approvals |
| --- | --- | :---: | ---: | :---: | :---: | ---: |
| heterogeneous_no_approval | `rolling_ordered` | YES | 136 | true | true | 0 |
| heterogeneous_no_approval | `parallel_ordered` |  | 136 | true | true | 0 |
| heterogeneous_no_approval | `batch` |  | 161 | false | true | 0 |
| heterogeneous_no_approval | `serial` |  | 193 | true | true | 0 |
| heterogeneous_10ms_approval | `rolling_ordered` | YES | 170 | true | true | 0 |
| heterogeneous_10ms_approval | `parallel_ordered` |  | 173 | true | true | 1 |
| heterogeneous_10ms_approval | `batch` |  | 209 | false | true | 2 |
| heterogeneous_10ms_approval | `serial` |  | 266 | true | true | 0 |

结论：默认采用 **`rolling_ordered`（滚动有序）**。与 `batch` / `serial` 相比显著降低异构延迟下的总耗时，与 `parallel_ordered` 耗时基本持平，同时保持顺序审批（`overlapping_approvals = 0`）与模型顺序提交结果。

### 2. 超限前先裁剪长工具输出（`overflow_prune_tool_outputs`）

场景：3 个超长只读工具输出（各约 16k 字符）触发 `LlmError::ContextOverflow`。

| Prune Enabled | Default | LLM Requests | Head/Tail Preserved | Token Reduction | Disk Events Intact |
| :---: | :---: | ---: | :---: | ---: | :---: |
| false |  | 4 | false | 95.0% | true |
| true | YES | 3 | true | 67.8% | true |

结论：默认 **`true`**。先保留工具输出首尾并在同一步重试，可避免一次额外的摘要压缩请求（`3` vs `4`）且不改动落盘原始事件。

### 3. 压缩后保留近期用户原话（`retain_recent_users_after_compaction`）

场景：回合内发生压缩并覆盖了本回合的 3 条用户指令，同时更早存在不应被重新打开的历史用户消息。

| Retain Enabled | Default | Kept / Total | Extra Tokens | Respects Turn Floor |
| :---: | :---: | :---: | ---: | :---: |
| false |  | 0/3 | 0 | true |
| true | YES | 3/3 | 19 | true |

结论：默认 **`true`**。仅用极小 Token 增量补回本回合被摘要覆盖的用户原话，且严格不越过 `history_floor`。

### 4. 回合结束时提交已就绪后台摘要（`commit_ready_summary_on_stop`）

场景：在 `[75%, 100%)` 预算区间内启动前缀复用后台摘要，本回合终稿完成时总 Token 跨过预算阈值。

| Commit On Stop | Default | Installed At Turn End | Extra LLM Calls On Stop |
| :---: | :---: | :---: | ---: |
| false |  | false | 0 |
| true | YES | true | 0 |

结论：默认 **`true`**。自然结束时直接提交已完成的后台摘要，不额外调用模型。

### 5. 回合结束前处理系统通知（`drain_system_mail_before_stop`）

场景：回合执行期间同时到达一条 `Inbound::Injected` 系统通知和一条用户排队消息。

| Drain Before Stop | Default | Turn Handling Mail | User Queue Preserved |
| :---: | :---: | ---: | :---: |
| false |  | 2 | true |
| true | YES | 1 | true |

结论：默认 **`true`**。在当前回合内立即消费待处理的系统通知，同时不抢占用户排队消息顺序。

### 6. 截断工具调用处理（`truncated_tool_calls`）

场景：模型因 `FinishReason::Length` 截断了一批 3 个工具调用。

| Policy | Default | Error Tool Results | Recovery Requests | Recovered Cleanly |
| --- | :---: | ---: | ---: | :---: |
| `regenerate` | YES | 0 | 1 | true |
| `fail_each` |  | 3 | 1 | true |

结论：默认 **`regenerate`（重新生成）**。避免 3 条错误占位结果污染上下文历史，同样只需 1 次恢复请求即可干净完成。
