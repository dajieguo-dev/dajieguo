use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::event::{HarnessEvent, LiveEvent};
use crate::harness::Harness;
use crate::llm::ToolSchema;
use crate::session::{Session, SessionMeta};
use crate::settings::{PermissionMode, SandboxMode};
use crate::{ToolCapabilities, ToolDescriptor, ToolEffect, ToolIdentity};

/// 工具分类：决定 UI 图标与权限判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Execute,
    Search,
    Fetch,
    Think,
    Agent,
    /// 操作用户的电脑：截图、鼠标、键盘。
    Computer,
    /// 操作内置浏览器：导航、读取 DOM 快照、点击、输入、截图、执行 JS。
    Browser,
    /// 外部 MCP 服务提供的工具：做什么、碰什么都由那个服务决定，大结果看不到也管不到。
    Mcp,
    Other,
}

impl ToolKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Read => ::djg_l10n::t!("读取"),
            Self::Edit => ::djg_l10n::t!("编辑"),
            Self::Execute => ::djg_l10n::t!("执行"),
            Self::Search => ::djg_l10n::t!("搜索"),
            Self::Fetch => ::djg_l10n::t!("网络"),
            Self::Think => ::djg_l10n::t!("思考"),
            Self::Agent => ::djg_l10n::t!("子任务"),
            Self::Computer => ::djg_l10n::t!("电脑"),
            Self::Browser => ::djg_l10n::t!("浏览器"),
            Self::Mcp => "MCP",
            Self::Other => ::djg_l10n::t!("工具"),
        }
    }
}

/// 一次文件修改能不能留下改动前的版本（之后可以恢复）。审批前先预估，真正写入前还会再核对一遍。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreForecast {
    /// 会保存。
    Eligible,
    /// 在工作区之外。
    Outside,
    /// 前后版本加起来太大。
    TooLarge,
    /// 这个会话保存恢复版本的空间已满。
    Quota,
    /// 不是普通文件（链接、目录等）。
    Unsupported,
}

impl RestoreForecast {
    pub fn is_eligible(self) -> bool {
        self == Self::Eligible
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Eligible => ::djg_l10n::t!("改动前的版本会保存，之后可以恢复。"),
            Self::Outside => ::djg_l10n::t!("文件在工作区之外，改动前的版本不会保存，无法恢复。"),
            Self::TooLarge => {
                ::djg_l10n::t!("文件太大（前后两个版本合计超过 2 MiB），改动前的版本不会保存，无法恢复。")
            }
            Self::Quota => {
                ::djg_l10n::t!("这个会话保存恢复版本的空间已满（64 MiB），改动前的版本不会保存，无法恢复。")
            }
            Self::Unsupported => ::djg_l10n::t!("这类文件不支持保存恢复版本，无法恢复。"),
        }
    }
}

/// 工具调用的「意图」：给审批卡片和权限策略用。
#[derive(Clone, Debug, Default)]
pub struct ToolIntent {
    pub summary: String,
    /// 涉及的文件路径（已解析为绝对路径）。
    pub paths: Vec<PathBuf>,
    /// bash 的命令文本。
    pub command: Option<String>,
    /// 审批卡片里展示的详细内容（命令全文、diff 预览等）。
    pub detail: Option<String>,
    /// 工具主动声明需要越过沙箱（仅 bash）。
    pub escalated: bool,
    /// 文件修改能不能留下恢复版本的预估（仅编辑类工具）。
    pub restore: Option<RestoreForecast>,
}

impl ToolIntent {
    pub fn new(summary: impl Into<String>) -> Self {
        Self { summary: summary.into(), ..Default::default() }
    }

    pub fn path(mut self, p: PathBuf) -> Self {
        self.paths.push(p);
        self
    }

