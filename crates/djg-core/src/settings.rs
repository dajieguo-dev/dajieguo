use serde::{Deserialize, Serialize};

use crate::llm::{ModelRef, ReasoningEffort};

/// 权限模式：决定哪些工具调用需要询问用户。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// 只读规划：禁止写入与执行，最后用 exit_plan_mode 提交计划。
    Plan,
    /// 读取自动通过，写入/执行询问。
    #[default]
    Ask,
    /// 工作区内的文件编辑自动通过，命令询问。
    AutoEdit,
    /// 全自动：允许的工具调用直接执行，超出权限的直接拒绝，不发起审批。
    Auto,
}

impl PermissionMode {
    pub const ALL: [PermissionMode; 4] = [Self::Plan, Self::Ask, Self::AutoEdit, Self::Auto];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Plan => ::djg_l10n::t!("规划"),
            Self::Ask => ::djg_l10n::t!("逐步确认"),
            Self::AutoEdit => ::djg_l10n::t!("自动编辑"),
            Self::Auto => ::djg_l10n::t!("全自动"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Plan => ::djg_l10n::t!("只读探索并给出计划，不修改任何东西"),
            Self::Ask => ::djg_l10n::t!("读取自动通过，写文件和执行命令前询问"),
            Self::AutoEdit => ::djg_l10n::t!("工作区内的文件编辑自动通过，命令仍需确认"),
            Self::Auto => ::djg_l10n::t!("权限内自动执行，越权或需要重新授权的操作直接拒绝，不弹出审批"),
        }
    }
}

/// 沙箱模式：限制 `bash` 子进程的文件系统访问。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxMode {
    #[serde(rename = "read-only")]
    ReadOnly,
    #[default]
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    #[serde(rename = "danger-full-access")]
    DangerFullAccess,
}

impl SandboxMode {
    pub const ALL: [SandboxMode; 3] = [Self::ReadOnly, Self::WorkspaceWrite, Self::DangerFullAccess];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::ReadOnly => ::djg_l10n::t!("只读沙箱"),
            Self::WorkspaceWrite => ::djg_l10n::t!("工作区可写"),
            Self::DangerFullAccess => ::djg_l10n::t!("无沙箱"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::ReadOnly => ::djg_l10n::t!("命令只能读取文件，不能写入也不能联网"),
            Self::WorkspaceWrite => ::djg_l10n::t!("命令只能写入工作区与临时/缓存目录"),
            Self::DangerFullAccess => ::djg_l10n::t!("命令不受限制（危险）"),
        }
    }
}

/// 工具模式（参考 Pi 极简工具哲学）：决定给模型装配哪一档工具与对应的精简系统提示词，
/// 与 `PermissionMode`（审批规则）和 `SandboxMode`（命令边界）完全正交。
/// 用更简单的模式可以显著降低静态 Token 消耗并提升模型专注度。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    /// 完整（默认）：启用当前全部可用工具（含内置浏览器、电脑操作、网页抓取、MCP 与办公工具等）。
    #[default]
    Full,
    /// 纯编程（无浏览器/桌面/联网/MCP）：仅保留本地文件、检索、命令、待办、技能与子任务工具。
    Code,
    /// 极简（Pi 模式）：仅保留核心 4 工具（read / write / edit / bash，含大输出分页 read_output）与超精简提示词。
    Minimal,
    /// 纯对话（无工具）：不暴露任何工具，零工具 Schema 开销，适合问答、讨论与文案。
    Chat,
}

