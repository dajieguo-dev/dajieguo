//! `djg`：Dajieguo 的命令行入口（无界面）。

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use djg_core::interaction::{AllowScope, ApprovalDecision, ApprovalRequest, QuestionRequest};
use djg_core::{
    AgentStatus, EventKind, HarnessEvent, LiveEvent, ModelRef, Part, PermissionMode, ReasoningEffort, SandboxMode,
    SendMode, SessionMeta, SessionPatch, ToolMode,
};
use djg_plugins::{App, KeySource};

mod account_cli;
mod demo;
mod gateway_cli;
mod plugins;
mod profile_cli;
mod serve;
mod task_cli;
mod workspace;

/// 命令行帮助里的一句话，说当前语言。
fn about() -> String {
    ::djg_l10n::t!("大结果：本地编程 Agent 的命令行入口").to_string()
}

#[derive(Parser)]
#[command(name = "djg", version, about = about())]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(about=::djg_l10n::t!("管理多目录工作区和独立的 workspace.md 记忆"))]
    Workspace(workspace::WorkspaceArgs),
    #[command(about = ::djg_l10n::t!("查看主版本插件安装顺序或管理社区插件"))]
    Plugins {
        #[command(subcommand)]
        action: Option<plugins::Command>,
    },
    #[command(about = ::djg_l10n::t!("离线体验拒绝、批准和恢复文件，无需密钥"))]
    Demo {
        #[arg(long, help = ::djg_l10n::t!("全程无需审批，验证工作区写入、恢复和只读限制"))]
        auto: bool,
    },
    #[command(about = ::djg_l10n::t!("输出可分享的 JSON 诊断摘要，省略路径、服务地址和密钥"))]
    Doctor,
    #[command(about = ::djg_l10n::t!("启动按行 JSON-RPC 2.0 客户端服务（仅 stdio，默认不开网络端口）"))]
    Serve(serve::ServeArgs),
    #[command(about = ::djg_l10n::t!("发送一条提示词，等待 Agent 完成"))]
    Run(RunArgs),
    #[command(about = ::djg_l10n::t!("无头自动化执行与代码审查（面向脚本 / CI）"))]
    Exec(ExecArgs),
    #[command(about = ::djg_l10n::t!("列出历史会话"))]
    Sessions,
    #[command(about = ::djg_l10n::t!("显示配置、沙箱与密钥状态"))]
    Config,
    #[command(about = ::djg_l10n::t!("列出、审阅和停用项目记忆"))]
    Memory(MemoryArgs),
    #[command(about = ::djg_l10n::t!("查看或压缩已有会话的上下文"))]
    Compact(CompactArgs),
    #[command(about = ::djg_l10n::t!("登录、查看或退出大结果账号（可选；用于多设备同步）"))]
    Auth(account_cli::AuthArgs),
    #[command(about = ::djg_l10n::t!("手动同步配置、查看同步状态或管理密钥同步"))]
    Sync(account_cli::SyncArgs),
    #[command(about = ::djg_l10n::t!("启动本地模型 API 网关，供其他软件调用本软件配置的模型"))]
    Gateway(gateway_cli::GatewayArgs),
}

#[derive(Args)]
struct ExecArgs {
    #[command(subcommand)]
    action: ExecAction,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // CLI 参数只解析一次，不为省变体大小给字段套 Box
enum ExecAction {
    #[command(about = ::djg_l10n::t!("无头执行一条任务（等同于 `djg run`，便于 CI / 自动化脚本调用）"))]
    Run(RunArgs),
    #[command(about = ::djg_l10n::t!("只读审查当前仓库的代码改动（规划模式 + 只读沙箱，绝不修改源码）"))]
    Review(ExecReviewArgs),
}

#[derive(Args)]
struct AccessArgs {
    #[arg(long, help = ::djg_l10n::t!("只保留指定工具，可重复传入，不会跳过审批"))]
    allow_tool: Vec<String>,
    #[arg(long, help = ::djg_l10n::t!("禁止指定工具，可重复传入，优先于允许名单"))]
    deny_tool: Vec<String>,
    #[arg(long, help = ::djg_l10n::t!("指定工具每次都要人工确认，全自动模式下拒绝，可重复传入"))]
    confirm_tool: Vec<String>,
}

impl AccessArgs {
    fn validate(&self) -> Result<()> {
        for name in self.allow_tool.iter().chain(&self.deny_tool).chain(&self.confirm_tool) {
            if !djg_core::HarnessProfile::valid_tool_name(name) {
                bail!("{}", ::djg_l10n::t!("每个参数只接受一个完整工具名，不支持通配符。"));
            }
        }
        Ok(())
    }

    fn apply(&self, plugins: &mut djg_plugins::AppPlugins) -> Result<()> {
        use djg_plugins::permission::ToolRules;
        self.validate()?;
        if self.allow_tool.is_empty() && self.deny_tool.is_empty() && self.confirm_tool.is_empty() {
            return Ok(());
        }
        let rules = ToolRules {
            only: (!self.allow_tool.is_empty()).then(|| self.allow_tool.iter().cloned().collect()),
            deny: self.deny_tool.iter().cloned().collect(),
            confirm: self.confirm_tool.iter().cloned().collect(),
        };
        plugins.add(rules.plugin())?;
        Ok(())
    }
}

#[derive(Args)]
struct ExecReviewArgs {
    #[command(flatten)]
    access: AccessArgs,
    #[arg(help = ::djg_l10n::t!("仓库工作目录（默认当前目录）"))]
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(help = ::djg_l10n::t!("对比基线（如 `main` 或 commit hash），审查 `<base>...HEAD`"))]
    #[arg(long)]
    base: Option<String>,
    #[arg(help = ::djg_l10n::t!("审查指定的单个提交（如 `HEAD` 或 commit hash）"))]
    #[arg(long)]
    commit: Option<String>,
    #[arg(help = ::djg_l10n::t!("仅审查已暂存（`git diff --cached`）的改动"))]
    #[arg(long)]
    staged: bool,
    #[arg(help = ::djg_l10n::t!("模型：`provider/model` 或只写 model id"))]
    #[arg(long)]
    model: Option<String>,
    #[arg(help = ::djg_l10n::t!("思考强度：off | low | medium | high | xhigh | max"))]
    #[arg(long)]
    effort: Option<String>,
    #[arg(help = ::djg_l10n::t!("额外的审查关注点（例如“重点检查并发与权限边界”）"))]
    #[arg(long, default_value = "")]
    focus: String,
    #[arg(help = ::djg_l10n::t!("以 JSON Lines 输出会话事件，便于 CI 解析"))]
    #[arg(long)]
    json: bool,
    #[arg(help = ::djg_l10n::t!("显示工具输出与思考过程"))]
    #[arg(long, short)]
    verbose: bool,
}

#[derive(Args)]
struct MemoryArgs {
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[command(subcommand)]
    action: MemoryAction,
}

#[derive(Subcommand)]
enum MemoryAction {
    #[command(about = ::djg_l10n::t!("列出项目记忆"))]
    List,
    #[command(about = ::djg_l10n::t!("确认或丢弃项目记忆建议"))]
    Review {
        id: String,
        #[arg(long)]
        discard: bool,
        #[arg(long, conflicts_with="discard",help=::djg_l10n::t!("追加到 workspace.md"))]
        workspace: bool,
    },
    #[command(about = ::djg_l10n::t!("停用一条项目记忆"))]
    Disable { id: String },
    #[command(about = ::djg_l10n::t!("列出待确认的项目记忆建议"))]
    Drafts,
}

#[derive(Args)]
struct CompactArgs {
    session: String,
    #[arg(long)]
    local: bool,
    #[arg(long)]
    preview: bool,
    #[arg(long, default_value = "")]
    focus: String,
}

