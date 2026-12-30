# Reproducible tasks · 可复现示例

Use a checkout of this project. Run the commands from its root. Examples 2 and 3 and the run commands in example 4 need a configured model and can incur fees. Review the sample before sending it to any provider.

在仓库根目录执行。第 2、3 项和第 4 项的 run 命令需要已配置的模型，可能计费。先核对示例内容，再交给模型。

### 1 · Unattended edits / 无人值守修改

```sh
cargo run --locked -p djg-cli -- demo --auto
```

The same edit runs in two isolated sessions. The first writes the fix, restores the checkpoint and verifies every byte. The second blocks the edit under a read-only policy. Any approval or question fails the demo. Run `demo` without `--auto` for the approval walkthrough.

两个独立会话尝试相同的修改。第一个会话自动写入，从恢复点还原并逐字节核对。第二个会话启用只读沙箱，写入自动被拒绝。出现审批或提问即失败。去掉 `--auto` 可体验原有的逐步审批流程。

### 2 · Staged review / 审查暂存区

With `djg` installed, run this in a POSIX shell. The subshell creates its own temporary Git repository. It prints its location so you can inspect and remove it afterwards.

安装 `djg` 后在 POSIX 终端执行。子进程在临时目录建库并显示路径，方便你检查后自行清理。

```sh
(
  set -eu
  project=$(mktemp -d)
  cd "$project"
  pwd
  git init -q
  printf '%s\n' 'def free_shipping(total):' '    return total >= 50' > shipping.py
  git add shipping.py
  git -c user.name=Demo -c user.email=demo@example.invalid commit -qm baseline
  printf '%s\n' 'def free_shipping(total):' '    return total > 50' > shipping.py
  git add shipping.py
  djg exec review --staged --focus 'Free shipping starts at exactly 50. Check boundary cases.'
  git diff --cached
)
```

A useful review flags the change for exactly 50. Values 49 and 51 behave as before. Verify the diff yourself. 有用的审查应指出恰好 50 时行为改变，49 和 51 的结果保持不变。请自己复核差异。

### 3 · Compare two approaches / 比较两种方案

Open the sample repository in the desktop app. Compare two models using the same request. Ask each to propose tests for 49, 50 and 51 without changing files. Compare their expected outputs, then inspect usage in the cost center. Each model receives the prompt separately.

在桌面端打开刚才的示例仓库。用同一条请求比较两个模型，让它们分别为 49、50、51 设计测试，先不写文件。对照预期结果，再去成本中心看用量。每个模型都会收到一次独立请求。

### 4 · Compose plugins / 组合插件

```sh
djg plugins
djg run --allow-tool read --allow-tool glob --allow-tool grep "Trace the CLI entry point"
djg run --mode auto --sandbox read-only --allow-tool read --allow-tool grep "Find the shipping rule"
cargo test --locked -p djg-plugins --test plugins
```

These run flags apply to this invocation and its child agents. An allowlist limits tool names. It cannot grant permission. Denials win. An optional `--confirm-tool` rule requires a person even with `--yes` and fails closed in auto mode. A tool may have several capabilities, so keep the sandbox and permission rules in place.

`--allow-tool`、`--deny-tool`、`--confirm-tool` 都能重复使用，也支持 `exec run` 和 `exec review`。只影响本次进程及其子任务。允许名单与已有权限取交集，禁止优先，强制确认不能通过 `--yes` 跳过，全自动模式会拒绝。工具名无法限定命令内部的行为，仍需使用沙箱与权限规则。

[Runnable Rust example / 可运行的 Rust 示例](../crates/djg-plugins/tests/plugins.rs) · [Default plugins / 默认插件](../crates/djg-plugins/src/plugins.rs)

### 5 · Independent workspaces / 独立工作区

This example runs offline and creates a workspace before linking any project. It uses a temporary data directory.

示例离线运行，先创建没有关联目录的工作区，再加入三个目录。数据保存在临时目录。

```sh
(
  set -eu
  demo=$(mktemp -d)
  trap 'rm -rf -- "$demo"' EXIT
  export DAJIEGUO_HOME="$demo/data"
  mkdir "$demo/web" "$demo/api" "$demo/docs"
  id=$(djg workspace create --name shop | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
  djg workspace --id "$id" add "$demo/web" "$demo/api" "$demo/docs"
  djg workspace list
  djg workspace --id "$id" show
  djg workspace --id "$id" disable
  djg workspace --id "$id" init
)
```

In the desktop sidebar, use **Workspaces → Manage workspaces** to create, open, edit, archive or restore a workspace. Use `djg run --workspace ID` to start a conversation from the CLI. The workspace JSON includes `memory_file` and `working_directory`.

桌面端从侧栏「工作区 → 管理工作区」创建、切换、编辑、归档和恢复。CLI 用 `djg run --workspace ID` 开始对话。工作区 JSON 中的 `memory_file` 和 `working_directory` 分别给出记忆和默认工作目录的位置。

### 6 · Standalone Rust SDK example / 独立 Rust SDK 示例（T07）

Run the standalone package directly without inheriting the repository workspace (zero account, zero API key, zero approval callbacks):

直接运行不继承主仓库 workspace 的独立示例包（免账号、免密钥、零审批回调）：

```sh
CARGO_TARGET_DIR=/tmp/djg-example-target cargo run --manifest-path examples/unattended-shipping/Cargo.toml
rm -rf /tmp/djg-example-target
```

To test from an empty directory outside this repository using a pinned commit (`git rev-parse HEAD`):

也可以在仓库外的空目录中固定提交引用复现：

```toml
[workspace]

[package]
name = "my-unattended-agent"
version = "0.1.0"
edition = "2024"

[dependencies]
djg-sdk = { git = "https://github.com/dajieguo-dev/dajieguo.git", rev = "e48f1dfa785a65a761effab0ac30573dc549d5c55d973cc58b76ff1dddfba761" }
djg-plugins = { git = "https://github.com/dajieguo-dev/dajieguo.git", rev = "e48f1dfa785a65a761effab0ac30573dc549d5c55d973cc58b76ff1dddfba761" }
tokio = { version = "1", features = ["rt-multi-thread", "macros", "time"] }
serde_json = "1"
```

Verify the standalone example runs T09 (three consecutive unattended shipping fixes + checkpoint restore + false-claim counterexample) and T06 (read-only, verifier edit denial, outside write denial, unauthorized fetch denial, mandatory confirmation denial, zero-request budget guard):

```sh
cargo run --locked   # or `cargo run` on the first run to resolve Cargo.lock
```
