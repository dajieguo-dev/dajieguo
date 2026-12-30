# 大结果插件开发指南

适用于大结果 0.23.0 源码。先确定扩展要在哪里运行，再选仓库。下文假设各仓库位于同一父目录，互为独立的 Git 仓库。

| 要做的事 | 提交位置 | 用户怎样启用 |
| --- | --- | --- |
| 随主版本发布的模型协议、工具组、存储等 | `dajieguo/crates/djg-plugins` | 桌面与 CLI 共用 `default_plugins()` |
| 自定义工具、模型适配器、提示片段、权限限制等 Rust 实现 | [dajieguo-plugins](https://github.com/dajieguo-dev/dajieguo-plugins) | 宿主选择 Cargo feature，编译后在启动时组装 |
| 独立进程或 HTTP 服务提供工具 | `dajieguo-mcp` | 设置 → MCP，选择开放项目并确认服务 |
| 可复用的操作步骤和参考材料 | `dajieguo-skills` | 安装选中的 `SKILL.md` 目录，在设置 → 技能管理 |

给已安装的桌面应用增加一个外部工具，优先选 MCP。只需要教模型怎样完成一项任务，选技能。需要访问引擎接口，才引入进程内 Rust 代码。当前没有 Rust 动态库扫描、热加载或通用的桌面 UI 插槽。把社区仓库放在旁边不会改变官方发行版。

## 1. 跑通第一轮

需要 Rust ≥ 1.97，使用两个匹配的源码版本。下面的命令在主仓库根目录的 POSIX shell 中执行，使用临时数据目录，无需模型或密钥。Windows 可参考[贡献指南](../CONTRIBUTING.md)设置临时目录。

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

## 2. 增加一个社区 Rust 插件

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

- [PluginSet](../crates/djg-core/src/plugin.rs) 接收 `add`、`replace` 和 `remove`。ID 区分大小写，不能为空、重复或带首尾空白。替换保留位置，必须重新声明依赖。缺失依赖和环在执行安装器前报错。每步选最早注册且依赖已满足的插件。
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
| 单例实现 | `store`、`sandbox`、`providers`、`skills` 等 | 后设置的值生效。优先对已有具名插件做显式 `replace`，防止意外覆盖。 |

只替换单个已注册组件时，在依赖它的插件中调用 `replace_tool`、`replace_adapter` 或 `replace_section`。找不到原组件会报错。参考[主项目集成测试](../crates/djg-plugins/tests/plugins.rs)。

### 权限审查

Rust 插件与宿主同权。审查源码、构建脚本和依赖后再构建。工具审批约束引擎发起的调用，无法隔离任意原生代码。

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