#[derive(Args)]
struct RunArgs {
    #[command(flatten)]
    access: AccessArgs,
    #[arg(help = ::djg_l10n::t!("提示词；传 `-` 从标准输入读取"))]
    #[arg(required_unless_present = "preview_profile")]
    prompt: Option<String>,
    #[arg(help = ::djg_l10n::t!("工作目录（默认当前目录）"))]
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long, conflicts_with_all=["cwd", "resume"], help=::djg_l10n::t!("在指定 ID 的工作区中新建会话"))]
    workspace: Option<String>,
    #[arg(help = ::djg_l10n::t!("模型：`provider/model` 或只写 model id"))]
    #[arg(long)]
    model: Option<String>,
    #[arg(long, help = format!("plan | ask | auto_edit | auto\n{} — {}", PermissionMode::Auto.label(), PermissionMode::Auto.description()))]
    mode: Option<String>,
    #[arg(help = ::djg_l10n::t!("沙箱：read-only | workspace-write | danger-full-access"))]
    #[arg(long)]
    sandbox: Option<String>,
    #[arg(help = ::djg_l10n::t!("工具模式：full（完整）| code（纯编程，无浏览器/桌面/联网/MCP）| minimal（极简 Pi 4 工具）| chat（纯对话，无工具）"))]
    #[arg(long, conflicts_with = "no_tools")]
    tools: Option<String>,
    #[arg(help = ::djg_l10n::t!("禁用所有工具（等价于 `--tools chat`），零工具定义开销"))]
    #[arg(long)]
    no_tools: bool,
    #[arg(help = ::djg_l10n::t!("思考强度：off | low | medium | high | xhigh | max"))]
    #[arg(long)]
    effort: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("指定 Harness Profile（minimal | reviewer | plan-execute-verify 或 JSON 文件路径）"))]
    profile: Option<String>,
    #[arg(long, help = ::djg_l10n::t!("只读预览生效后的 Profile 与工具规则，不启动模型或修改配置"))]
    preview_profile: bool,
    #[arg(help = ::djg_l10n::t!("继续已有会话"))]
    #[arg(long)]
    resume: Option<String>,
    #[arg(help = ::djg_l10n::t!("继续历史会话时，确认允许把已有上下文发送给变更后的服务商或地址"))]
    #[arg(long)]
    allow_history_transfer: bool,
    #[arg(help = ::djg_l10n::t!("此会话关闭长期记忆"))]
    #[arg(long, conflicts_with = "memory_read_only")]
    no_memory: bool,
    #[arg(help = ::djg_l10n::t!("此会话使用只读记忆"))]
    #[arg(long)]
    memory_read_only: bool,
    #[arg(help = ::djg_l10n::t!("继续会话前先尝试本地裁剪"))]
    #[arg(long)]
    compact_local: bool,
    #[arg(help = ::djg_l10n::t!("自动批准普通风险的审批（高风险的仍按交互 / 非交互规则处理；不想被问，也可以直接用 `--mode auto`）"))]
    #[arg(long)]
    yes: bool,
    #[arg(help = ::djg_l10n::t!("以 JSON Lines 输出会话事件"))]
    #[arg(long)]
    json: bool,
    #[arg(help = ::djg_l10n::t!("显示工具输出与思考过程"))]
    #[arg(long, short)]
    verbose: bool,
    #[arg(long, value_name = "PATH", help = ::djg_l10n::t!("限制模型仅可修改这些路径或目录（相对工作区），可重复传入"))]
    writable_path: Vec<PathBuf>,
    #[arg(long, value_name = "HOST", help = ::djg_l10n::t!("限制模型仅可联网访问这些域名及子域名，可重复传入"))]
    allow_host: Vec<String>,
    #[arg(long, value_name = "N", help = ::djg_l10n::t!("单次运行的最大步数上限（只收窄不放宽）"))]
    max_steps: Option<u32>,
    #[arg(long, value_name = "N", help = ::djg_l10n::t!("单次运行的 token 预算（只收窄不放宽）"))]
    token_budget: Option<u64>,
    #[arg(long, value_name = "MICROS", allow_hyphen_values = true, help = ::djg_l10n::t!("单次运行金额上限，单位 micros（百万分之一货币单位，币种取账单配置），超出即停止"))]
    budget_micros: Option<i64>,
    #[arg(long, value_name = "SECS", help = ::djg_l10n::t!("单轮运行超时秒数上限（与全局设置取最小值）"))]
    timeout_secs: Option<u64>,
    #[arg(long, value_name = "N", help = ::djg_l10n::t!("单次运行的最大并发工具数上限"))]
    max_parallel_tools: Option<u32>,
    #[arg(long, value_name = "[name=]cmd", help = ::djg_l10n::t!("宿主验收命令（平台 shell 执行，不经模型审批），可带 name= 前缀，可重复传入；配置后自动开启验证"))]
    verify_cmd: Vec<String>,
    #[arg(long, value_name = "PATH", help = ::djg_l10n::t!("预期存在且非空的工作区相对文件，可重复传入；配置后自动开启验证"))]
    expect_file: Vec<PathBuf>,
    #[arg(long, value_name = "PATH=SHA256", help = ::djg_l10n::t!("预期文件的 SHA-256 十六进制摘要（PATH=SHA），可重复传入"))]
    expect_sha256: Vec<String>,
    #[arg(long, value_name = "ID[:JSON]", help = ::djg_l10n::t!("宿主预注册检查项 ID 及可选 JSON 参数（如 json_valid:{\"path\":\"a.json\"}），可重复传入"))]
    check_item: Vec<String>,
    #[arg(long, help = ::djg_l10n::t!("要求至少一个验证条件且最终验证通过才算成功，否则返回非零退出码"))]
    require_verification: bool,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    // 解析 --help / 参数报错前先检测系统语言，避免英文环境下 --help 仍显示中文。
    djg_l10n::set_index(djg_l10n::detect());
    let cli = Cli::parse();
    if let Cmd::Workspace(args) = cli.cmd {
        return workspace::run(args);
    }
    if let Cmd::Run(args) | Cmd::Exec(ExecArgs { action: ExecAction::Run(args) }) = &cli.cmd
        && args.preview_profile
    {
        args.access.validate()?;
        let profile = match args.profile.as_deref() {
            Some(spec) => profile_cli::load_profile(spec)?,
            None => djg_core::HarnessProfile {
                version: djg_core::HARNESS_PROFILE_VERSION,
                name: "default".into(),
                driver: None,
                allow_tools: None,
                deny_tools: Default::default(),
                confirm_tools: Default::default(),
                max_steps: None,
                max_parallel_tools: None,
            },
        };
        let mut rules = profile_cli::merge_tool_rules(
            &profile,
            &args.access.allow_tool,
            &args.access.deny_tool,
            &args.access.confirm_tool,
        );
        if args.no_tools || args.tools.as_deref() == Some("chat") {
            rules.only = Some(Default::default());
        }
        let out = serde_json::json!({
            "profile": profile,
            "effective_only": rules.only,
            "effective_deny": rules.deny,
            "effective_confirm": rules.confirm,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if let Cmd::Serve(args) = cli.cmd {
        return serve::run_stdio(args);
    }
    if let Cmd::Plugins { action } = cli.cmd {
        return plugins::run(action);
    }
    // 诊断不启动主程序，避免触发已配置的 MCP 服务及日志清理。
    if matches!(cli.cmd, Cmd::Doctor) {
        let paths = djg_plugins::AppPaths::discover();
        let sandbox = djg_plugins::sandbox::detect_sandbox(paths.home.clone());
        let config = djg_plugins::ConfigStore::open(paths);
        // 只列出明确可以公开的字段，禁止序列化配置、日志或错误详情。
        let report = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "sandbox_available": sandbox.available(),
            "config_ok": config.last_error().is_none(),
            "config_migrated": config.is_migrated(),
        });
        println!("{report}");
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("djg-rt").build()?;
    if let Cmd::Demo { auto } = cli.cmd {
        return demo::run(rt, auto);
    }
    let mut plugins = djg_plugins::default_plugins();
    match &cli.cmd {
        Cmd::Run(args) | Cmd::Exec(ExecArgs { action: ExecAction::Run(args) }) => {
            if let Some(spec) = &args.profile {
                args.access.validate()?;
                let mut profile = profile_cli::load_profile(spec)?;
                let rules = profile_cli::merge_tool_rules(
                    &profile,
                    &args.access.allow_tool,
                    &args.access.deny_tool,
                    &args.access.confirm_tool,
                );
                profile.allow_tools = rules.only;
                profile.deny_tools = rules.deny;
                profile.confirm_tools = rules.confirm;
                djg_plugins::plugins::configure_profile(&mut plugins, profile)?;
            } else {
                args.access.apply(&mut plugins)?;
            }
        }
        Cmd::Exec(ExecArgs { action: ExecAction::Review(args) }) => args.access.apply(&mut plugins)?,
        _ => {}
    }
    let app = djg_plugins::boot_with_plugins(djg_plugins::AppPaths::discover(), rt.handle().clone(), plugins)?;
    let mcp = app.mcp.clone();
    let gateway = app.gateway.clone();
    let computer = app.computer.clone();
    let outcome = rt.block_on(async move {
        match cli.cmd {
            Cmd::Demo { .. } | Cmd::Doctor | Cmd::Serve(_) | Cmd::Plugins { .. } | Cmd::Workspace(_) => {
                unreachable!("handled before boot")
            }
            Cmd::Run(args) => run(app, args).await,
            Cmd::Exec(args) => exec(app, args).await,
            Cmd::Sessions => sessions(&app).map(|()| 0),
            Cmd::Config => config(&app).map(|()| 0),
            Cmd::Memory(args) => memory(&app, args),
            Cmd::Compact(args) => compact(&app, args).await,
            Cmd::Auth(args) => account_cli::run_auth(&app, args.action).await,
            Cmd::Sync(args) => account_cli::run_sync(&app, args.action).await,
            Cmd::Gateway(args) => gateway_cli::run(&app, args.action).await,
        }
    });
    // 开着的 MCP 本机服务、模型 API 网关与电脑操作辅助进程是这条命令启动时拉起来的，结束时一起收掉
    gateway.shutdown_blocking();
    mcp.shutdown_blocking();
    computer.shutdown_blocking();
    // 交互式 read_line() 阻塞在 spawn_blocking 上无法取消，限时关闭运行时避免 Runtime::drop 永久挂死。
    rt.shutdown_timeout(std::time::Duration::from_millis(200));
    match outcome {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(code),
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------- sessions / config

fn sessions(app: &App) -> Result<()> {
    let list = app.harness.list_sessions();
    if list.is_empty() {
        println!("{}", ::djg_l10n::t!("还没有会话"));
        return Ok(());
    }
    for m in list {
        println!(
            "{}  {}  {}{}  {}",
            m.id.chars().take(12).collect::<String>(),
            m.updated_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"),
            if m.is_archived() { ::djg_l10n::t!("[已归档] ") } else { "" },
            m.title,
            m.workspace.display()
        );
    }
    Ok(())
}

/// `djg sessions` 只列出会话 id 的前 12 位，`--resume` 也认这个前缀（写全当然也行）。
fn find_session(list: &[SessionMeta], prefix: &str) -> Result<String> {
    if let Some(exact) = list.iter().find(|m| m.id == prefix) {
        return Ok(exact.id.clone());
    }
    let mut found = list.iter().filter(|m| !prefix.is_empty() && m.id.starts_with(prefix));
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(only.id.clone()),
        (Some(_), Some(_)) => bail!("{}", ::djg_l10n::t!("「{prefix}」匹配到多个会话，请多写几位"; prefix: prefix)),
        _ => bail!("{}", ::djg_l10n::t!("找不到会话「{prefix}」，用 `djg sessions` 查看"; prefix: prefix)),
    }
}

fn config(app: &App) -> Result<()> {
    println!("{}", ::djg_l10n::t!("数据目录：{}", app.paths.home.display()));
    for path in app.config.config_paths() {
        println!("{}", ::djg_l10n::t!("配置文件：{}", path.display()));
    }
    if let Some(e) = app.config.last_error() {
        println!("{}", ::djg_l10n::t!("配置文件有错误：{e}"; e: e));
    }
    let sb = app.harness.sandbox();
    println!(
        "{}",
        ::djg_l10n::t!(
            "沙箱：{}（{}）",
            sb.name(),
            if sb.available() { ::djg_l10n::t!("可用") } else { ::djg_l10n::t!("不可用") }
        )
    );
    let s = app.harness.settings();
    println!(
        "{}",
        ::djg_l10n::t!("默认：模式 {p0} · 沙箱 {p1} · 工具 {p2} · 思考 {p3}"; p0: s.default_permission_mode.label(), p1: s.default_sandbox_mode.label(), p2: s.default_tool_mode.label(), p3: format!("{0:?}", s.default_reasoning_effort))
    );
    println!("{}", ::djg_l10n::t!("Provider："));
    let providers = app.harness.providers();
    if providers.is_empty() {
        println!("{}", ::djg_l10n::t!("  （尚未配置）"));
    }
    for p in providers {
        let key = match app.config.key_source(&p.id) {
            KeySource::None => ::djg_l10n::t!("未配置密钥").to_string(),
            KeySource::Stored => ::djg_l10n::t!("密钥：已保存").to_string(),
            KeySource::Env(name) => ::djg_l10n::t!("密钥：来自环境变量 {name}"; name: name),
        };
        println!("{}", ::djg_l10n::t!("  {} ({}) {} · {} 个模型 · {}", p.id, p.name, p.base_url, p.models.len(), key));
    }
    for preset in app.config.detected_preset_keys() {
        println!(
            "{}",
            ::djg_l10n::t!(
                "  提示：检测到环境变量 {env}（不会自动启用，如需使用请在桌面应用或 config/models.toml 中添加 {id}）";
                env: preset.api_key_env,
                id: preset.id
            )
        );
    }
    Ok(())
}

// ---------------------------------------------------------------- run

struct Style {
    color: bool,
}

impl Style {
    fn dim(&self, s: &str) -> String {
        if self.color { format!("\x1b[2m{s}\x1b[0m") } else { s.to_string() }
    }
    fn red(&self, s: &str) -> String {
        if self.color { format!("\x1b[31m{s}\x1b[0m") } else { s.to_string() }
    }
    fn green(&self, s: &str) -> String {
        if self.color { format!("\x1b[32m{s}\x1b[0m") } else { s.to_string() }
    }
    fn bold(&self, s: &str) -> String {
        if self.color { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() }
    }
}

fn parse_model(app: &App, raw: &str) -> Result<ModelRef> {
    if let Some((p, m)) = raw.split_once('/') {
        if p == djg_core::GROUP_PROVIDER && app.harness.settings().routing_groups.iter().any(|g| g.id == m && g.enabled)
        {
            return Ok(ModelRef::new(p, m));
        }
        if app.harness.provider(p).is_some() {
            return Ok(ModelRef::new(p, m));
        }
    }
    for p in app.harness.providers() {
        if p.models.iter().any(|m| m.id == raw) {
            return Ok(ModelRef::new(p.id.clone(), raw.to_string()));
        }
    }
    bail!("{}", ::djg_l10n::t!("找不到模型「{raw}」，用 `djg config` 查看可用的 Provider 与模型"; raw: raw))
}

fn parse_mode(s: &str) -> Result<PermissionMode> {
    PermissionMode::ALL
        .iter()
        .copied()
        .find(|m| serde_json::to_value(m).ok().and_then(|v| v.as_str().map(|x| x == s)).unwrap_or(false))
        .with_context(|| ::djg_l10n::t!("未知的权限模式「{s}」，可选 plan | ask | auto_edit | auto"; s: s))
}

fn parse_sandbox(s: &str) -> Result<SandboxMode> {
    SandboxMode::ALL.iter().copied().find(|m| m.as_str() == s).with_context(
        || ::djg_l10n::t!("未知的沙箱「{s}」，可选 read-only | workspace-write | danger-full-access"; s: s),
    )
}

fn parse_tool_mode(s: &str) -> Result<ToolMode> {
    ToolMode::parse(s).with_context(|| ::djg_l10n::t!("未知的工具模式「{s}」，可选 full | code | minimal | chat"; s: s))
}

fn parse_effort(s: &str) -> Result<ReasoningEffort> {
    ReasoningEffort::from_api_str(s)
        .with_context(|| ::djg_l10n::t!("未知的思考强度「{s}」，可选 off | low | medium | high | xhigh | max"; s: s))
}

fn memory(app: &App, args: MemoryArgs) -> Result<i32> {
    let cwd = args.cwd.unwrap_or(std::env::current_dir()?);
    let project = app.workbench.project_for(&cwd).map_err(anyhow::Error::msg)?;
    let wb = &app.workbench;
    match args.action {
        MemoryAction::List => {
            for note in wb.memories(&project).map_err(anyhow::Error::msg)? {
                println!(
                    "{} {} {} {}",
                    note.id,
                    note.kind.as_str(),
                    if note.enabled { ::djg_l10n::t!("启用") } else { ::djg_l10n::t!("停用") },
                    note.text
                );
            }
        }
        MemoryAction::Drafts => {
            for note in wb.memory_drafts(&project).map_err(anyhow::Error::msg)? {
                println!("{} {} {}", note.id, note.kind.as_str(), note.text);
            }
        }
        MemoryAction::Review { id, discard, workspace } => {
            let draft = wb
                .memory_drafts(&project)
                .map_err(anyhow::Error::msg)?
                .into_iter()
                .find(|draft| draft.id == id)
                .with_context(|| ::djg_l10n::t!("没有找到这条记忆建议。"))?;
            if discard {
                wb.discard_memory_draft(&project, &id).map_err(anyhow::Error::msg)?;
            } else if workspace {
                wb.accept_workspace_draft(&project, &id).map_err(anyhow::Error::msg)?;
            } else {
                wb.accept_memory_draft(&project, &id, draft.kind, &draft.text, None).map_err(anyhow::Error::msg)?;
            }
        }
        MemoryAction::Disable { id } => {
            if !wb.set_memory_enabled(&project, &id, false).map_err(anyhow::Error::msg)? {
                bail!("{}", ::djg_l10n::t!("没有找到这条记忆。"));
            }
        }
    }
    Ok(0)
}

async fn compact(app: &App, args: CompactArgs) -> Result<i32> {
    let h = &app.harness;
    let session = h.session(&find_session(&h.list_sessions(), &args.session)?)?;
    let report = h.context_report(&session).map_err(anyhow::Error::msg)?;
    if args.preview {
        println!(
            "{}",
            serde_json::json!({
                "model": report.model.label(), "history_tokens": report.history_tokens,
                "system_tokens": report.system_tokens, "tool_tokens": report.tools_tokens,
                "window": report.budget.window, "reserve": report.budget.reserve, "threshold": report.budget.budget,
                "input_capacity": report.budget.input_capacity(), "safety_margin": report.budget.safety_margin,
                "expected_growth": report.growth, "auto_compact": report.auto_compact
            })
        );
        return Ok(0);
    }
    let before = session.event_count();
    h.compact_with_focus(&session.id, &args.focus, args.local)?;
    h.agent(&session).wait_idle().await;
    let mut code = 1;
    session.with_events(|events| {
        for event in events.iter().skip(before) {
            match &event.kind {
                EventKind::Compaction { tokens_before, .. } => {
                    println!(
                        "{}",
                        ::djg_l10n::t!("↺ 已压缩上下文（原 {tokens_before} tokens）"; tokens_before: ::djg_l10n::units::tokens(*tokens_before))
                    );
                    code = 0;
                }
                EventKind::Notice { text, .. } => eprintln!("{text}"),
                _ => {}
            }
        }
    });
    Ok(code)
}

async fn run(app: App, args: RunArgs) -> Result<i32> {
    let h = app.harness.clone();
    let input = args.prompt.as_deref().unwrap_or_default();
    let prompt = if input == "-" {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
        buf
    } else {
        input.to_owned()
    };
    if prompt.trim().is_empty() {
        bail!("{}", ::djg_l10n::t!("提示词不能为空"));
    }

    let session = match &args.resume {
        Some(id) => {
            let session = h.session(&find_session(&h.list_sessions(), id)?)?;
            // 继续一个已归档的会话，就等于把它拿回来
            if session.meta().is_archived() {
                h.archive_session(&session.id, false)?;
            }
            session
        }
        None => {
            let cwd = if let Some(id) = &args.workspace {
                let workspace = app.workbench.workspace_by_id(id).map_err(anyhow::Error::msg)?;
                if !workspace.enabled || !workspace.primary.is_dir() {
                    bail!("{}", ::djg_l10n::t!("工作区当前不可打开，请在管理工作区中检查状态。"));
                }
                workspace.primary
            } else {
                match &args.cwd {
                    Some(p) => p.clone(),
                    None => std::env::current_dir()?,
                }
            };
            let cwd =
                std::fs::canonicalize(&cwd).with_context(|| ::djg_l10n::t!("工作目录不存在：{}", cwd.display()))?;
            h.new_session(cwd)?
        }
    };
    let tool_mode =
        if args.no_tools { Some(ToolMode::Chat) } else { args.tools.as_deref().map(parse_tool_mode).transpose()? };
    let patch = SessionPatch {
        model: args.model.as_deref().map(|m| parse_model(&app, m)).transpose()?,
        reasoning_effort: args.effort.as_deref().map(parse_effort).transpose()?,
        permission_mode: args.mode.as_deref().map(parse_mode).transpose()?,
        sandbox_mode: args.sandbox.as_deref().map(parse_sandbox).transpose()?,
        tool_mode,
    };
    if let Some(model) = patch.model.clone().or_else(|| session.meta().model)
        && h.needs_model_recipient_confirmation(&session.id, &model)
    {
        if !args.allow_history_transfer {
            eprintln!("{}", ::djg_l10n::t!("模型接收方已变更，请用 --allow-history-transfer 确认，或创建新会话。"));
            return Ok(2);
        }
        h.confirm_model_recipient(&session.id, &model)?;
    }
    h.update_session(&session.id, patch)?;
    if args.no_memory || args.memory_read_only {
        use djg_core::memory::MemoryMode;
        session.set_memory_mode(Some(if args.no_memory { MemoryMode::Off } else { MemoryMode::ReadOnly }))?;
    }
    if args.compact_local && args.resume.is_some() {
        h.compact_with_focus(&session.id, "", true)?;
        h.agent(&session).wait_idle().await;
    }

    let meta = session.meta();
    let style = Arc::new(Style { color: std::io::stderr().is_terminal() && !args.json });
    let missing_key = meta.model.as_ref().is_none_or(|model| {
        let has_usable = h.group_candidates(Some(&session.id), model).into_iter().any(|(m, _)| {
            h.provider(&m.provider).is_some_and(|p| p.api_key.is_some() || djg_plugins::is_local_model_url(&p.base_url))
        });
        !has_usable
    });
    if missing_key {
        let message = ::djg_l10n::t!(
            "没有可用的模型。请先在桌面应用或 config/models.toml 中配置模型服务和密钥后重试，用 `djg config` 查看状态"
        );
        if args.json {
            println!("{}", serde_json::json!({"type": "run_finished", "status": "failed", "message": message}));
        }
        eprintln!("{message}");
        return Ok(2);
    }
    if !args.json {
        eprintln!(
            "{}",
            style.dim(&::djg_l10n::t!(
                "会话 {} · {} · {} · 沙箱 {} · {}",
                session.id.chars().take(12).collect::<String>(),
                meta.model.as_ref().map(|m| m.label()).unwrap_or_default(),
                meta.permission_mode.label(),
                meta.sandbox_mode.label(),
                meta.workspace.display()
            ))
        );
    }

    let task_spec = match task_cli::build_task_run_spec(&args).and_then(|spec| {
        spec.validate(&session.meta().workspace).map_err(|e| e.0)?;
        Ok(spec)
    }) {
        Ok(spec) => spec,
        Err(e) => {
            eprintln!("{e}");
            return Ok(2);
        }
    };
    let run_guards = match task_cli::RunContextGuards::install(session.clone(), &task_spec) {
        Ok(guards) => guards,
        Err(e) => {
            eprintln!("{e}");
            return Ok(2);
        }
    };

    let rx = h.subscribe();
    h.send_message(&session.id, vec![Part::text(prompt.clone())], SendMode::Queue)?;

    // 第一次 Ctrl-C 中断当前轮；第二次强制退出。退出 run() 时自动取消监听任务。
    let ctrlc_handle = {
        let h = h.clone();
        let mcp = app.mcp.clone();
        let root = session.id.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("{}", ::djg_l10n::t!("\n已请求中断（再按一次 Ctrl-C 强制退出）"));
                h.interrupt(&root);
                if tokio::signal::ctrl_c().await.is_ok() {
                    let _ = tokio::task::spawn_blocking(move || mcp.shutdown_blocking()).await;
                    std::process::exit(130);
                }
            }
        })
    };
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _ctrlc_guard = AbortOnDrop(ctrlc_handle);

    let prompt_lock = Arc::new(tokio::sync::Mutex::new(()));
    let interactive = std::io::stdin().is_terminal();
    let root = session.id.clone();
    let mut streamed_text = false;
    let mut finished_run = None;

    while let Ok(ev) = rx.recv().await {
        match ev {
            HarnessEvent::Session { session_id, event } => {
                let depth = session_depth(&h, &session_id, &root);
                let Some(depth) = depth else { continue };
                if depth == 0 && matches!(event.kind, EventKind::TurnFinished { .. }) {
                    finished_run = event.run_id;
                }
                if args.json {
                    let line = serde_json::json!({ "session_id": session_id, "event": &*event });
                    println!("{line}");
                    continue;
                }
                print_session_event(&style, depth, &event.kind, args.verbose, &mut streamed_text);
            }
            HarnessEvent::Live { session_id, event } => {
                let Some(depth) = session_depth(&h, &session_id, &root) else { continue };
                if args.json
                    && depth == 0
                    && let Some(line) = stream_json(&session_id, &event, args.verbose)
                {
                    println!("{line}");
                    continue;
                }
                match event {
                    LiveEvent::TextDelta(t) if depth == 0 && !args.json => {
                        print!("{t}");
                        let _ = std::io::stdout().flush();
                        streamed_text = true;
                    }
                    LiveEvent::ReasoningDelta(t) if depth == 0 && args.verbose && !args.json => {
                        eprint!("{}", style.dim(&t));
                    }
                    LiveEvent::Reset if !args.json && depth == 0 && streamed_text => {
                        println!();
                        streamed_text = false;
                    }
                    LiveEvent::Retrying { attempt, delay_ms, message } => {
                        if args.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "type": "retrying",
                                    "session_id": session_id,
                                    "attempt": attempt,
                                    "delay_ms": delay_ms,
                                    "message": message,
                                })
                            );
                        } else {
                            eprintln!("{}", style.dim(&::djg_l10n::t!("↻ 第 {attempt} 次重试（{delay} 后）：{message}"; attempt: attempt, delay: ::djg_l10n::units::duration_ms(delay_ms), message: message)));
                        }
                    }
                    LiveEvent::ApprovalRequested(req) => {
                        if args.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "type": "approval_requested",
                                    "session_id": session_id,
                                    "id": req.id,
                                    "tool": req.tool,
                                    "risk": req.risk,
                                    "summary": req.summary,
                                })
                            );
                        }
                        let h = h.clone();
                        let style = style.clone();
                        let lock = prompt_lock.clone();
                        let yes = args.yes;
                        tokio::spawn(async move {
                            let _guard = lock.lock().await;
                            let decision = if yes && req.risk == djg_core::interaction::Risk::Normal {
                                ApprovalDecision::Allow(AllowScope::Once)
                            } else if interactive {
                                ask_approval(&style, req.clone()).await
                            } else {
                                ApprovalDecision::Deny {
                                    feedback: Some(
                                        ::djg_l10n::t!("非交互模式，无法确认；请换用不需要审批的方式").to_string(),
                                    ),
                                }
                            };
                            h.resolve_approval(&req.id, decision);
                        });
                    }
                    LiveEvent::QuestionRequested(q) => {
                        if args.json {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "type": "question_requested",
                                    "session_id": session_id,
                                    "question": &q,
                                })
                            );
                        }
                        let h = h.clone();
                        let style = style.clone();
                        let lock = prompt_lock.clone();
                        tokio::spawn(async move {
                            let _guard = lock.lock().await;
                            let answers = if interactive { ask_question(&style, q.clone()).await } else { None };
                            h.resolve_question(&q.id, answers);
                        });
                    }
                    LiveEvent::Status(AgentStatus::Idle)
                        if session_id == root && h.agent_status(&root) == AgentStatus::Idle =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            HarnessEvent::SessionsChanged
            | HarnessEvent::SchedulesChanged
            | HarnessEvent::NotesChanged
            | HarnessEvent::ComparisonChanged { .. } => {}
        }
    }

    if !args.json {
        if streamed_text {
            println!();
        }
        let m = session.meta();
        let u = &m.usage;
        eprintln!(
            "{}",
            style.dim(&::djg_l10n::t!("用量：输入 {p0} · 输出 {p1} · 缓存命中 {p2}%"; p0: ::djg_l10n::units::tokens(u.input_tokens), p1: ::djg_l10n::units::tokens(u.output_tokens), p2: format!("{0:.0}", u.cache_hit_ratio() * 100.0)))
        );
    }
    // 只取本轮 run_id 的终态与统计，--resume 时避免误读上一轮的 TurnFinished。
    let run_id = finished_run.or_else(|| session.meta().latest_run.map(|r| r.id));
    let turn_outcome = run_id.and_then(|rid| {
        session.events().into_iter().rev().find_map(|ev| {
            if ev.run_id != Some(rid) {
                return None;
            }
            match &ev.kind {
                EventKind::TurnFinished { status, message, failure } => Some((*status, message.clone(), *failure)),
                _ => None,
            }
        })
    });
    let (status, message, failure) = turn_outcome.unwrap_or_else(|| {
        let (s, m) = session.run_outcome();
        let f = session.meta().latest_run.as_ref().and_then(|r| r.failure);
        (s, m, f)
    });
    if task_spec.verification.is_some() {
        h.wait_tree_idle(&session.id).await;
    }
    let verification = match &task_spec.verification {
        Some(vspec) => {
            djg_sdk::evaluate_verification(
                vspec,
                &session.meta().workspace,
                None,
                djg_sdk::recommended_verify_timeout(vspec),
            )
            .await
        }
        None => djg_core::VerificationReport::unverified(),
    };
    let grade = djg_core::task_spec::pure_verification_grade(&verification);
    if let Some(rid) = run_id {
        let facts = djg_core::task_spec::run_event_facts(&h, &session, rid);
        let mut input = djg_core::task_spec::TaskEvidenceInput::from_facts(&session, &prompt, rid, &facts);
        input.status = status;
        input.failure = failure;
        input.message = message.clone();
        input.verification = task_spec.verification.as_ref().map(|_| verification.clone());
        if let Err(e) = djg_core::task_spec::save_task_run_evidence(&h, &input) {
            log::warn!("CLI 运行证据落盘失败：{e}");
        }
    }
    run_guards.finish();

    let verified_delivered =
        status == djg_core::schedule::RunStatus::Done && grade == djg_core::VerificationGrade::Passed;
    if args.json {
        let mut result = serde_json::json!({"type": "run_finished", "status": status, "message": message});
        if let Some(run_id) = run_id {
            result["run_id"] = serde_json::json!(run_id.to_string());
            let replies = session.with_events(|events| djg_core::runstate::digest(run_id, events).steps);
            result["model_reply_count"] = serde_json::json!(replies);
            if let Some(counts) = h.run_request_counts(run_id) {
                result["model_request_count"] = serde_json::json!(counts.dispatched);
                result["retry_count"] = serde_json::json!(counts.retried);
                result["failed_request_count"] = serde_json::json!(counts.failed);
            }
        }
        result["verification_status"] = serde_json::json!(task_cli::verification_status_code(verification.status));
        result["verification_grade"] = serde_json::json!(task_cli::verification_grade_code(grade));
        result["verified_delivered"] = serde_json::json!(verified_delivered);
        println!("{result}");
    } else {
        eprintln!("{}", ::djg_l10n::t!("执行状态：{status}"; status: status.label()));
        eprintln!("{}", ::djg_l10n::t!("验证等级：{grade}"; grade: task_cli::verification_grade_label(grade)));
    }
    if let Some(error) = h.storage_warning() {
        bail!("{error}");
    }
    let require_passed = args.require_verification || task_spec.verification.is_some();
    match status {
        djg_core::schedule::RunStatus::Done => {
            if require_passed && grade != djg_core::VerificationGrade::Passed {
                Ok(3)
            } else {
                Ok(0)
            }
        }
        djg_core::schedule::RunStatus::Interrupted => Ok(130),
        _ if require_passed => {
            eprintln!("{message}");
            Ok(1)
        }
        _ => bail!("{message}"),
    }
}