impl ToolMode {
    pub const ALL: [ToolMode; 4] = [Self::Full, Self::Code, Self::Minimal, Self::Chat];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Code => "code",
            Self::Minimal => "minimal",
            Self::Chat => "chat",
        }
    }

    /// 解析命令行或斜杠命令里的模式名，兼容直观别名（如 `pi`、`no-browser`、`no-tools`）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "full" | "all" => Some(Self::Full),
            "code" | "coding" | "no-browser" | "nobrowser" => Some(Self::Code),
            "minimal" | "min" | "pi" | "lean" => Some(Self::Minimal),
            "chat" | "none" | "no-tools" | "notools" => Some(Self::Chat),
            _ => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Full => ::djg_l10n::t!("完整工具"),
            Self::Code => ::djg_l10n::t!("纯编程"),
            Self::Minimal => ::djg_l10n::t!("极简（Pi）"),
            Self::Chat => ::djg_l10n::t!("纯对话"),
        }
    }

    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Full => ::djg_l10n::t!("完整"),
            Self::Code => ::djg_l10n::t!("纯编程"),
            Self::Minimal => ::djg_l10n::t!("极简"),
            Self::Chat => ::djg_l10n::t!("纯对话"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Full => ::djg_l10n::t!("全部工具（含浏览器、电脑操作、网页、MCP 与办公工具），适合全能任务"),
            Self::Code => ::djg_l10n::t!("本地代码工具全集，不含浏览器/桌面/网页/MCP，约省 30% 工具开销"),
            Self::Minimal => ::djg_l10n::t!("仅 read / write / edit / bash 核心工具与极简提示，约省 75% 静态 Token"),
            Self::Chat => ::djg_l10n::t!("不加载任何工具（0 Schema），仅问答、设计讨论与文案，最省 Token"),
        }
    }

    /// 在本模式下，指定名称与分类的工具是否允许暴露给模型。
    pub fn allows_tool(&self, name: &str, kind: crate::tool::ToolKind) -> bool {
        use crate::tool::ToolKind;
        match self {
            Self::Full => true,
            Self::Code => {
                !matches!(kind, ToolKind::Browser | ToolKind::Computer | ToolKind::Fetch | ToolKind::Mcp)
                    && name != "mcp_tool_search"
                    && !name.starts_with("office_")
                    && name != "web_search"
            }
            // `exit_plan_mode` 本身只在 Plan 模式下可见，非 Plan 模式 0 Token 负担，放行可避免 Minimal + Plan 卡死。
            Self::Minimal => matches!(name, "read" | "write" | "edit" | "bash" | "read_output" | "exit_plan_mode"),
            Self::Chat => false,
        }
    }

    /// 根据用户正在输入的内容与当前环境，检测是否存在明显的工具能力缺口，返回温和的一键切换建议。
    /// 纯本地字符串匹配，零模型调用；仅在“当前模式确实缺少用户提到的能力”时触发，避免打扰。
    pub fn suggest_upgrade(ctx: &ToolSuggestContext<'_>) -> Option<ToolModeSuggestion> {
        if ctx.current == Self::Full {
            return None;
        }
        let raw = ctx.input.trim();
        if raw.is_empty() || raw.starts_with('/') {
            return None;
        }
        let lower = raw.to_ascii_lowercase();

        // 1. 浏览器 / 本地页面调试 / 网页抓取（匹配用户输入的原始关键词，不翻译）l10n:ignore
        const BROWSER_KEYWORDS: &[&str] = &[
            "浏览器",
            "内置浏览器",
            "打开网页",
            "打开页面",
            "看下网页",
            "看看网页",
            "看看页面",
            "预览页面",
            "预览网页",
            "抓网页",
            "抓取网页",
            "网页截图",
            "页面截图",
            // 调试与前端页面关键词 l10n:ignore
            "控制台报错",
            "console报错",
            "console.error",
            "console log",
            "console error",
            "前端页面",
            "localhost:",
            "127.0.0.1:",
            "http://",
            "https://",
            "open browser",
            "in browser",
            "browser",
            "webview",
            "devtools",
            "web_fetch",
            "web_search",
        ];
        if BROWSER_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
            let reason = match ctx.current {
                Self::Code => {
                    ::djg_l10n::t!("当前为「纯编程」模式（不含浏览器与网页工具），检测到你想访问网页或调试页面。")
                        .to_string()
                }
                Self::Minimal => {
                    ::djg_l10n::t!("当前为「极简（Pi）」模式（仅核心 4 工具），不包含浏览器与网页工具。").to_string()
                }
                Self::Chat => ::djg_l10n::t!("当前为「纯对话」模式（无工具），无法打开浏览器或抓取网页。").to_string(),
                Self::Full => unreachable!(),
            };
            return Some(ToolModeSuggestion {
                kind: ToolGapKind::BrowserOrWeb,
                recommended: Self::Full,
                alternative: None,
                reason,
            });
        }

        // 2. 办公模式下的原生 Office / PDF 文档操作
        if ctx.is_work_mode {
            // 匹配用户输入的办公文档关键词 l10n:ignore
            const OFFICE_KEYWORDS: &[&str] = &[
                ".docx",
                ".xlsx",
                ".pptx",
                ".pdf",
                "word",
                "excel",
                "ppt",
                "幻灯片",
                "演示文稿",
                "工作簿",
                "表格分析",
                "会议纪要",
                "调研报告",
                "office_read",
                "office_write",
                "office_edit",
                "office_convert",
            ];
            if OFFICE_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
                return Some(ToolModeSuggestion {
                    kind: ToolGapKind::Office,
                    recommended: Self::Full,
                    alternative: None,
                    reason: ::djg_l10n::t!(
                        "当前模式未加载原生办公文档工具，处理 Word / Excel / PPT / PDF 建议切回「完整工具」。"
                    )
                    .to_string(),
                });
            }
        }

        // 3. 桌面 / 电脑操作（仅在用户已启用电脑操作时提醒）
        if ctx.computer_enabled {
            // 匹配用户输入的电脑操作关键词 l10n:ignore
            const COMPUTER_KEYWORDS: &[&str] = &[
                "操作电脑",
                "控制电脑",
                "点一下桌面",
                "点击桌面",
                "点击屏幕",
                "截个屏",
                "截屏",
                "全屏截图",
                "电脑操作",
                "computer use",
            ];
            if COMPUTER_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
                return Some(ToolModeSuggestion {
                    kind: ToolGapKind::Computer,
                    recommended: Self::Full,
                    alternative: None,
                    reason: ::djg_l10n::t!("当前模式不含电脑操作工具，需要看屏幕或模拟键鼠请切回「完整工具」。")
                        .to_string(),
                });
            }
        }

        // 4. MCP 外部工具（仅在用户已启用 MCP 服务时提醒）
        if ctx.mcp_enabled {
            let hits_mcp = lower.contains("mcp")
                || ctx.mcp_names.iter().any(|name| {
                    let n = name.trim().to_ascii_lowercase();
                    n.chars().count() >= 3 && lower.contains(&n)
                });
            if hits_mcp {
                return Some(ToolModeSuggestion {
                    kind: ToolGapKind::Mcp,
                    recommended: Self::Full,
                    alternative: None,
                    reason: ::djg_l10n::t!("当前模式未加载 MCP 外部服务，需要调用外部工具请切回「完整工具」。")
                        .to_string(),
                });
            }
        }

        // 5. 纯对话（无工具）模式下检测到明确的本地读写/改代码/跑命令意图
        if ctx.current == Self::Chat {
            // 匹配用户输入的本地代码修改关键词 l10n:ignore
            const LOCAL_WORK_KEYWORDS: &[&str] = &[
                "帮我改",
                "修改代码",
                "改一下",
                "修一下",
                "修复 bug",
                "修复bug",
                "修 bug",
                "修bug",
                "排查报错",
                "跑一下测试",
                "运行测试",
                "跑测试",
                "执行命令",
                // 文件阅读与代码实现关键词 l10n:ignore
                "查看文件",
                "读一下",
                "重构",
                "帮我写代码",
                "实现这个功能",
                "cargo ",
                "npm ",
                "pnpm ",
                "pytest",
                "git diff",
                "git status",
                "fix the bug",
                "run tests",
                "read file",
                "edit file",
            ];
            const CODE_EXTS: &[&str] = &[".rs", ".ts", ".tsx", ".js", ".py", ".go", ".toml", ".json", ".yaml", ".yml"];
            let mentions_file_ref = raw.split_whitespace().any(|tok| tok.starts_with('@') && tok.len() > 2)
                || CODE_EXTS.iter().any(|ext| lower.contains(ext));
            if LOCAL_WORK_KEYWORDS.iter().any(|kw| lower.contains(kw)) || mentions_file_ref {
                return Some(ToolModeSuggestion {
                    kind: ToolGapKind::LocalCodeWork,
                    recommended: Self::Minimal,
                    alternative: Some(Self::Code),
                    reason: ::djg_l10n::t!(
                        "当前为「纯对话」模式（无工具，无法读写文件或运行命令），需要动手修改项目建议切换模式。"
                    )
                    .to_string(),
                });
            }
        }

        // 6. 极简模式下检测到子任务 / 技能 / 批量编排意图
        if ctx.current == Self::Minimal {
            // 匹配用户输入的子任务与技能编排关键词 l10n:ignore
            const ORCHESTRATION_KEYWORDS: &[&str] = &[
                "子任务",
                "子代理",
                "subagent",
                "并行探索",
                "独立验证",
                "verifier",
                "使用技能",
                "加载技能",
                "batch_read",
            ];
            if ORCHESTRATION_KEYWORDS.iter().any(|kw| lower.contains(kw)) {
                return Some(ToolModeSuggestion {
                    kind: ToolGapKind::CodeOrchestration,
                    recommended: Self::Code,
                    alternative: None,
                    reason: ::djg_l10n::t!(
                        "当前为「极简（Pi）」模式（仅核心 4 工具），涉及子任务或技能编排可切到「纯编程」模式。"
                    )
                    .to_string(),
                });
            }
        }

        None
    }
}