    pub fn command(mut self, c: impl Into<String>) -> Self {
        self.command = Some(c.into());
        self
    }

    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    pub fn restore(mut self, forecast: RestoreForecast) -> Self {
        self.restore = Some(forecast);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_form: Option<String>,
}

/// 待办清单是否全部已完成（空列表返回 `false`）。
pub fn todos_all_completed(todos: &[TodoItem]) -> bool {
    !todos.is_empty() && todos.iter().all(|t| t.status == TodoStatus::Completed)
}

/// 待办清单里是否还有未完成（`pending` 或 `in_progress`）的项。
pub fn has_incomplete_todos(todos: &[TodoItem]) -> bool {
    todos.iter().any(|t| t.status != TodoStatus::Completed)
}

/// 给 UI 的结构化展示信息，不进入模型上下文。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolDisplay {
    Text {
        text: String,
    },
    Command {
        command: String,
        output: String,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        truncated: bool,
    },
    Diff {
        path: String,
        diff: String,
        added: u32,
        removed: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<String>,
        /// 没保存恢复版本的原因（有 `checkpoint` 时为空）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unprotected: Option<RestoreForecast>,
    },
    FileRead {
        path: String,
        from_line: u32,
        to_line: u32,
        total_lines: u32,
    },
    Matches {
        summary: String,
        lines: Vec<String>,
    },
    Todos {
        items: Vec<TodoItem>,
    },
    Subagent {
        session_id: String,
        title: String,
    },
    Job {
        job_id: String,
    },
    Markdown {
        text: String,
    },
}

/// 工具返回的一张图片（截图等）。字节随 `ToolOutput` 传出，由引擎落盘，事件里只留 [`ToolImage`]。
#[derive(Clone, Debug)]
pub struct ToolImageData {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 事件里对已保存图片的引用：文件在会话的 artifacts 目录下。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolImage {
    pub file: String,
    pub media_type: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

#[derive(Clone, Debug)]
pub struct ToolOutput {
    /// 模型可见文本。
    pub text: String,
    pub is_error: bool,
    pub display: Option<ToolDisplay>,
    /// 跟文本一起给模型看的图片。只有支持看图的模型才会真的收到。
    pub images: Vec<ToolImageData>,
}

impl ToolOutput {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: false, display: None, images: Vec::new() }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self { text: text.into(), is_error: true, display: None, images: Vec::new() }
    }

    pub fn display(mut self, d: ToolDisplay) -> Self {
        self.display = Some(d);
        self
    }

    pub fn image(mut self, image: ToolImageData) -> Self {
        self.images.push(image);
        self
    }
}

/// 工具调用时能拿到的上下文。
#[derive(Clone)]
pub struct ToolContext {
    pub harness: Harness,
    pub session: Arc<Session>,
    pub call_id: String,
    pub cancel: CancellationToken,
    pub workspace: PathBuf,
    pub observer: Arc<FileObserver>,
    /// 子 Agent 嵌套深度，主会话为 0。
    pub depth: u32,
    pub root_run_id: Option<uuid::Uuid>,
}

impl ToolContext {
    /// 向 UI 推送工具的实时输出片段。
    pub fn progress(&self, chunk: impl Into<String>) {
        self.harness.bus().emit(HarnessEvent::Live {
            session_id: self.session.id.clone(),
            event: LiveEvent::ToolProgress { call_id: self.call_id.clone(), chunk: chunk.into() },
        });
    }

    /// 在工具执行期间提前给 UI 一份展示信息。
    pub fn set_display(&self, display: ToolDisplay) {
        self.harness.bus().emit(HarnessEvent::Live {
            session_id: self.session.id.clone(),
            event: LiveEvent::ToolDisplay { call_id: self.call_id.clone(), display },
        });
    }

    /// 相对路径按工作区解析，支持 `~`。
    pub fn resolve_path(&self, raw: &str) -> PathBuf {
        resolve_path(&self.workspace, raw)
    }

    /// 项目的上下文规则（固定的文件、排除规则）。读不出来时给出写好的拒绝原因，工具据此返回错误结果。
    pub fn context_rules(&self) -> Result<Arc<crate::context::ContextRules>, String> {
        self.harness.context_rules(&self.workspace).map_err(|e| crate::context::rules_unreadable(&e))
    }

    pub fn permission_mode(&self) -> PermissionMode {
        let (read_only, mode) = self.session.with_meta(|meta| (meta.read_only(), meta.permission_mode));
        if read_only {
            return mode;
        }
        self.root_permission_mode()
    }

    /// 只读的子任务（探索、审查、自己建的只读角色，以及它们派生的）保留只读限制，审批策略跟随根会话。
    pub fn root_permission_mode(&self) -> PermissionMode {
        let (mode, root_id) = self
            .session
            .with_meta(|meta| (meta.permission_mode, meta.parent.as_ref().map(|p| p.root_session_id.clone())));
        if let Some(root_id) = root_id
            && let Some(root_mode) = self.harness.lightweight_meta(&root_id).map(|m| m.permission_mode)
        {
            return root_mode;
        }
        mode
    }