/// 重试会清空整步增量，订阅者需要和桌面端一样丢弃先前展示的片段。
fn stream_json(session_id: &str, event: &LiveEvent, verbose: bool) -> Option<serde_json::Value> {
    let (kind, delta) = match event {
        LiveEvent::TextDelta(t) => ("text_delta", t),
        LiveEvent::ReasoningDelta(t) if verbose => ("reasoning_delta", t),
        LiveEvent::Reset => return Some(serde_json::json!({"type":"reset","session_id":session_id})),
        _ => return None,
    };
    Some(serde_json::json!({"type":kind,"session_id":session_id,"delta":delta}))
}

/// 事件属于本次运行的根会话时返回嵌套深度（0 = 根会话），否则 None。
fn session_depth(h: &djg_core::Harness, session_id: &str, root: &str) -> Option<u32> {
    if session_id == root {
        return Some(0);
    }
    let s = h.session(session_id).ok()?;
    let meta = s.meta();
    (meta.root_id() == root).then(|| meta.depth())
}

fn first_line(s: &str, max: usize) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let cut: String = line.chars().take(max).collect();
    if line.chars().count() > max { format!("{cut}…") } else { cut }
}

fn print_session_event(style: &Style, depth: u32, kind: &EventKind, verbose: bool, streamed: &mut bool) {
    let pad = "  ".repeat(depth as usize);
    match kind {
        EventKind::ToolCall { summary, tool_kind, .. } => {
            if *streamed {
                println!();
                *streamed = false;
            }
            eprintln!("{pad}{} {} {}", style.dim("●"), style.dim(tool_kind.label()), summary);
        }
        EventKind::ToolResult { content, is_error, duration_ms, .. } => {
            if *is_error {
                eprintln!("{pad}  {} {}", style.red("✗"), style.dim(&first_line(content, 160)));
            } else {
                eprintln!("{pad}  {} {}", style.green("✓"), style.dim(&::djg_l10n::units::duration_ms(*duration_ms)));
            }
            if verbose {
                for l in content.lines().take(20) {
                    eprintln!("{pad}    {}", style.dim(l));
                }
            }
        }
        EventKind::AssistantMessage { text, .. } if depth > 0 && verbose => {
            eprintln!("{pad}{}", style.dim(&first_line(text, 200)));
        }
        EventKind::Notice { text, .. } => {
            if *streamed {
                println!();
                *streamed = false;
            }
            eprintln!("{pad}{} {}", style.bold("!"), text);
        }
        EventKind::Compaction { tokens_before, .. } => {
            eprintln!(
                "{pad}{}",
                style.dim(&::djg_l10n::t!("↺ 已压缩上下文（原 {tokens_before} tokens）"; tokens_before: ::djg_l10n::units::tokens(*tokens_before)))
            );
        }
        EventKind::ApprovalResolved { summary, outcome, .. } => {
            eprintln!(
                "{pad}{}",
                style.dim(
                    &::djg_l10n::t!("审批：{summary} → {outcome}"; summary: summary, outcome: format!("{outcome:?}"))
                )
            );
        }
        EventKind::SleepStarted { raw, total_secs, .. } => {
            let label = if raw.is_empty() { ::djg_l10n::units::duration_secs(*total_secs) } else { raw.clone() };
            eprintln!("{pad}{}", style.dim(&::djg_l10n::t!("⏱ 延迟等待：{label}"; label: label)));
        }
        EventKind::SleepFinished { outcome, elapsed_secs, .. } => {
            eprintln!(
                "{pad}{}",
                style.dim(&::djg_l10n::t!(
                    "⏱ 等待结束（{outcome}，已等 {elapsed}）";
                    outcome: format!("{outcome:?}"),
                    elapsed: ::djg_l10n::units::duration_secs(*elapsed_secs)
                ))
            );
        }
        _ => {}
    }
}