/// 识别到的工具模式能力缺口种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolGapKind {
    BrowserOrWeb,
    Office,
    Computer,
    Mcp,
    LocalCodeWork,
    CodeOrchestration,
}

/// 供 `ToolMode::suggest_upgrade` 判断所需的只读上下文。
#[derive(Clone, Debug)]
pub struct ToolSuggestContext<'a> {
    pub current: ToolMode,
    pub input: &'a str,
    pub is_work_mode: bool,
    pub computer_enabled: bool,
    pub mcp_enabled: bool,
    pub mcp_names: &'a [String],
}

/// 向用户展示的一键切换工具模式建议。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolModeSuggestion {
    pub kind: ToolGapKind,
    pub recommended: ToolMode,
    pub alternative: Option<ToolMode>,
    pub reason: String,
}

/// 助手还在工作时又发来一条消息，怎么处理。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// 排队：等当前这一轮做完，再按先后顺序一条一条处理。
    #[default]
    Queue,
    /// 打断：立刻停下当前这一轮，马上处理新消息。
    Interrupt,
}

impl SendMode {
    pub const ALL: [SendMode; 2] = [Self::Queue, Self::Interrupt];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Queue => ::djg_l10n::t!("排队"),
            Self::Interrupt => ::djg_l10n::t!("打断"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Queue => ::djg_l10n::t!("等当前任务做完，再依次处理"),
            Self::Interrupt => ::djg_l10n::t!("立刻停下当前任务，马上处理这一条"),
        }
    }

    /// 另一种方式（输入框里按 ⌘↵ 就是这一条临时换成它）。
    pub fn other(&self) -> Self {
        match self {
            Self::Queue => Self::Interrupt,
            Self::Interrupt => Self::Queue,
        }
    }
}