    pub fn unattended(&self) -> bool {
        let (scheduled, root_id) = self
            .session
            .with_meta(|meta| (meta.is_scheduled(), meta.parent.as_ref().map(|p| p.root_session_id.clone())));
        scheduled || root_id.and_then(|id| self.harness.lightweight_meta(&id)).is_some_and(|m| m.is_scheduled())
    }

    pub fn network_allowed(&self) -> bool {
        let (root_id, scheduled, allowed) = self.session.with_meta(|meta| {
            (meta.parent.as_ref().map(|p| p.root_session_id.clone()), meta.is_scheduled(), meta.scheduled_network)
        });
        if let Some(root) = root_id.and_then(|id| self.harness.lightweight_meta(&id)) {
            return !root.is_scheduled() || root.scheduled_network;
        }
        !scheduled || allowed
    }

    pub fn sandbox_mode(&self) -> SandboxMode {
        let (root_id, sandbox_mode) =
            self.session.with_meta(|meta| (meta.parent.as_ref().map(|p| p.root_session_id.clone()), meta.sandbox_mode));
        if let Some(root) = root_id.and_then(|id| self.harness.lightweight_meta(&id)) {
            let root_mode = root.sandbox_mode;
            if root_mode == SandboxMode::ReadOnly || sandbox_mode == SandboxMode::ReadOnly {
                return SandboxMode::ReadOnly;
            }
            if root_mode == SandboxMode::WorkspaceWrite {
                return SandboxMode::WorkspaceWrite;
            }
        }
        sandbox_mode
    }
}

pub fn resolve_path(workspace: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let expanded: PathBuf = if raw == "~" {
        home_dir().unwrap_or_else(|| PathBuf::from("/"))
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\").filter(|_| cfg!(windows))) {
        home_dir().unwrap_or_else(|| PathBuf::from("/")).join(rest)
    } else {
        PathBuf::from(raw)
    };
    let abs = if expanded.is_absolute() { expanded } else { workspace.join(expanded) };
    normalize_path(&abs)
}

pub fn home_dir() -> Option<PathBuf> {
    // Windows 上没有 HOME（Git Bash 之类的环境里才有），用户目录在 USERPROFILE 里
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    var("HOME").or_else(|| var("USERPROFILE")).map(PathBuf::from)
}

/// 词法归一化（去掉 `.` 与 `..`），不访问文件系统。
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[async_trait]
pub trait Tool: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn description(&self) -> String;
    /// JSON Schema（object）。
    fn parameters(&self) -> Value;
    fn kind(&self) -> ToolKind;
    /// 在原分类上附加行为。权限、模式和并发约束取更严格者。
    fn extra_effects(&self) -> &[ToolEffect] {
        &[]
    }
    /// 同名同参数的实现改变行为时递增。动态来源即使未提供版本，也会比较实际定义。
    fn definition_revision(&self) -> u64 {
        0
    }
    /// 眼下能不能用。返回 false 时不暴露给模型（例如功能在设置里关着）。
    fn available(&self) -> bool {
        true
    }
    /// 为真时，相邻的此类调用并发执行。
    fn concurrency_safe(&self) -> bool {
        false
    }
    /// 仅在规划模式下暴露给模型。
    fn plan_mode_only(&self) -> bool {
        false
    }
    fn intent(&self, _args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(self.name())
    }
    /// 这次调用会读写的路径（只看参数，不访问文件系统；相对路径按 `workspace` 解析）。
    /// 项目的上下文排除规则据此拒绝调用、屏蔽历史里的结果；读写文件的工具必须实现，其余用默认。
    fn context_paths(&self, _args: &Value, _workspace: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    /// 为真表示这个工具列出的是一棵目录树（搜索、列目录）：结果里可能带着树里任何文件的名字或内容，
    /// 所以执行时要自己跳过被排除的路径；历史里在排除规则加入之前取得的这类结果会整条屏蔽。
    fn lists_tree(&self) -> bool {
        false
    }
    /// 在审批前解析目标。实现只能读取本地状态，不能执行待批准的动作。
    async fn prepare(&self, _args: &mut Value, _cx: &ToolContext) -> Result<(), String> {
        Ok(())
    }
    fn redact_recorded_arguments(&self, _args: &mut Value) {}
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput;
}