async fn read_line() -> String {
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
        s.trim().to_string()
    })
    .await
    .unwrap_or_default()
}

async fn ask_approval(style: &Style, req: ApprovalRequest) -> ApprovalDecision {
    eprintln!();
    eprintln!("{} {}", style.bold(::djg_l10n::t!("需要确认：")), req.summary);
    eprintln!("{}", style.dim(&::djg_l10n::t!("原因：{}", req.reason)));
    if let Some(d) = &req.detail {
        for l in d.lines().take(30) {
            eprintln!("  {}", style.dim(l));
        }
    }
    let scope =
        req.scope_label.as_ref().map(|l| ::djg_l10n::t!("，s=本会话允许{l}，a=始终允许{l}"; l: l)).unwrap_or_default();
    eprint!("{}", ::djg_l10n::t!("允许吗？[y=允许一次{scope}，n=拒绝，或输入拒绝理由] "; scope: scope));
    let _ = std::io::stderr().flush();
    let ans = read_line().await;
    match ans.to_lowercase().as_str() {
        "y" | "yes" => ApprovalDecision::Allow(AllowScope::Once),
        // 当前语言里「是」的说法（中文就是「是」）
        answer if answer == ::djg_l10n::t!("是") => ApprovalDecision::Allow(AllowScope::Once),
        "s" if req.scope_label.is_some() => ApprovalDecision::Allow(AllowScope::Session),
        "a" if req.scope_label.is_some() => ApprovalDecision::Allow(AllowScope::Always),
        "" | "n" | "no" => ApprovalDecision::Deny { feedback: None },
        answer if answer == ::djg_l10n::t!("否") => ApprovalDecision::Deny { feedback: None },
        _ => ApprovalDecision::Deny { feedback: Some(ans) },
    }
}