/// 上下文压缩策略。默认 `Balanced` 与未配置时的行为完全一致。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    /// 均衡（默认）：拍平较早历史，用模型生成结构化摘要，兼顾上下文完整度与压缩率。
    #[default]
    Balanced,
    /// 精简：更紧凑的摘要与输入/输出预算，适合小窗口模型、易截断模型或省用量场景。
    Aggressive,
    /// 保留更多细节：给摘要留出更宽裕的输入与输出预算，适合大窗口模型处理复杂任务。
    Detailed,
    /// 仅本地裁剪：不调用模型生成摘要，直接按规则提取历史要点；零额外费用且永不因模型失败中断。
    LocalTrim,
}

impl CompactionStrategy {
    pub const ALL: [CompactionStrategy; 4] = [Self::Balanced, Self::Aggressive, Self::Detailed, Self::LocalTrim];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Balanced => ::djg_l10n::t!("均衡"),
            Self::Aggressive => ::djg_l10n::t!("精简"),
            Self::Detailed => ::djg_l10n::t!("详细"),
            Self::LocalTrim => ::djg_l10n::t!("仅本地裁剪"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Balanced => ::djg_l10n::t!("默认策略：用模型生成结构化摘要，兼顾延续性与用量"),
            Self::Aggressive => ::djg_l10n::t!("更紧凑的摘要与更小预算，适合小窗口、易截断模型或省用量"),
            Self::Detailed => ::djg_l10n::t!("保留更多工具输出与技术细节，适合大窗口模型处理复杂任务"),
            Self::LocalTrim => ::djg_l10n::t!("不调用模型，按规则本地提炼历史要点；零额外费用且更稳定"),
        }
    }
}