/// 只收窄可用工具。实现应是无副作用的纯判断。
pub trait ToolFilter: Send + Sync {
    fn allows(&self, tool: &dyn Tool, session: &SessionMeta) -> bool;
}

/// 随会话变化的工具来源（例如 MCP 服务提供的工具）。这些工具不进全局的 [`ToolRegistry`]：
/// 只有来源认可的会话才看得到，别的项目、子任务、定时任务里根本没有它们。
pub trait ToolSource: Send + Sync + 'static {
    /// 同一插件的多个来源应提供稳定且不同的 ID，旧实现按注册次序编号。
    fn source_id(&self) -> Option<&str> {
        None
    }
    /// 在同一请求内保持工具定义稳定，变更后宿主会拒绝过期调用。
    fn tools_for(&self, meta: &SessionMeta) -> Vec<Arc<dyn Tool>>;
}

impl ToolKind {
    pub fn from_effect(effect: ToolEffect) -> Option<ToolKind> {
        Some(match effect {
            ToolEffect::Read => ToolKind::Read,
            ToolEffect::Write => ToolKind::Edit,
            ToolEffect::Execute => ToolKind::Execute,
            ToolEffect::Network => ToolKind::Fetch,
            ToolEffect::Computer => ToolKind::Computer,
            ToolEffect::Browser => ToolKind::Browser,
            ToolEffect::External => ToolKind::Mcp,
            ToolEffect::Interactive | ToolEffect::Delegate | ToolEffect::Office => return None,
        })
    }
}

pub fn capabilities(tool: &dyn Tool, dynamic: bool) -> ToolCapabilities {
    use ToolEffect::*;
    let mut effects = tool.extra_effects().to_vec();
    match tool.kind() {
        ToolKind::Read | ToolKind::Search => effects.push(Read),
        ToolKind::Edit => effects.push(Write),
        ToolKind::Execute => effects.push(Execute),
        ToolKind::Fetch => effects.push(Network),
        ToolKind::Computer => effects.push(Computer),
        ToolKind::Browser => effects.push(Browser),
        ToolKind::Mcp => effects.push(External),
        _ => {}
    }
    match tool.name() {
        "ask_user_question" | "exit_plan_mode" => effects.push(Interactive),
        "subagent" => effects.push(Delegate),
        name if name.starts_with("office_") => effects.push(Office),
        _ => {}
    }
    effects.sort_unstable();
    effects.dedup();
    ToolCapabilities {
        effects,
        parallel: !dynamic && tool.concurrency_safe() && tool.extra_effects().is_empty(),
        plan_only: tool.plan_mode_only(),
        lists_tree: tool.lists_tree(),
    }
}

#[derive(Clone)]
pub struct ResolvedTool {
    pub tool: Arc<dyn Tool>,
    pub descriptor: Arc<ToolDescriptor>,
}

type DefinitionCache = Arc<Mutex<Option<(u64, Arc<ToolDescriptor>)>>>;

#[derive(Clone)]
pub(crate) struct Registration {
    pub tool: Arc<dyn Tool>,
    pub owner: &'static str,
    pub source: String,
    // 缓存随静态实例一起失效，不在注册表锁内调用第三方代码。
    cache: DefinitionCache,
}

impl Registration {
    pub fn new(owner: &'static str, source: String, tool: Arc<dyn Tool>) -> Self {
        Self { tool, owner, source, cache: Arc::default() }
    }

    pub fn resolve(self) -> ResolvedTool {
        let tool = self.tool;
        let version = tool.definition_revision();
        if let Some((revision, descriptor)) = &*self.cache.lock()
            && version == *revision
        {
            return ResolvedTool { tool, descriptor: descriptor.clone() };
        }
        let schema = ToolRegistry::schema_of(tool.as_ref());
        let capabilities = capabilities(tool.as_ref(), self.source != "static");
        let data = serde_json::to_vec(&(&schema, &capabilities, tool.kind(), version)).expect("serializable tool");
        let identity = ToolIdentity {
            plugin_id: self.owner.into(),
            source_id: self.source,
            name: schema.name.clone(),
            revision: content_digest(&data),
        };
        let descriptor = Arc::new(ToolDescriptor { identity, capabilities, schema });
        *self.cache.lock() = Some((version, descriptor.clone()));
        ResolvedTool { tool, descriptor }
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<IndexMap<String, Registration>>,
}

impl ToolRegistry {
    pub fn register(&self, tool: Arc<dyn Tool>) {
        self.register_owned("host", tool);
    }