async fn ask_question(style: &Style, q: QuestionRequest) -> Option<Vec<Vec<String>>> {
    eprintln!();
    if let Some(p) = &q.preview {
        eprintln!("{}", p);
        eprintln!();
    }
    let mut answers = Vec::new();
    for item in &q.items {
        eprintln!("{}", style.bold(&item.question));
        for (i, o) in item.options.iter().enumerate() {
            let desc = o.description.as_deref().map(|d| format!(" — {d}")).unwrap_or_default();
            eprintln!("  {}. {}{}", i + 1, o.label, style.dim(&desc));
        }
        eprint!(
            "{}",
            ::djg_l10n::t!(
                "选择编号{}，或直接输入文字（空行 = 取消）：",
                if item.multi_select { ::djg_l10n::t!("（可用逗号选多个）") } else { "" }
            )
        );
        let _ = std::io::stderr().flush();
        let line = read_line().await;
        if line.is_empty() {
            return None;
        }
        let picked: Vec<String> = line
            .split([',', '，'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| match s.parse::<usize>() {
                Ok(n) if n >= 1 && n <= item.options.len() => item.options[n - 1].label.clone(),
                _ => s.to_string(),
            })
            .collect();
        answers.push(if item.multi_select { picked } else { picked.into_iter().take(1).collect() });
    }
    Some(answers)
}

// ---------------------------------------------------------------- exec

async fn exec(app: App, args: ExecArgs) -> Result<i32> {
    match args.action {
        ExecAction::Run(run_args) => run(app, run_args).await,
        ExecAction::Review(review_args) => exec_review(app, review_args).await,
    }
}

fn git_output_bytes(cwd: &std::path::Path, args: &[&str]) -> Option<Vec<u8>> {
    let out = std::process::Command::new("git").current_dir(cwd).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

fn git_output(cwd: &std::path::Path, args: &[&str]) -> Option<String> {
    git_output_bytes(cwd, args).map(|b| String::from_utf8_lossy(&b).to_string())
}

struct ReviewScope {
    label: String,
    files: Vec<String>,
    skipped_untracked: Vec<(String, &'static str)>,
    diff_block: String,
}

fn looks_like_sensitive_review_path(rel: &str) -> bool {
    let lower = rel.replace('\\', "/").to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    if name == ".env"
        || name.starts_with(".env.")
        || matches!(
            name,
            "credentials.json" | "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa" | ".npmrc" | ".pypirc" | ".netrc"
        )
    {
        return true;
    }
    matches!(name.rsplit('.').next(), Some("pem" | "key" | "p8" | "p12" | "pfx" | "jks" | "keystore"))
}

fn collect_untracked_review_diffs(
    cwd: &std::path::Path,
    rules: Option<&djg_core::ContextRules>,
) -> (Vec<String>, Vec<(String, &'static str)>, String, String) {
    const MAX_UNTRACKED_BYTES: u64 = 256 * 1024;
    let Some(raw) = git_output_bytes(cwd, &["ls-files", "--others", "--exclude-standard", "-z"]) else {
        return (Vec::new(), Vec::new(), String::new(), String::new());
    };
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut stat_lines = Vec::new();
    let mut diff_out = String::new();

    for part in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let rel = String::from_utf8_lossy(part).to_string();
        let abs = cwd.join(&rel);
        if rules.is_some_and(|r| r.path_excluded(&abs)) {
            skipped.push((rel, "excluded by project rules"));
            continue;
        }
        if looks_like_sensitive_review_path(&rel) {
            skipped.push((rel, "sensitive file skipped"));
            continue;
        }
        let Ok(meta) = std::fs::metadata(&abs) else { continue };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > MAX_UNTRACKED_BYTES {
            skipped.push((rel, "file exceeds 256 KiB"));
            continue;
        }
        let Ok(bytes) = std::fs::read(&abs) else { continue };
        if bytes[..bytes.len().min(8192)].contains(&0) {
            skipped.push((rel, "binary file skipped"));
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        files.push(format!("{rel} (untracked)"));
        stat_lines.push(format!(" {rel} (new untracked file) | {} +", lines.len()));
        diff_out.push_str(&format!("diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n"));
        if !lines.is_empty() {
            diff_out.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
            for line in lines {
                diff_out.push('+');
                diff_out.push_str(line);
                diff_out.push('\n');
            }
        }
    }
    (files, skipped, stat_lines.join("\n"), diff_out)
}

fn collect_review_diff(
    cwd: &std::path::Path,
    base: Option<&str>,
    commit: Option<&str>,
    staged: bool,
    rules: Option<&djg_core::ContextRules>,
) -> Result<ReviewScope> {
    let is_repo = git_output(cwd, &["rev-parse", "--is-inside-work-tree"]).is_some_and(|s| s.trim() == "true");
    if !is_repo {
        bail!("{}", ::djg_l10n::t!("当前目录不是 Git 仓库，无法执行代码审查。"));
    }

    let base_ref = base.map(str::trim).filter(|s| !s.is_empty());
    let commit_ref = commit.map(str::trim).filter(|s| !s.is_empty());
    let mode_count = usize::from(staged) + usize::from(base_ref.is_some()) + usize::from(commit_ref.is_some());
    if mode_count > 1 {
        bail!("{}", ::djg_l10n::t!("`--staged`、`--commit` 和 `--base` 每次只能指定一个。"));
    }

    let (label, mut files, skipped_untracked, mut stat, mut diff) = if staged {
        let names_raw = git_output(cwd, &["diff", "--cached", "--name-only"])
            .ok_or_else(|| anyhow::anyhow!("{}", ::djg_l10n::t!("读取暂存区改动失败（git diff --cached）")))?;
        let names: Vec<String> =
            names_raw.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let stat = git_output(cwd, &["diff", "--cached", "--stat"]).unwrap_or_default();
        let diff = git_output(cwd, &["diff", "--cached"]).unwrap_or_default();
        ("staged changes (`git diff --cached`)".to_string(), names, Vec::new(), stat, diff)
    } else if let Some(rev) = commit_ref {
        let names_raw = git_output(cwd, &["diff-tree", "--no-commit-id", "--name-only", "-r", "--root", rev])
            .ok_or_else(|| anyhow::anyhow!("{}", ::djg_l10n::t!("找不到指定的提交 `{rev}`"; rev: rev)))?;
        let names: Vec<String> =
            names_raw.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let stat = git_output(cwd, &["show", "--format=", "--stat", rev]).unwrap_or_default();
        let diff = git_output(cwd, &["show", "--format=", "--patch", rev]).unwrap_or_default();
        (format!("commit `{rev}` (`git show {rev}`)"), names, Vec::new(), stat, diff)
    } else if let Some(b) = base_ref {
        let range = format!("{b}...HEAD");
        let names_raw = git_output(cwd, &["diff", "--name-only", &range]).ok_or_else(|| {
            anyhow::anyhow!("{}", ::djg_l10n::t!("无法比较基准分支 `{b}`（git diff {range}）"; b: b, range: range))
        })?;
        let names: Vec<String> =
            names_raw.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let stat = git_output(cwd, &["diff", "--stat", &range]).unwrap_or_default();
        let diff = git_output(cwd, &["diff", &range]).unwrap_or_default();
        (format!("changes vs `{b}` (`git diff {range}`)"), names, Vec::new(), stat, diff)
    } else {
        let tracked_names: Vec<String> = git_output(cwd, &["diff", "--name-only", "HEAD"])
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let tracked_stat = git_output(cwd, &["diff", "--stat", "HEAD"]).unwrap_or_default();
        let tracked_diff = git_output(cwd, &["diff", "HEAD"]).unwrap_or_default();
        let (untracked_files, skipped, untracked_stat, untracked_diff) = collect_untracked_review_diffs(cwd, rules);

        let mut all_files = tracked_names;
        all_files.extend(untracked_files);
        let mut combined_stat = tracked_stat;
        if !untracked_stat.is_empty() {
            if !combined_stat.trim().is_empty() && !combined_stat.ends_with('\n') {
                combined_stat.push('\n');
            }
            combined_stat.push_str(&untracked_stat);
        }
        let mut combined_diff = tracked_diff;
        if !untracked_diff.is_empty() {
            if !combined_diff.trim().is_empty() && !combined_diff.ends_with('\n') {
                combined_diff.push('\n');
            }
            combined_diff.push_str(&untracked_diff);
        }
        (
            "working tree changes (`git diff HEAD` + untracked files)".to_string(),
            all_files,
            skipped,
            combined_stat,
            combined_diff,
        )
    };

    if diff.trim().is_empty() {
        if !staged && base_ref.is_none() && commit_ref.is_none() {
            bail!(
                "{}",
                ::djg_l10n::t!(
                    "工作区没有可供审查的改动。如需审查最近一次提交，请加 `--commit HEAD`；如需对比分支，请加 `--base <分支或提交>`。"
                )
            );
        }
        bail!("{}", ::djg_l10n::t!("没有检测到可供审查的代码改动。"));
    }

    // 控制内联 diff 体积，超大 diff 交由 Agent 在只读模式下用 read/batch_read 按需深入检查
    const MAX_INLINE_DIFF: usize = 32_000;
    if diff.len() > MAX_INLINE_DIFF {
        let mut cut = MAX_INLINE_DIFF;
        while cut > 0 && !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        let total = diff.len();
        diff.truncate(cut);
        diff.push_str(&format!(
            "\n\n... [diff truncated at {MAX_INLINE_DIFF} bytes; total {total} bytes — use read / batch_read to inspect full files]\n"
        ));
    }

    files.sort();
    files.dedup();
    if stat.trim().is_empty() {
        stat = files.join("\n");
    }

    let mut scope_section = format!("### Files in scope ({})\n", files.len());
    for f in &files {
        scope_section.push_str(&format!("- {f}\n"));
    }
    if !skipped_untracked.is_empty() {
        scope_section.push_str("\n### Skipped untracked files\n");
        for (f, reason) in &skipped_untracked {
            scope_section.push_str(&format!("- {f} ({reason})\n"));
        }
    }

    let diff_block =
        format!("{scope_section}\n### Diff stat\n```\n{}\n```\n\n### Diff\n```diff\n{}\n```", stat.trim(), diff.trim());
    Ok(ReviewScope { label, files, skipped_untracked, diff_block })
}

async fn exec_review(app: App, args: ExecReviewArgs) -> Result<i32> {
    let cwd = args.cwd.clone().unwrap_or(std::env::current_dir()?);
    let rules = app.harness.context_rules(&cwd).ok();
    let scope = collect_review_diff(&cwd, args.base.as_deref(), args.commit.as_deref(), args.staged, rules.as_deref())?;
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "type": "review_scope",
                "scope": scope.label,
                "files": scope.files,
                "skipped": scope.skipped_untracked.iter().map(|(f, r)| serde_json::json!({"file": f, "reason": r})).collect::<Vec<_>>(),
            })
        );
    } else {
        let style = Style { color: std::io::stderr().is_terminal() };
        eprintln!(
            "{}",
            style.dim(&::djg_l10n::t!("审查范围：{scope}（共 {n} 个文件）"; scope: &scope.label, n: scope.files.len()))
        );
        for f in &scope.files {
            eprintln!("  {f}");
        }
        for (f, reason) in &scope.skipped_untracked {
            eprintln!("  {}", style.dim(&format!("[skipped] {f} ({reason})")));
        }
    }
    let scope_label = scope.label;
    let diff_block = scope.diff_block;
    let extra = if args.focus.trim().is_empty() {
        String::new()
    } else {
        format!("\n\nAdditional review focus requested by user:\n{}", args.focus.trim())
    };
    let prompt = format!(
        "Perform a thorough, read-only code review of {scope_label}.\n\
Check for correctness bugs, security/permission regressions, unhandled error paths, concurrency issues, \
data-format compatibility risks, and missing tests. Read surrounding code before judging a change.\n\
Output findings ordered by severity (High / Medium / Low), citing exact file paths and line numbers with \
concrete fixes. If no material issues exist, state that plainly instead of inventing nits. Do not modify any files.{extra}\n\n\
{diff_block}"
    );
    let run_args = RunArgs {
        workspace: None,
        access: args.access,
        prompt: Some(prompt),
        cwd: Some(cwd),
        model: args.model,
        // 审查命令始终锁定在规划模式 + 纯编程工具模式（不含浏览器/桌面/MCP）；支持沙箱的平台同时锁定只读沙箱
        mode: Some("plan".into()),
        sandbox: app.harness.sandbox().available().then(|| "read-only".into()),
        tools: Some("code".into()),
        no_tools: false,
        effort: args.effort,
        resume: None,
        profile: None,
        preview_profile: false,
        allow_history_transfer: false,
        no_memory: true,
        memory_read_only: false,
        compact_local: false,
        yes: false,
        json: args.json,
        verbose: args.verbose,
        writable_path: Vec::new(),
        allow_host: Vec::new(),
        max_steps: None,
        token_budget: None,
        budget_micros: None,
        timeout_secs: None,
        max_parallel_tools: None,
        verify_cmd: Vec::new(),
        expect_file: Vec::new(),
        expect_sha256: Vec::new(),
        check_item: Vec::new(),
        require_verification: false,
    };
    run(app, run_args).await
}