/// 截断的工具调用批次怎么处理。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TruncatedToolCallsPolicy {
    /// 重新生成（默认）：整批丢弃不执行，同一步让模型重新生成完整调用。
    #[default]
    Regenerate,
    /// 逐项报错：保留调用占位并为每项写入截断错误，由模型自行拆分重试。
    FailEach,
}

impl TruncatedToolCallsPolicy {
    pub const ALL: [TruncatedToolCallsPolicy; 2] = [Self::Regenerate, Self::FailEach];

    pub fn label(&self) -> &'static str {
        match self {
            Self::Regenerate => ::djg_l10n::t!("重新生成"),
            Self::FailEach => ::djg_l10n::t!("逐项报错"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::Regenerate => ::djg_l10n::t!("丢弃不完整批次，同一步让模型重新生成完整调用"),
            Self::FailEach => ::djg_l10n::t!("保留调用占位并为每项写入截断错误，由模型自行拆分"),
        }
    }
}

/// 工具并发调度策略。决定同一批工具调用如何审批、派发与落盘。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDispatchStrategy {
    /// 滚动有序（默认）：按顺序审批、空槽即补位、按模型顺序提交结果。
    #[default]
    RollingOrdered,
    /// 并发有序：并发审批并执行、遇独占设屏障、按模型顺序提交结果。
    ParallelOrdered,
    /// 分批并行：按相邻可并发调用分批等待，完成后即落盘。
    Batch,
    /// 严格串行：逐个审批、执行并提交结果。
    Serial,
}

impl ToolDispatchStrategy {
    pub const ALL: [ToolDispatchStrategy; 4] = [Self::RollingOrdered, Self::ParallelOrdered, Self::Batch, Self::Serial];

    pub fn label(&self) -> &'static str {
        match self {
            Self::RollingOrdered => ::djg_l10n::t!("滚动有序"),
            Self::ParallelOrdered => ::djg_l10n::t!("并发有序"),
            Self::Batch => ::djg_l10n::t!("分批并行"),
            Self::Serial => ::djg_l10n::t!("严格串行"),
        }
    }

    pub fn description(&self) -> &'static str {
        match self {
            Self::RollingOrdered => ::djg_l10n::t!("按顺序审批、空槽即补位、按模型顺序提交结果"),
            Self::ParallelOrdered => ::djg_l10n::t!("并发审批并执行、遇独占设屏障、按模型顺序提交结果"),
            Self::Batch => ::djg_l10n::t!("按相邻可并发调用分批等待，完成后即落盘"),
            Self::Serial => ::djg_l10n::t!("逐个审批、执行并提交结果"),
        }
    }

    /// 把调度信号映射为主循环默认原语；`Batch` 返回 `Inherit` 以走原分批实现。
    pub fn command_for(self, signal: crate::plugin::driver::Signal) -> crate::plugin::driver::Command {
        use crate::plugin::driver::{Command, Signal};
        match self {
            Self::Batch => Command::Inherit,
            Self::RollingOrdered => match signal {
                Signal::ParallelIdle | Signal::ParallelBusy => Command::Prepare,
                Signal::Saturated => Command::WaitAny,
                Signal::Barrier | Signal::Flush => Command::Drain,
                Signal::Exclusive => Command::Serial,
                _ => Command::Drain,
            },
            Self::ParallelOrdered => match signal {
                Signal::ParallelIdle | Signal::ParallelBusy => Command::Spawn,
                Signal::Saturated => Command::WaitAny,
                Signal::Barrier | Signal::Flush => Command::Drain,
                Signal::Exclusive => Command::Serial,
                _ => Command::Drain,
            },
            Self::Serial => match signal {
                Signal::ParallelIdle | Signal::Exclusive => Command::Serial,
                _ => Command::Drain,
            },
        }
    }
}