    pub(crate) fn register_owned(&self, owner: &'static str, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        self.tools.write().insert(name, Registration::new(owner, "static".into(), tool));
    }

    pub(crate) fn registrations(&self) -> Vec<Registration> {
        self.tools.read().values().cloned().collect()
    }

    pub(crate) fn registration(&self, name: &str) -> Option<Registration> {
        self.tools.read().get(name).cloned()
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.read().get(name).map(|r| r.tool.clone())
    }

    pub fn all(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.read().values().map(|r| r.tool.clone()).collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.read().keys().cloned().collect()
    }

    pub fn schema_of(tool: &dyn Tool) -> ToolSchema {
        ToolSchema { name: tool.name().to_string(), description: tool.description(), parameters: tool.parameters() }
    }

    pub fn schema_of_cached(&self, tool: &dyn Tool) -> ToolSchema {
        if let Some(r) = self.registration(tool.name())
            && std::ptr::addr_eq(r.tool.as_ref(), tool)
        {
            return r.resolve().descriptor.schema.clone();
        }
        Self::schema_of(tool)
    }
}

/// 对 read 真正读到的字节做摘要，避免重新打开路径时记录了另一个版本。
#[derive(Default)]
pub struct FileDigest(sha2::Sha256);

impl FileDigest {
    pub fn update(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 32] {
        use sha2::Digest;
        self.0.finalize().into()
    }
}

#[derive(Default)]
pub struct FileObserver {
    seen: Mutex<HashMap<PathBuf, [u8; 32]>>,
}

impl FileObserver {
    pub fn record_digest(&self, path: &Path, digest: [u8; 32]) {
        self.seen.lock().insert(normalize_path(path), digest);
    }

    pub fn record_content(&self, path: &Path, content: &[u8]) {
        use sha2::Digest;
        self.record_digest(path, sha2::Sha256::digest(content).into());
    }

    /// 返回该会话最近一次读取或写入记录的摘要，作为跨会话冲突检查的基准。
    pub fn observed_digest(&self, path: &Path) -> Option<[u8; 32]> {
        self.seen.lock().get(&normalize_path(path)).copied()
    }

    /// 二进制文档修改前核对：必须本会话读过同一份字节，且磁盘内容此后未变。
    pub fn read_bytes_for_edit(&self, path: &Path) -> Result<Vec<u8>, String> {
        use sha2::Digest;
        let previous = self.seen.lock().get(&normalize_path(path)).copied().ok_or_else(|| {
            ::djg_l10n::t!("文件 {} 已存在，但本会话还没有读取过它。请先用文档读取工具读取再修改。", path.display())
        })?;
        if !std::fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err(::djg_l10n::t!("{} 不是普通文件。", path.display()));
        }
        let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("无法读取现有文件：{e}"; e: e))?;
        if previous != <[u8; 32]>::from(sha2::Sha256::digest(&bytes)) {
            return Err(::djg_l10n::t!("文件 {} 在上次读取之后被修改过。请重新读取最新内容再修改。", path.display()));
        }
        Ok(bytes)
    }

    /// 校验后续传给 save_file 的同一份内容，不再重新打开文件作为写入基准。
    pub fn read_for_edit(&self, path: &Path) -> Result<String, String> {
        use sha2::Digest;
        let previous = self.seen.lock().get(&normalize_path(path)).copied().ok_or_else(|| {
            ::djg_l10n::t!("文件 {} 已存在，但本会话还没有读取过它。请先用 read 工具读取再修改。", path.display())
        })?;
        if !std::fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err(::djg_l10n::t!("{} 不是普通文件。", path.display()));
        }
        let text = std::fs::read_to_string(path).map_err(|e| ::djg_l10n::t!("无法读取现有文件：{e}"; e: e))?;
        if previous != <[u8; 32]>::from(sha2::Sha256::digest(text.as_bytes())) {
            return Err(::djg_l10n::t!(
                "文件 {} 在上次读取之后被修改过。请重新用 read 工具读取最新内容再修改。",
                path.display()
            ));
        }
        Ok(text)
    }
}

pub fn content_digest(content: &[u8]) -> String {
    crate::sha256_hex(content)
}

