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

From a Dajieguo checkout, run the check with Rust 1.100+ and Python 3.9+. It creates a separate Cargo project in a temporary directory, copies the complete example source, and uses the current checkout for the SDK and plugin dependencies. After fetching dependencies, the build and the example run offline.

在大结果仓库中使用 Rust 1.100+ 和 Python 3.9+ 执行下列命令。脚本会在临时目录创建独立 Cargo 工程，复制完整示例源码，并使用当前检出版本的 SDK 和插件。预取依赖后离线编译与运行。

```sh
python3 -B scripts/check-standalone-sdk.py
```

To reproduce the v0.25.3 fixes, use the fixed commit below. The script checks out that commit into a fresh clone and reads the example and both dependency crates from it. Git handles the repository's SHA-256 object format.

要复现 v0.25.3 的修复，运行下面的固定提交检查。脚本会新建 Git 克隆并核对提交号，示例和两个依赖包都取自同一次检出。Git 负责读取仓库的 SHA-256 对象格式。

```sh
python3 -B scripts/check-standalone-sdk.py \
  --git-url https://github.com/dajieguo-dev/dajieguo.git \
  --rev 4cdbcb527597b14b820d7622e9ff8b87aad48c780270133fa89f424efc54ac33
```

Expect three runs with one write apiece, matching file digests, checkpoint restoration, rejection of the sneaky `total != 49` implementation by the host verifier (which checks equivalence to `total >= 50`, monotonicity, and boundary/negative/larger amounts in addition to 49/50/51), a failed verification for the model's false claim, policy denials, and zero requests when the task exceeds its budget. The run uses a scripted model and requires zero approvals.

预期结果包括连续三次各写入一次且文件摘要一致、成功恢复检查点、`total != 49` 反例被宿主验证器拒绝（宿主验证除 49/50/51 外还检查与 `total >= 50` 的语义等价、单调性以及边界/负数/更大金额样本）、模型虚报被独立验证识别、受限操作被拒绝，以及预算不足时零请求。示例使用脚本模型，全程零审批。