/// 超窗时是否允许恢复，以及恢复过程是否能另外请求模型。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowRecovery {
    Summarize,
    #[default]
    Local,
    Stop,
}

/// 单次压缩的费用上限，以百万分之一货币单位表示。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionCost {
    pub currency: String,
    pub micros: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectCompaction {
    pub automatic: Option<bool>,
    pub adaptive: Option<bool>,
    pub threshold: Option<f32>,
    pub strategy: Option<CompactionStrategy>,
    pub keep_tokens: Option<u64>,
    pub max_summary_tokens: Option<u32>,
    pub overflow: Option<OverflowRecovery>,
    pub reuse_prefix: Option<bool>,
}

impl ProjectCompaction {
    pub fn apply(&self, settings: &mut RuntimeSettings) {
        if let Some(on) = self.automatic {
            settings.auto_compact = on;
        }
        if let Some(adaptive) = self.adaptive {
            settings.adaptive_compaction = adaptive;
        }
        if let Some(value) = self.threshold.filter(|n| n.is_finite()) {
            settings.compaction_threshold = value.clamp(0.5, 0.99);
        }
        if let Some(strategy) = self.strategy {
            settings.compaction_strategy = strategy;
        }
        if let Some(tokens) = self.keep_tokens {
            settings.keep_recent_tokens = Some(tokens.max(1));
        }
        if let Some(tokens) = self.max_summary_tokens {
            settings.compaction_max_tokens = Some(tokens.max(1));
        }
        if let Some(mode) = self.overflow {
            settings.overflow_recovery = mode;
        }
        if let Some(on) = self.reuse_prefix {
            settings.compact_reuse_prefix = on;
        }
    }
}

/// 默认有效工作上下文软顶（token）：超大窗口（如 1M）在日常交互下易受 5 分钟 Cache TTL 过期全量重算、
/// 阶梯计价和注意力衰减影响，默认压在 400K 以平衡质量与成本；用户可在配置设为 0 或项目偏好里单独放开。
pub const DEFAULT_EFFECTIVE_CONTEXT_CAP: u64 = 400_000;