static SAVE_PATH_LOCKS: std::sync::LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// 核对磁盘内容后写入。临时文件与目标在同一目录，写入失败时保留原文件。
/// `path` 是符号链接时写到链接指向的真实文件，链接本身保持不变（比如 `CLAUDE.md -> AGENTS.md`）。
pub fn save_file(path: &Path, expected: Option<&[u8]>, content: &[u8]) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write};

    let resolved;
    let path = if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        resolved = std::fs::canonicalize(path)?;
        resolved.as_path()
    } else {
        path
    };
    let verify = || -> std::io::Result<Option<std::fs::Permissions>> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() > 1 {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            ::djg_l10n::t!("文件有多个硬链接，请另存为。"),
                        ));
                    }
                }
                if meta.permissions().readonly() {
                    return Err(Error::from(ErrorKind::PermissionDenied));
                }
                if expected.is_some_and(|expected| expected.len() as u64 == meta.len())
                    && std::fs::read(path)?.as_slice() == expected.unwrap_or_default()
                {
                    return Ok(Some(meta.permissions()));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound && expected.is_none() => return Ok(None),
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        Err(Error::new(ErrorKind::AlreadyExists, ::djg_l10n::t!("磁盘上的文件已变化，请重新检查后保存。")))
    };
    // 同一进程内不同会话对同一目标文件的写互斥：从核对 expected 到 rename 覆盖全程串行，消除并发覆盖丢数据窗口。
    let path_lock = if expected.is_some() {
        let key = normalize_path(path);
        Some({
            let mut map = SAVE_PATH_LOCKS.lock();
            if map.len() > 4096 {
                map.retain(|_, v| Arc::strong_count(v) > 1);
            }
            map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
        })
    } else {
        None
    };
    let _path_guard = path_lock.as_ref().map(|m| m.lock());
    let permissions = verify()?;
    let parent = path.parent().ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
    let tmp = parent.join(format!(".dajieguo-save-{}", crate::harness::new_id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 已有文件先按 0600 写，改完再套回原来的权限（私密文件不会在中途被别人读到）；
        // 新文件用系统默认（0666 去掉 umask），和别的程序新建出来的文件一样。
        options.mode(if permissions.is_some() { 0o600 } else { 0o666 });
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(content)?;
        if let Some(permissions) = permissions {
            // 尽力而为：exFAT、网络盘这类没有 POSIX 权限的文件系统会拒绝，此时文件保持更严的 0600，不影响保存。
            let _ = file.set_permissions(permissions);
            #[cfg(target_os = "macos")]
            {
                use std::os::fd::AsRawFd;
                let original = std::fs::File::open(path)?;
                // SAFETY: 两个文件都在作用域内，只复制 ACL 和扩展属性。
                let result = unsafe {
                    libc::fcopyfile(
                        original.as_raw_fd(),
                        file.as_raw_fd(),
                        std::ptr::null_mut(),
                        libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
                    )
                };
                if result != 0 {
                    let error = Error::last_os_error();
                    // 文件系统不支持扩展属性 / ACL 时跳过，别的错误照常报告。
                    if !matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EPERM | libc::ENOSYS | libc::EINVAL))
                    {
                        return Err(error);
                    }
                }
            }
        }
        file.sync_all()?;
        verify()?;
        if expected.is_some() {
            return std::fs::rename(&tmp, path);
        }
        match std::fs::hard_link(&tmp, path) {
            // 硬链接保证内容完整出现、且不会覆盖别人刚建的文件。
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(e),
            Err(_) => {
                // 文件系统不支持硬链接（exFAT、部分网络盘）：O_EXCL 创建同样不会覆盖已有文件。
                let mut created = options.open(path)?;
                created.write_all(content).and_then(|_| created.sync_all()).inspect_err(|_| {
                    let _ = std::fs::remove_file(path);
                })
            }
        }
    })();
    let _ = std::fs::remove_file(tmp);
    result
}

/// 头尾保留、中间省略；返回 (文本, 是否被截断)。按字符计数，UTF-8 安全。
pub fn limit_text(text: &str, limit: usize) -> (String, bool) {
    // 字节数不超过 limit 时字符数必然也不超过，先走 O(1) 快速路径。
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    let total = text.chars().count();
    if total <= limit {
        return (text.to_string(), false);
    }
    let head_n = limit * 6 / 10;
    let tail_n = limit - head_n;
    let head_end = text.char_indices().nth(head_n).map_or(text.len(), |(i, _)| i);
    let tail_start =
        if tail_n == 0 { text.len() } else { text.char_indices().rev().nth(tail_n - 1).map_or(0, |(i, _)| i) };
    let omitted = total - head_n - tail_n;
    (
        ::djg_l10n::t!("{head}\n\n[... 省略 {omitted} 个字符 ...]\n\n{tail}"; head: &text[..head_end], omitted: omitted, tail: &text[tail_start..]),
        true,
    )
}