#[cfg(test)]
mod review_tests {
    use super::collect_review_diff;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn 仅新增未跟踪文件时审查包含新文件且不回退到上一提交并跳过敏感和排除文件() {
        let dir = std::env::temp_dir().join(format!("djg-cli-review-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init"]);
        std::fs::write(dir.join("base.rs"), "fn old_commit_marker() {}\n").unwrap();
        git(&dir, &["add", "base.rs"]);
        git(&dir, &["commit", "-m", "initial"]);

        // 干净工作区下默认模式不再静默回退审查旧提交，须显式传 --commit HEAD
        assert!(collect_review_diff(&dir, None, None, false, None).is_err());
        let commit_scope = collect_review_diff(&dir, None, Some("HEAD"), false, None).unwrap();
        assert!(commit_scope.diff_block.contains("old_commit_marker"));

        // 新增未跟踪源码 + 敏感 .env + 排除规则命中的文件
        std::fs::write(dir.join("new_feature.rs"), "fn brand_new_untracked() {}\n").unwrap();
        std::fs::write(dir.join(".env"), "API_KEY=secret-must-not-leak\n").unwrap();
        std::fs::write(dir.join("ignored_secret.txt"), "excluded-by-rule-marker\n").unwrap();

        let rules = djg_core::ContextRules::new(
            &dir,
            Vec::new(),
            vec![djg_core::Exclusion {
                id: "e1".into(),
                kind: djg_core::ExclusionKind::Path,
                pattern: "ignored_secret.txt".into(),
                created_at: 1,
            }],
        )
        .unwrap();
        let scope = collect_review_diff(&dir, None, None, false, Some(&rules)).unwrap();
        assert!(scope.files.iter().any(|f| f.contains("new_feature.rs")));
        assert!(scope.diff_block.contains("brand_new_untracked"));
        assert!(!scope.diff_block.contains("old_commit_marker"), "must not fall back to previous commit");
        assert!(!scope.diff_block.contains("secret-must-not-leak"), ".env must be skipped");
        assert!(!scope.diff_block.contains("excluded-by-rule-marker"), "excluded file must be skipped");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    #[test]
    fn 旧增量格式保持不变且支持重试重置() {
        let line = |e, verbose| stream_json("s", &e, verbose);
        assert_eq!(
            line(LiveEvent::TextDelta("a".into()), false).unwrap(),
            serde_json::json!({"type":"text_delta","session_id":"s","delta":"a"})
        );
        assert_eq!(line(LiveEvent::Reset, false).unwrap(), serde_json::json!({"type":"reset","session_id":"s"}));
        assert!(line(LiveEvent::ReasoningDelta("private".into()), false).is_none());
        assert_eq!(
            line(LiveEvent::ReasoningDelta("step".into()), true).unwrap(),
            serde_json::json!({"type":"reasoning_delta","session_id":"s","delta":"step"})
        );
        // 切换中英文后机器字段保持完全一致。
        let prev = djg_l10n::code();
        let zh = line(LiveEvent::TextDelta("hi".into()), false).unwrap();
        let zh_reset = line(LiveEvent::Reset, false).unwrap();
        djg_l10n::set("en");
        let en = line(LiveEvent::TextDelta("hi".into()), false).unwrap();
        let en_reset = line(LiveEvent::Reset, false).unwrap();
        djg_l10n::set(prev);
        assert_eq!(zh, en);
        assert_eq!(zh_reset, en_reset);
    }
}