/// 引擎运行参数；每次使用时通过闭包读取最新值，改配置无需重启。
#[derive(Clone, Debug)]
pub struct RuntimeSettings {
    pub max_steps: u32,
    pub max_retries: u32,
    pub idle_timeout_secs: u64,
    pub first_response_timeout_secs: u64,
    pub turn_timeout_secs: u64,
    pub max_model_requests: usize,
    pub max_background_jobs: usize,
    pub session_token_budget: Option<u64>,
    pub auto_compact: bool,
    pub adaptive_compaction: bool,
    pub compaction_threshold: f32,
    pub compaction_strategy: CompactionStrategy,
    pub compaction_max_tokens: Option<u32>,
    pub keep_recent_steps: usize,
    pub keep_recent_tokens: Option<u64>,
    pub overflow_recovery: OverflowRecovery,
    pub compact_reuse_prefix: bool,
    pub compact_background: bool,
    pub compact_max_attempts: u32,
    pub compact_cost_limit: Option<CompactionCost>,
    /// 超大窗口模型的日常有效工作区软上限；`None` 表示不限制（沿用模型声明窗口）。
    pub effective_context_cap: Option<u64>,
    pub tool_output_limit: usize,
    pub subagent_max_depth: u32,
    pub subagent_max_count: usize,
    /// 子任务默认模型（未指定时沿用父任务模型；角色自带 `model_preference` 时以角色为准）。
    pub subagent_model: Option<ModelRef>,
    /// 允许子任务（含默认模型和角色偏好模型）跨服务商使用与父任务不同的模型接收方。
    pub subagent_allow_cross_provider: bool,
    pub max_parallel_tools: usize,
    pub tool_dispatch_strategy: ToolDispatchStrategy,
    pub overflow_prune_tool_outputs: bool,
    pub retain_recent_users_after_compaction: bool,
    pub commit_ready_summary_on_stop: bool,
    pub drain_system_mail_before_stop: bool,
    pub truncated_tool_calls: TruncatedToolCallsPolicy,
    pub auto_title: bool,
    pub default_context_window: u64,
    pub default_model: Option<ModelRef>,
    pub default_permission_mode: PermissionMode,
    pub default_sandbox_mode: SandboxMode,
    pub default_tool_mode: ToolMode,
    pub default_reasoning_effort: ReasoningEffort,
    /// 追加到系统提示末尾的用户自定义指令。
    pub custom_instructions: String,
    /// 没法保存改动前的版本（恢复点）就不写文件。
    pub require_restore_point: bool,
    /// 任务路由：按任务类型挑模型的规则。
    pub routing: crate::routing::RoutingConfig,
    /// 规划模式双模型配置（先用强模型规划设计，再用普通模型执行方案）。
    pub plan: PlanModeConfig,
    /// 隐私脱敏配置（默认关）。
    pub privacy: crate::redact::RedactConfig,
    /// 路由组列表（虚拟模型 `group/<id>`）。
    pub routing_groups: Vec<crate::routing_group::RoutingGroup>,
}

/// 规划模式双模型编排配置：先用强模型做只读探索与方案设计，批准后自动切换到普通模型执行。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanModeConfig {
    /// 进入/退出规划模式时是否自动切换模型与思考强度（默认开，但只在配了模型或对应任务路由规则时生效）。
    pub auto_switch: bool,
    /// 规划阶段使用的强模型（留空则尝试任务路由里的 `Plan` 规则，再否则沿用当前模型）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_model: Option<ModelRef>,
    /// 规划阶段的思考强度（留空则沿用当前或规则设定）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_effort: Option<ReasoningEffort>,
    /// 执行阶段使用的普通模型（留空则恢复进入规划模式前的模型，或尝试任务路由里的 `Edit` 规则）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor_model: Option<ModelRef>,
    /// 执行阶段的思考强度（留空则恢复进入规划模式前的思考强度）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executor_effort: Option<ReasoningEffort>,
}

