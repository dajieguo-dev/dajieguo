# 大结果插件开发指南

适用于包含插件中心的 main 分支源码。先确定扩展要在哪里运行，再选仓库。下文假设各仓库位于同一父目录，互为独立的 Git 仓库。

| 要做的事 | 提交位置 | 用户怎样启用 |
| --- | --- | --- |
| 随主版本发布的模型协议、工具组、存储等 | `dajieguo/crates/djg-plugins` | 桌面与 CLI 共用 `default_plugins()` |
| 可热更新的工作流、提示、工具限制 | [dajieguo-plugins](https://github.com/dajieguo-dev/dajieguo-plugins) | 设置 → 插件中心，按 ID 选用 Rust 编译的 Wasm |
| 自定义工具、模型适配器、提示片段、权限限制等 Rust 实现 | [dajieguo-plugins](https://github.com/dajieguo-dev/dajieguo-plugins) | 宿主选择 Cargo feature，编译后在启动时组装 |
| 独立进程或 HTTP 服务提供工具 | [dajieguo-mcp](https://github.com/dajieguo-dev/dajieguo-mcp) | 设置 → MCP，选择开放项目并确认服务 |
| 可复用的操作步骤和参考材料 | [dajieguo-skills](https://github.com/dajieguo-dev/dajieguo-skills) | 安装选中的 `SKILL.md` 目录，在设置 → 技能管理 |

给已安装的桌面应用增加一个外部工具，优先选 MCP。只需要教模型怎样完成一项任务，选技能。需要访问引擎接口，才引入进程内 Rust 代码。工作流使用下述 Wasm 接口热加载。宿主不扫描原生动态库，也未开放通用的桌面 UI 插槽。把社区仓库放在旁边不会改变官方发行版。

## 1. 跑通第一轮

需要 Rust ≥ 1.100，使用两个匹配的源码版本。下面的命令在主仓库根目录的 POSIX shell 中执行，使用临时数据目录，无需模型或密钥。Windows 可参考[贡献指南](../CONTRIBUTING.md)设置临时目录。

```sh
(
  set -eu
  sandbox=$(mktemp -d)
  trap 'rm -rf -- "$sandbox"' EXIT
  export DAJIEGUO_HOME="$sandbox/home"
  cargo run --locked -p djg-cli -- plugins
  cargo test --locked -p djg-plugins --test plugins
  cd ../dajieguo-plugins
  cargo run --example inspect --features evidence,no-exec
  cargo test --all-features
)
```

第一条命令只解析主版本的安装顺序，不启动服务。社区示例会实际启动隔离的内核，输出应额外出现 `community.evidence` 和 `community.no-exec`。去掉 `--features evidence,no-exec` 再运行，两个 ID 应消失。`djg plugins` 不列出运行时的 MCP 工具或技能。

### 1.1 通过插件中心切换工作流

「设置 → 插件中心」先展示离线清单。点击「刷新清单」获取 [main/catalog-v2.json](https://github.com/dajieguo-dev/dajieguo-plugins/blob/main/catalog-v2.json)。展开卡片检查版本、摘要和发送给模型的提示。首次选「安装并启用」，之后可在输入区工具菜单切换到已安装的工作流或主版本。工作流互斥，切换时保留附加插件。设置中的「停用全部社区插件」也会解除附加限制。

以下命令供 Agent 在隔离目录中验证。只有 refresh 访问 GitHub。无参数的 `djg plugins` 保留原有输出，子命令返回社区清单 JSON。

```sh
(
  set -eu
  root=$(mktemp -d)
  trap 'rm -r -- "$root"' EXIT
  export DAJIEGUO_HOME="$root/home"
  djg plugins list
  djg plugins refresh
  djg plugins enable codex
  djg plugins enable no-exec
  djg plugins enable dsh
  djg plugins disable codex
  djg plugins remove codex
  djg plugins default
)
```

刷新只更新候选版本。清单有更高版本时执行 `djg plugins update dsh`，用 `djg plugins rollback dsh` 退回上一个安装版本。移除会清除本地安装和回退副本。状态仅限本机，影响该数据目录下的所有会话。正在运行的回合继续使用原版本。在其运行期间启动的子回合继承该版本。桌面端每秒检查本地状态变化。

### 1.2 指定上游版本

主端清单里的 `version` 是大结果适配包版本。每个适配包可对应多个上游版本。查看 `djg plugins list` 返回的 `releases`，在插件中心展开「查看提示与版本」，点击相应标签旁的「同步并切换」。命令行用 `djg plugins enable codex --upstream 0.180.0` 或 `djg plugins enable dsh --upstream dsh-v0.4.0-rc.2`。旧清单用户需先刷新。主端向上游 Git 仓库只读核验标签和提交，使用本地适配包。普通启用离线复用上次选择。更新适配包时保留上游标签。标签改指、未知版本或请求失败均不会覆盖当前安装。

### 1.3 发布可热更新的 Rust 插件

1. 参考 [Codex 示例](https://github.com/dajieguo-dev/dajieguo-plugins/tree/main/plugins/codex) 和 [ABI 定义](https://github.com/dajieguo-dev/dajieguo-plugins/blob/main/live_abi.rs)，在社区仓库新增 `plugins/<id>/live.rs` 和 `live.json`。使用小写 ASCII 字母、数字和连字符命名。工作流用 `harness`，可组合的附加能力用 `addon`。提供中英文说明、版本数组及模型提示列表。
2. 实现 `decide(state: u32) -> u32`。最低四位依次表示上一批工具全失败、重复读取相同结果、本轮已有成功编辑、当前规划模式。用 `policy` 返回提示序号、并发上限、输出上限（单位为 1024 字符）和工具限制。前三项的零值分别代表不追加提示、不限并发和不限输出。非零上限与宿主限制取较小值。工具限制在全部状态必须一致。
3. 工作流实现 [驱动接口](../crates/djg-core/src/plugin/driver.rs) 对应的 `drive(state, signal)`，返回宿主动作和下一状态。参考[社区贡献指南](https://github.com/dajieguo-dev/dajieguo-plugins#提交一个热加载插件)。宿主用状态 0 开始，验证全部可达边，禁止工作流越过独占屏障、审批、取消和执行上限。附加插件不能注册回合驱动。
4. 在社区仓库执行 `rustup target add wasm32-unknown-unknown`、`python3 -B build_catalog.py`、`cargo test --all-features`，将源码和生成的 `catalog-v2.json` 一起提交。已有 ID 不得换类型或复用版本发布不同内容。每次改动递增版本。整个清单最多 48 个默认包和 96 个额外版本，合计 512 KiB。更新主版本离线副本时将已审查的清单复制到 [bundled.json](../crates/djg-plugins/src/community/bundled.json)，并运行 `cargo test -p djg-plugins --lib community::`。
5. [宿主](../crates/djg-plugins/src/community/runtime.rs) 校验模块摘要、拒绝导入，在独立实例中以 128 KiB 内存和一万燃料为上限预演每个输入。模块拿不到消息、文件或网络，所选提示仍会发往模型。清单依赖 HTTPS 与仓库维护者，摘要无法独立认证作者。请审阅提示和源码。不要把工具过滤作为系统沙箱使用。

## 2. 增加编译进宿主的社区 Rust 插件

以提示片段为例，目标是让模型在交付时区分已验证的结果和待验证项。以下代码可放在社区仓库的 `plugins/evidence/mod.rs`。新插件请换一个独立的目录和 ID。

```rust
use std::sync::Arc;

use djg_core::{PromptContext, PromptSection};
use djg_plugins::AppPlugin;

const ID: &str = "community.evidence";

struct Evidence;

impl PromptSection for Evidence {
    fn id(&self) -> &str {
        ID
    }

    fn order(&self) -> i32 {
        25
    }

    fn render(&self, _: &PromptContext<'_>) -> Option<String> {
        Some("Report what you verified and identify any checks you could not run.".into())
    }
}

pub fn plugin() -> AppPlugin {
    AppPlugin::new(ID, |mut builder, _| {
        builder.section(Arc::new(Evidence));
        Ok(builder)
    })
    .requires(&["prompts"])
}
```

1. 在社区仓库的 `Cargo.toml` 为每个插件声明独立 feature，例如 `evidence = []`，保持 `default = []`。额外依赖尽量用 `optional = true` 并由对应 feature 激活。
2. 在 `src/lib.rs` 用相同的 `#[cfg(feature = "evidence")]` 保护模块声明和注册表中的 `evidence::plugin`。创建文件本身不会注册插件。若依赖另一社区插件，同时声明 Cargo feature 依赖和 `.requires(&["community.…"])`。
3. 用单个 feature、默认组合和全部 feature 分别测试。确认 `harness.plugins()` 有预期 ID，再断言提示词、工具可见性或协议等实际效果。新增测试放在社区仓库的 `tests/`。
4. 写明会访问的数据、潜在副作用、支持的平台、验证和停用步骤。禁用时去掉相应 feature 并重新编译。Cargo 会合并依赖图中启用的 feature，必要时用 `cargo tree -e features` 查来源。

### 接到自己的宿主

例如在两个仓库旁新建一个宿主 crate，其 `Cargo.toml` 可引用同一份主项目源码，避免不同来源的同名 Rust 类型互不兼容。

```toml
[dependencies]
djg-core = { path = "../dajieguo/crates/djg-core" }
djg-plugins = { path = "../dajieguo/crates/djg-plugins" }
djg-community-plugins = { path = "../dajieguo-plugins", features = ["evidence"] }
tokio = { version = "1", features = ["rt-multi-thread"] }
```

```rust
fn start(paths: djg_plugins::AppPaths, rt: tokio::runtime::Handle)
    -> djg_core::Result<djg_plugins::App>
{
    let plugins = djg_community_plugins::with_community(djg_plugins::default_plugins())?;
    djg_plugins::boot_with_plugins(paths, rt, plugins)
}
```

由宿主持有 Tokio 运行时和返回的 `App`。测试时传 `AppPaths::at(临时目录)`，正常退出时参考 [CLI](../crates/djg-cli/src/main.rs) 关闭子进程及运行时。定制桌面端或 CLI 时在对应前端 crate 中接入，路径按其 `Cargo.toml` 所在位置调整。不要给 `djg-plugins` 反向添加社区依赖，否则形成依赖环。官方构建不依赖相邻仓库。

## 3. 理解安装和运行边界

- [PluginSet](../crates/djg-core/src/plugin.rs) 接收 `add`、`replace` 和 `remove`。ID 区分大小写，不能为空、重复、含控制字符或带首尾空白。替换保留位置，必须重新声明依赖。缺失依赖和环在执行安装器前报错。每步选最早注册且依赖已满足的插件。
- [AppPlugin](../crates/djg-plugins/src/plugins.rs) 是 `Plugin<Services>`。安装闭包只执行一次，接收 `HarnessBuilder` 和 `&mut Services`，返回 `Result<HarnessBuilder>`。需要运行时访问配置等资源时克隆对应的 `Arc`。安装失败没有事务回滚，避免安装时联网、写用户文件或启动常驻线程。
- [HarnessBuilder](../crates/djg-core/src/harness/mod.rs) 在 `try_build` 检查静态工具名、协议、钩子名和提示片段 ID。插件 ID 与组件名称独立。`requires` 决定插件安装顺序，提示片段按 `order()` 排列，钩子按 `priority()` 排列。示例中的 25 位于默认 `tools` 和 `custom` 之间。
- [boot_with_plugins](../crates/djg-plugins/src/boot.rs) 在安装后绑定账本、权限版本和 `permission` 钩子。随后启动记录器，并按配置启动 MCP。使用真实数据目录可能启动已确认的服务。调试时务必隔离数据。

| 扩展点 | 注册方法 | 编写时的约束 |
| --- | --- | --- |
| [工具和工具来源](../crates/djg-core/src/tool.rs) | `tool`、`tool_source` | `Tool` 提供稳定名称、描述和对象参数 Schema，执行时重新校验。`ToolSource` 按会话返回工具，避免重名。 |
| [模型适配器](../crates/djg-core/src/llm.rs) | `adapter` | 协议名唯一。用合成响应测试流式输出、工具参数、用量、取消和失败。 |
| [系统提示](../crates/djg-core/src/prompt.rs) | `section` | 不适用时返回 `None`。保持固定内容稳定，避免把密钥和无关项目数据发给模型。 |
| [钩子](../crates/djg-core/src/hook.rs) | `hook` | 使用独立名称，避免阻塞。不得占用宿主的 `permission`。 |
| [工具过滤与权限](../crates/djg-plugins/src/permission/extension.rs) | `tool_filter`、`services.restrict` | 过滤器取交集。策略只可继承、强制人工确认或拒绝。动态规则更新时同步改变 `revision()`。 |
| 单例实现 | `store`、`sandbox`、`providers`、`skills` 等 | 同一单例重复注册会被拒绝。用 `PluginSet::replace` 显式替换提供它的具名插件。 |

只替换单个已注册组件时，在依赖它的插件中调用 `replace_tool`、`replace_adapter` 或 `replace_section`。找不到原组件会报错。参考[主项目集成测试](../crates/djg-plugins/tests/plugins.rs)。

### 完整回合驱动

独立驱动只需依赖 `djg-protocol`、`async-trait` 及实现所需的 JSON 库。宿主通过 `AppPlugin::new("example.driver", |b, _| Ok(b.agent_driver(Arc::new(MyDriver))))` 接入。可直接运行 [驱动集成测试](../crates/djg-core/tests/driver.rs) 查看多模型评审、工具拒绝、检查点、异常和取消。

实现 `AgentDriver::id` 与 `advance`。每次收到 `DriverRequest`，返回 `Transition`。初始状态是 JSON null，首个事件是 `Started`。每次推进占一步，给最终 `Finish` 留出步数。模型返回工具时，下一次只能选择执行原批次、拒绝原批次或终止失败。直接调用工具时从 `Started` 或 `Context` 复制身份，传入对象参数。等待操作必须允许被取消，驱动不得持有其他回合状态。独立的 `Workflow` 槽位保留给受限策略，原 Wasm 插件无需重编译。

工具可用 `extra_effects` 追加行为。旧实现保留原分类。静态工具修改描述、参数或行为时递增 `definition_revision`。同一插件有多个动态来源时建议实现稳定且唯一的 `source_id`。审批钩子需要完整定义时实现 `pre_resolved_tool`，默认实现转发到已有的 `pre_tool`。

### 权限审查

原生 Rust 插件与宿主同权。审查源码、构建脚本和依赖后再构建。工具审批约束引擎发起的调用，无法隔离任意原生代码。

- 如实选择 `ToolKind`。内置策略对 `Other`、`Think`、`Agent` 默认放行，不要把文件、命令或网络操作归入这些类别。仅设置类别也不会自动实现沙箱或恢复点。
- 文件工具在 `intent` 给出真实路径和副作用，实现 `context_paths`。遍历目录时实现 `lists_tree` 并主动跳过排除路径。处理取消、超时和输出上限。涉及写入的操作优先复用现有工具。
- `ToolFilter` 只限制被过滤的工具。隐藏 `bash` 无法约束其他进程的行为。涉及外部工具别名时还要考虑延迟调用入口。用父子会话、规划模式、无人值守和拒绝路径验证限制。
- 不把密钥写进参数、代码、测试快照或错误消息。面向用户的主项目文字走 `::djg_l10n::t!`，同步英文翻译。

## 4. 提交主版本插件

主版本通用能力在 [default_plugins](../crates/djg-plugins/src/plugins.rs) 注册。新增内置工具组在 [tools::GROUPS](../crates/djg-plugins/src/tools/mod.rs) 末尾追加，加载器会按表自动注册。保持现有顺序以免扰动提示词缓存。检查插件依赖和专用的离线演示内核，避免把新能力自动带进演示。主版本新增行为遵循[贡献指南](../CONTRIBUTING.md)。

## 5. MCP 与技能的接入检查

**MCP** 在 `dajieguo-mcp` 中实现服务。stdio 的标准输出每行一条 JSON 消息，日志写标准错误。命令和参数分开填，脚本用绝对路径。服务在独立工作目录以用户身份运行，位于命令沙箱外。确认前审查实际程序和脚本内容，路径不变时文件更新也要复核。不要替用户写确认指纹。仅向所需项目开放，保留默认逐次审批。在完整工具模式的主会话测试，验证其他项目不可见。工具多时先用 `mcp_tool_search` 查找。停用或移除服务后再清理文件。详见[协议与权限](design.md#425-mcp-外部工具服务)。

**技能** 在 `dajieguo-skills` 下按 `skills/<名称>/SKILL.md` 组织。文件开头用两行 `---` 包住单行 `name` 和 `description`，正文写适用条件、步骤和验收方式。先在临时项目的 `.dajieguo/skills/` 下复制单个技能目录，核对名称和正文。按名称去重，项目技能优先，同名条目可能遮蔽其他来源。停用时在设置中禁用或移除自己安装的目录。详见[技能发现实现](../crates/djg-plugins/src/skills.rs)。

## 6. 给 Agent 的交付清单

- 确认目标仓库、主项目版本和所选 feature。只修改所需入口，保留其他贡献者的改动。
- 用临时数据目录复现成功、禁用、重复注册或错误输入。不要用真实账号、模型或生产数据做冒烟测试。
- 报告实际运行的命令、结果、未测平台、数据访问范围和撤销方法。主项目变更另跑相应 crate 的测试、Clippy 和 `python3 -B scripts/l10n.py check --released`。