#[cfg(test)]
mod save_tests {
    use super::*;

    #[test]
    fn 记录读取内容时不能采信路径上的新版本() {
        let path = std::env::temp_dir().join(crate::new_id());
        std::fs::write(&path, b"old").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"new").unwrap();
        let observer = FileObserver::default();
        observer.record_content(&path, &bytes);
        assert!(observer.read_for_edit(&path).is_err());
        observer.record_content(&path, b"new");
        assert_eq!(observer.read_for_edit(&path).unwrap(), "new");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn 保存保护已有内容和新文件() {
        let dir = std::env::temp_dir().join(crate::harness::new_id());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sample");
        save_file(&path, None, b"original").unwrap();
        assert!(save_file(&path, None, b"unexpected").is_err());
        std::fs::write(&path, b"external").unwrap();
        assert!(save_file(&path, Some(b"original"), b"edited").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external");
        save_file(&path, Some(b"external"), b"resolved").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"resolved");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn 保存时跟随符号链接且新文件用默认权限() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(crate::harness::new_id());
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("AGENTS.md");
        let link = dir.join("CLAUDE.md");
        std::fs::write(&target, b"old").unwrap();
        std::os::unix::fs::symlink("AGENTS.md", &link).unwrap();
        // 通过链接保存：链接还是链接，改的是它指向的文件；内容核对也是对着真实文件。
        assert!(save_file(&link, Some(b"stale"), b"new").is_err());
        save_file(&link, Some(b"old"), b"new").unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        // 悬空链接不是新文件，不能顺着它建出文件。
        let dangling = dir.join("dangling");
        std::os::unix::fs::symlink("missing", &dangling).unwrap();
        assert!(save_file(&dangling, None, b"x").is_err());
        assert!(!dir.join("missing").exists());
        // 已有文件保持原来的权限；新文件和别的程序新建的一样，不是 0600。
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        save_file(&target, Some(b"new"), b"newer").unwrap();
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
        let fresh = dir.join("fresh");
        let reference = dir.join("reference");
        save_file(&fresh, None, b"content").unwrap();
        std::fs::File::create(&reference).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode(),
            std::fs::metadata(&reference).unwrap().permissions().mode()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 二进制文档覆盖前必须读过且未被外部修改() {
        let dir = std::env::temp_dir().join(format!("djg-observer-bin-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("合同.docx");
        let bytes = [0u8, 159, 146, 150, 255, 0, 10];
        std::fs::write(&path, bytes).unwrap();

        let observer = FileObserver::default();
        assert!(observer.read_bytes_for_edit(&path).is_err(), "未读取过的文件不能覆盖");
        observer.record_content(&path, &bytes);
        assert_eq!(observer.read_bytes_for_edit(&path).unwrap(), bytes);

        std::fs::write(&path, [0u8, 1, 2, 3]).unwrap();
        assert!(observer.read_bytes_for_edit(&path).is_err(), "磁盘被改动后旧摘要不能继续覆盖");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod limit_text_fast_tests {
    use super::*;

    fn reference(text: &str, limit: usize) -> (String, bool) {
        let total = text.chars().count();
        if total <= limit {
            return (text.to_string(), false);
        }
        let head_n = limit * 6 / 10;
        let tail_n = limit - head_n;
        let head: String = text.chars().take(head_n).collect();
        let tail: String = text.chars().skip(total - tail_n).collect();
        let omitted = total - head_n - tail_n;
        (format!("{head}\n\n[... 省略 {omitted} 个字符 ...]\n\n{tail}"), true)
    }

    #[test]
    fn 截断快速实现与原实现结果一致() {
        let long: String = (0..300).map(|i| ['a', '中', '🚀', 'é', 'b'][i % 5]).collect();
        for limit in [0, 1, 2, 3, 7, 10, 25, 299, 300, 301, 1000] {
            assert_eq!(limit_text(&long, limit), reference(&long, limit), "limit {limit}");
        }
        assert_eq!(limit_text("abc", 10), ("abc".into(), false));
    }
}