impl Default for PlanModeConfig {
    fn default() -> Self {
        Self {
            auto_switch: true,
            planner_model: None,
            planner_effort: None,
            executor_model: None,
            executor_effort: None,
        }
    }
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            max_steps: 200,
            max_retries: 4,
            idle_timeout_secs: 120,
            first_response_timeout_secs: 120,
            turn_timeout_secs: 0,
            max_model_requests: 8,
            max_background_jobs: 16,
            session_token_budget: None,
            auto_compact: true,
            adaptive_compaction: true,
            compaction_threshold: 0.8,
            compaction_strategy: CompactionStrategy::Balanced,
            compaction_max_tokens: None,
            keep_recent_steps: 6,
            keep_recent_tokens: None,
            overflow_recovery: OverflowRecovery::default(),
            compact_reuse_prefix: false,
            compact_background: false,
            compact_max_attempts: 2,
            compact_cost_limit: None,
            effective_context_cap: Some(DEFAULT_EFFECTIVE_CONTEXT_CAP),
            tool_output_limit: 30_000,
            subagent_max_depth: 2,
            subagent_max_count: 8,
            subagent_model: None,
            subagent_allow_cross_provider: false,
            max_parallel_tools: 8,
            tool_dispatch_strategy: ToolDispatchStrategy::default(),
            overflow_prune_tool_outputs: true,
            retain_recent_users_after_compaction: true,
            commit_ready_summary_on_stop: true,
            drain_system_mail_before_stop: true,
            truncated_tool_calls: TruncatedToolCallsPolicy::default(),
            auto_title: true,
            default_context_window: 128_000,
            default_model: None,
            default_permission_mode: PermissionMode::Ask,
            default_sandbox_mode: SandboxMode::WorkspaceWrite,
            default_tool_mode: ToolMode::Full,
            default_reasoning_effort: ReasoningEffort::High,
            custom_instructions: String::new(),
            require_restore_point: false,
            routing: crate::routing::RoutingConfig::default(),
            plan: PlanModeConfig::default(),
            privacy: crate::redact::RedactConfig::default(),
            routing_groups: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(current: ToolMode, input: &'a str) -> ToolSuggestContext<'a> {
        ToolSuggestContext {
            current,
            input,
            is_work_mode: false,
            computer_enabled: false,
            mcp_enabled: false,
            mcp_names: &[],
        }
    }

    #[test]
    fn 完整模式与斜杠命令不触发切换提醒() {
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Full, "打开浏览器看 localhost:3000")).is_none());
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Code, "/tools full")).is_none());
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Code, "   ")).is_none());
    }

    #[test]
    fn 纯编程与极简模式识别浏览器网页意图并推荐完整工具() {
        let s1 = ToolMode::suggest_upgrade(&ctx(ToolMode::Code, "帮我打开浏览器看看 localhost:5173 报错")).unwrap();
        assert_eq!(s1.kind, ToolGapKind::BrowserOrWeb);
        assert_eq!(s1.recommended, ToolMode::Full);

        let s2 = ToolMode::suggest_upgrade(&ctx(ToolMode::Minimal, "抓取网页 https://example.com 的正文")).unwrap();
        assert_eq!(s2.kind, ToolGapKind::BrowserOrWeb);
        assert_eq!(s2.recommended, ToolMode::Full);

        // 普通代码问题在纯编程模式下绝不误报
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Code, "帮我优化这个 Rust 函数的内存分配")).is_none());
    }

    #[test]
    fn 电脑操作与_mcp_仅在用户已启用对应能力时提醒() {
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Code, "截个屏看看桌面")).is_none());
        let mut c = ctx(ToolMode::Code, "截个屏看看桌面");
        c.computer_enabled = true;
        assert_eq!(ToolMode::suggest_upgrade(&c).unwrap().kind, ToolGapKind::Computer);

        let names = vec!["linear".to_string()];
        let mut m = ctx(ToolMode::Code, "帮我查一下 linear 里的任务");
        assert!(ToolMode::suggest_upgrade(&m).is_none());
        m.mcp_enabled = true;
        m.mcp_names = &names;
        assert_eq!(ToolMode::suggest_upgrade(&m).unwrap().kind, ToolGapKind::Mcp);
    }

    #[test]
    fn 纯对话模式识别本地代码操作_极简模式识别子任务编排_且放行规划提交工具() {
        let s = ToolMode::suggest_upgrade(&ctx(ToolMode::Chat, "帮我修改 src/main.rs 并跑一下测试")).unwrap();
        assert_eq!(s.kind, ToolGapKind::LocalCodeWork);
        assert_eq!(s.recommended, ToolMode::Minimal);
        assert_eq!(s.alternative, Some(ToolMode::Code));

        // 纯概念提问在纯对话模式下不误报
        assert!(ToolMode::suggest_upgrade(&ctx(ToolMode::Chat, "解释一下 Rust 的生命周期协变")).is_none());

        let o = ToolMode::suggest_upgrade(&ctx(ToolMode::Minimal, "派一个独立验证子任务跑一下检查")).unwrap();
        assert_eq!(o.kind, ToolGapKind::CodeOrchestration);
        assert_eq!(o.recommended, ToolMode::Code);

        // Minimal + Plan 放行 exit_plan_mode，避免规划模式无法提交计划
        assert!(ToolMode::Minimal.allows_tool("exit_plan_mode", crate::tool::ToolKind::Other));
    }
}
