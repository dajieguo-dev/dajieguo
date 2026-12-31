//! 子任务（子 Agent）：执行后端，以及决定子任务「以什么身份、带什么限制」去做事的角色。
//!
//! 角色是一份带版本的说明书：写给子任务的说明、能用的工具、偏好的模型、步数与用量上限、还能往下派生几层。
//! 角色**只能收紧，不能放宽**：权限模式、沙箱、命令规则、电脑操作都不由角色决定，子任务的权限永远不超过父任务，
//! 角色里没有任何一项能多给一点权限。子任务启动时把角色「固定」成一份快照（[`RolePin`]）写进自己的元数据，
//! 之后再改、再删角色都不影响它；而权限、沙箱、层数上限这些安全规则是每次调用时现看的，收紧了立刻生效。

use std::collections::HashSet;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::agent::Inbound;
use crate::event::EventKind;
use crate::harness::Harness;
use crate::llm::ModelRef;
use crate::message::Part;
use crate::session::SessionMeta;
use crate::settings::{PermissionMode, SandboxMode};
use crate::tool::ToolContext;

pub const GENERAL_ROLE: &str = "general";
pub const EXPLORE_ROLE: &str = "explore";
pub const REVIEW_ROLE: &str = "review";
pub const TEST_ANALYSIS_ROLE: &str = "test-analysis";
pub const VERIFIER_ROLE: &str = "verifier";

/// 自己建的角色最多几个。
pub const MAX_CUSTOM_ROLES: usize = 20;
pub const MAX_ROLE_ID_CHARS: usize = 32;
pub const MAX_ROLE_NAME_CHARS: usize = 40;
pub const MAX_ROLE_DESCRIPTION_CHARS: usize = 200;
/// 角色说明最长多少字：它每次都会进子任务的系统提示。
pub const MAX_ROLE_INSTRUCTION_CHARS: usize = 4_000;
pub const MAX_ROLE_STEPS: u32 = 1_000;
pub const MIN_ROLE_BUDGET: u64 = 1_000;
pub const MAX_ROLE_DEPTH: u32 = 5;

/// 子任务的角色。落盘格式只增不删，字段名固定。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentRole {
    /// 稳定的标识（小写字母、数字、`-`、`_`，以字母开头）：模型用它指定角色，内置角色的标识不能占用。
    pub id: String,
    /// 界面上显示的名字。
    pub name: String,
    /// 每改一次加一。已经启动的子任务带着启动时的版本，不受后来的修改影响。
    pub revision: u32,
    /// 写给主模型看的一句话：什么时候该选这个角色。
    pub description: String,
    /// 追加到子任务系统提示里的角色说明。
    pub instructions: String,
    /// 只读：子任务只能看、不能改（规划模式 + 只读沙箱），它再派生的子任务也一样。
    pub read_only: bool,
    /// 只能用这些工具（还要同时是父任务能用的）；没有就不额外限制。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// 单轮最多几步（不会超过全局的上限）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// 这个子任务（含它再派生的）预计最多用多少 Token；不会超过父任务剩下的额度。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub budget: Option<u64>,
    /// 这个子任务还能往下再派生几层；0 就是不能再派生。不会超过全局的层数上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    /// 内置角色（不落盘，也不能修改，可以复制成自己的角色再改）。
    #[serde(skip)]
    pub builtin: bool,
    /// 偏好的模型。接收方（服务商的协议与地址）和父任务不同时不会自动切换，沿用父任务的模型。
    /// 放在最后：配置文件里表要排在普通字段后面。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_preference: Option<ModelRef>,
}

impl Default for AgentRole {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            revision: 1,
            description: String::new(),
            instructions: String::new(),
            read_only: false,
            tools: None,
            max_steps: None,
            budget: None,
            max_depth: None,
            builtin: false,
            model_preference: None,
        }
    }
}

impl AgentRole {
    /// 内置角色的标识（自己建的角色不能占用）。
    pub const BUILTIN_IDS: [&'static str; 5] =
        [GENERAL_ROLE, EXPLORE_ROLE, REVIEW_ROLE, TEST_ANALYSIS_ROLE, VERIFIER_ROLE];

    /// 内置角色。名字跟着界面语言走；说明和指令是给模型看的，一律英文。
    pub fn builtins() -> Vec<AgentRole> {
        vec![
            Self::built_in(
                GENERAL_ROLE,
                ::djg_l10n::t!("通用"),
                "Does a self-contained piece of work with the same permissions as you: it can read, edit files and \
run commands.",
                "",
                false,
            ),
            Self::built_in(
                EXPLORE_ROLE,
                ::djg_l10n::t!("只读探索"),
                "Investigates the codebase: searches, reads files and runs read-only commands, then reports what it \
found.",
                "",
                true,
            ),
            Self::built_in(
                REVIEW_ROLE,
                ::djg_l10n::t!("只读审查"),
                "Reviews a change or a set of files: finds bugs, risky edits, missing tests and style problems, and \
reports them with file paths and line numbers.",
                "Review the code you are pointed to. Look for correctness bugs, unhandled errors and edge cases, \
concurrency and security problems, risky changes to behavior or stored data formats, and missing or weak tests. Read \
the surrounding code before judging a line. Report the findings ordered by severity; for each one give the file path \
and line number, what is wrong, why it matters and a concrete fix. If you find nothing, say so plainly instead of \
inventing issues. Do not modify anything.",
                true,
            ),
            Self::built_in(
                TEST_ANALYSIS_ROLE,
                ::djg_l10n::t!("测试分析"),
                "Analyzes tests: reads the tests and the code they cover, explains failures from the output you pass \
in, and finds missing, weak or flaky tests.",
                "Analyze the tests. Read the test code and the code it covers. When you are given a failing test or \
its output, find the most likely root cause and say whether the test or the code is wrong. Otherwise look for \
behavior with no test, assertions that cannot fail, flaky patterns (timing, ordering, shared state, the real clock or \
network) and tests that pass for the wrong reason. You cannot run builds or tests in this role: work from the code \
and from output the caller includes in the prompt. Report concrete findings with file paths and line numbers, and \
the test you would add or change. Do not modify anything.",
                true,
            ),
            Self {
                id: VERIFIER_ROLE.into(),
                name: ::djg_l10n::t!("独立验证").into(),
                description: "Independently verifies changes by reading code and running builds, tests, or linters \
without editing source files, returning evidence-backed pass/fail results."
                    .into(),
                instructions: "You are an independent verifier. Do not edit source files; you only inspect files and \
run build, test, lint, or type-check commands to verify that the claimed work actually meets the requirements. \
Inspect the diff or target files first, run the concrete verification commands, and report an explicit PASS or FAIL \
verdict backed by exact commands, exit codes, and failing output lines. Never guess or claim tests passed without \
running them."
                    .into(),
                read_only: false,
                tools: Some(vec![
                    "bash".into(),
                    "read".into(),
                    "batch_read".into(),
                    "read_output".into(),
                    "glob".into(),
                    "grep".into(),
                    "ls".into(),
                    "job_output".into(),
                    "job_kill".into(),
                ]),
                builtin: true,
                ..Default::default()
            },
        ]
    }

    fn built_in(id: &str, name: &str, description: &str, instructions: &str, read_only: bool) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            instructions: instructions.into(),
            read_only,
            builtin: true,
            ..Default::default()
        }
    }

    pub fn builtin(id: &str) -> Option<AgentRole> {
        Self::builtins().into_iter().find(|role| role.id == id)
    }

    /// 能不能存：写不对就给出说明（界面原样显示给用户）。
    pub fn validate(&self) -> Result<(), String> {
        let valid_id = self.id.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && self.id.chars().count() <= MAX_ROLE_ID_CHARS
            && self.id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
        if !valid_id {
            return Err(::djg_l10n::t!(
                "标识只能用小写字母、数字、- 和 _，以字母开头，最长 {n} 个字符。"; n: MAX_ROLE_ID_CHARS
            ));
        }
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > MAX_ROLE_NAME_CHARS || name.contains(['\n', '\r']) {
            return Err(::djg_l10n::t!("名字不能为空，也不能超过 {n} 个字，不能换行。"; n: MAX_ROLE_NAME_CHARS));
        }
        if self.description.chars().count() > MAX_ROLE_DESCRIPTION_CHARS || self.description.contains(['\n', '\r']) {
            return Err(::djg_l10n::t!("说明不能超过 {n} 个字，不能换行。"; n: MAX_ROLE_DESCRIPTION_CHARS));
        }
        if self.instructions.chars().count() > MAX_ROLE_INSTRUCTION_CHARS {
            return Err(::djg_l10n::t!("角色指令不能超过 {n} 个字。"; n: MAX_ROLE_INSTRUCTION_CHARS));
        }
        if let Some(tools) = &self.tools
            && tools.iter().any(|tool| {
                tool.is_empty()
                    || tool.len() > 64
                    || !tool.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
        {
            return Err(::djg_l10n::t!("工具名不对。").into());
        }
        if self.max_steps.is_some_and(|steps| steps == 0 || steps > MAX_ROLE_STEPS) {
            return Err(::djg_l10n::t!("步数上限要在 1 到 {n} 之间。"; n: MAX_ROLE_STEPS));
        }
        if self.budget.is_some_and(|budget| budget < MIN_ROLE_BUDGET) {
            return Err(::djg_l10n::t!("用量上限不能小于 {n} Token。"; n: ::djg_l10n::units::tokens(MIN_ROLE_BUDGET)));
        }
        if self.max_depth.is_some_and(|depth| depth > MAX_ROLE_DEPTH) {
            return Err(::djg_l10n::t!("层数不能超过 {n}。"; n: MAX_ROLE_DEPTH));
        }
        if self.revision == 0 {
            return Err(::djg_l10n::t!("版本号要从 1 开始。").into());
        }
        Ok(())
    }

    /// 除版本号和内置标记之外的内容有没有变：改了才算新版本。工具名单只看有哪些，不看排的先后。
    pub fn same_content(&self, other: &AgentRole) -> bool {
        let plain = |role: &AgentRole| {
            let mut plain = AgentRole { revision: 0, builtin: false, ..role.clone() };
            if let Some(tools) = &mut plain.tools {
                tools.sort();
            }
            plain
        };
        plain(self) == plain(other)
    }
}

/// 子任务启动时固定下来的角色：版本、说明和限制都以这份为准，之后再改、再删角色都不影响它。
/// 存在子会话的元数据里，所以历史会话不依赖角色还在不在。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RolePin {
    pub id: String,
    pub name: String,
    pub revision: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    /// 只读（含从父任务继承来的只读）。
    #[serde(default)]
    pub read_only: bool,
    /// 能用的工具，已经和父任务的限制取过交集；没有就不额外限制。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    /// 往下最深能派生到第几层（绝对深度，已经和父任务的取过较小值）；没有就只看全局的层数上限。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_child_depth: Option<u32>,
}

/// 用户自己建的角色放在哪里由实现者决定（默认实现放在配置文件里）。
pub trait RoleDirectory: Send + Sync {
    fn custom_roles(&self) -> Vec<AgentRole>;
}

/// 没有配置角色来源：只有内置角色。
pub struct NoRoles;

impl RoleDirectory for NoRoles {
    fn custom_roles(&self) -> Vec<AgentRole> {
        Vec::new()
    }
}

/// 没有生效的自建角色，以及原因（手写配置文件时才会遇到）。
#[derive(Clone, Debug, PartialEq)]
pub struct RoleProblem {
    pub id: String,
    pub reason: String,
}

/// 现在能选的角色：内置的在前，自己建的在后。
#[derive(Clone, Debug, Default)]
pub struct RoleCatalog {
    pub roles: Vec<AgentRole>,
    pub problems: Vec<RoleProblem>,
}

/// 解析好的启动方案：子会话该怎么建。
#[derive(Clone, Debug)]
pub struct RoleLaunch {
    pub pin: RolePin,
    pub mode: PermissionMode,
    pub sandbox: SandboxMode,
    /// 角色偏好的、用得上的模型；没有就沿用父任务的。
    pub model: Option<ModelRef>,
    /// 该模型对应的接收方指纹（仅当 `model` 非空且可用时有值）。
    pub model_recipient: Option<String>,
    /// 子任务自己的用量额度（已经压到父任务剩下的额度以内）；没有就只受父任务的额度约束。
    pub token_budget: Option<u64>,
    /// 要记在子会话里的提示（比如偏好的模型没有用上）。
    pub notices: Vec<String>,
}

impl SessionMeta {
    /// 只读的子任务：角色是只读的，或者从只读的父任务继承来。旧版本写下的探索子任务（没有快照）也算。
    pub fn read_only(&self) -> bool {
        self.role.as_ref().is_some_and(|role| role.read_only) || self.profile.as_deref() == Some(EXPLORE_ROLE)
    }
}

fn intersect(a: Option<&Vec<String>>, b: Option<&Vec<String>>) -> Option<Vec<String>> {
    match (a, b) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only.clone()),
        (Some(a), Some(b)) => Some(a.iter().filter(|name| b.contains(name)).cloned().collect()),
    }
}

fn stricter<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// 逐个看自己建的角色（按顺序）能不能生效：`None` 是可以，`Some(原因)` 是不生效的原因——
/// 标识被内置角色或前面的角色占了、超过个数上限、写得不对。引擎和界面用同一个判断。
pub fn check_custom_roles(custom: &[AgentRole]) -> Vec<Option<String>> {
    let mut taken: HashSet<&str> = AgentRole::BUILTIN_IDS.into_iter().collect();
    let mut accepted = 0;
    custom
        .iter()
        .map(|role| {
            let problem = if taken.contains(role.id.as_str()) {
                Some(::djg_l10n::t!("标识「{id}」已经被别的角色占用。"; id: role.id))
            } else if accepted >= MAX_CUSTOM_ROLES {
                Some(::djg_l10n::t!("自己建的角色最多 {n} 个。"; n: MAX_CUSTOM_ROLES))
            } else {
                role.validate().err()
            };
            if problem.is_none() {
                taken.insert(role.id.as_str());
                accepted += 1;
            }
            problem
        })
        .collect()
}

impl Harness {
    /// 内置角色加上用户自己建的；写得不对、标识撞了的自建角色不在 `roles` 里，原因记在 `problems`。
    pub fn role_catalog(&self) -> RoleCatalog {
        let mut roles = AgentRole::builtins();
        // 只取一次：判断和收录必须看的是同一份（配置文件随时可能被改）
        let custom = self.role_directory().custom_roles();
        let checks = check_custom_roles(&custom);
        let mut problems = Vec::new();
        for (mut role, problem) in custom.into_iter().zip(checks) {
            role.builtin = false;
            match problem {
                Some(reason) => problems.push(RoleProblem { id: role.id, reason }),
                None => roles.push(role),
            }
        }
        RoleCatalog { roles, problems }
    }

    pub fn roles(&self) -> Vec<AgentRole> {
        self.role_catalog().roles
    }

    pub fn role(&self, id: &str) -> Option<AgentRole> {
        self.roles().into_iter().find(|role| role.id == id)
    }

    /// 从 `meta` 这个会话派生的子任务，最深能到第几层：全局的层数上限，和它自己的角色限制取较小的。
    /// 每次现算，所以全局上限调小了马上生效。
    pub fn delegation_limit(&self, meta: &SessionMeta) -> u32 {
        let global = self.settings().subagent_max_depth;
        meta.role.as_ref().and_then(|role| role.max_child_depth).map_or(global, |cap| cap.min(global))
    }

    /// 从会话 `meta` 往上（含它自己）各层的用量额度里，剩得最少的那个。都没有额度就是 `None`。
    fn remaining_tokens(&self, meta: &SessionMeta) -> Option<u64> {
        let left = |meta: &SessionMeta| meta.token_budget.map(|budget| budget.saturating_sub(meta.reserved_tokens));
        let mut least = left(meta);
        let mut link = meta.parent.clone();
        while let Some(parent) = link {
            let Ok(session) = self.session(&parent.session_id) else { break };
            let parent_meta = session.meta();
            least = stricter(least, left(&parent_meta));
            link = parent_meta.parent;
        }
        least
    }

    /// 子任务模型解析：先看角色偏好，再看全局「子任务默认模型」，都没有就沿用父任务。
    /// 换了接收方时，只有用户开启了「允许子任务跨服务商使用模型」才会切换，否则沿用父任务并记一条提醒。
    fn role_model(&self, parent: &SessionMeta, role: &AgentRole) -> (Option<ModelRef>, Option<String>, Option<String>) {
        let settings = self.settings();
        let (want, from_role) = match role.model_preference.as_ref() {
            Some(m) => (m, true),
            None => match settings.subagent_model.as_ref() {
                Some(m) => (m, false),
                None => return (None, None, None),
            },
        };
        if parent.model.as_ref() == Some(want) {
            return (None, None, None);
        }
        let Some(recipient) = self.recipient_for(Some(want), None) else {
            let notice = if from_role {
                ::djg_l10n::t!(
                    "角色「{name}」偏好的模型 {model} 现在用不了（找不到这个模型服务），这次沿用父任务的模型。";
                    name: role.name, model: want.label()
                )
            } else {
                ::djg_l10n::t!(
                    "子任务默认模型 {model} 现在用不了（找不到这个模型服务），这次沿用父任务的模型。";
                    model: want.label()
                )
            };
            return (None, None, Some(notice));
        };
        let current = parent.model_recipient.clone().or_else(|| {
            parent
                .model
                .as_ref()
                .or(settings.default_model.as_ref())
                .and_then(|model| self.recipient_for(Some(model), None))
        });
        let same_recipient = current.as_deref() == Some(recipient.as_str());
        if !same_recipient && !settings.subagent_allow_cross_provider {
            let notice = if from_role {
                ::djg_l10n::t!(
                    "角色「{name}」偏好的模型 {model} 属于另一个模型服务，对话内容会发给不同的接收方。没有经过你的确认，这次沿用父任务的模型（可在「设置 → 智能体」里开启跨服务商使用）。";
                    name: role.name, model: want.label()
                )
            } else {
                ::djg_l10n::t!(
                    "子任务默认模型 {model} 属于另一个模型服务，对话内容会发给不同的接收方。没有经过你的确认，这次沿用父任务的模型（可在「设置 → 智能体」里开启跨服务商使用）。";
                    model: want.label()
                )
            };
            return (None, None, Some(notice));
        }
        // 同一个接收方时沿用父任务的值（未发送过请求的会话保持 None），跨服务商时记录新的接收方。
        let child_recipient = (!same_recipient).then_some(recipient);
        (Some(want.clone()), child_recipient, None)
    }

    /// 为从 `parent` 派生的子任务选定角色 `id`，算出它怎么建。找不到角色、层数或额度用完了就直接拒绝：
    /// 不会悄悄换成通用角色。有效的限制取各方较严的：工具取父任务与角色的交集，只读一旦有就一路继承，
    /// 层数和用量取全局、父任务、角色里最严的。
    pub fn launch_role(&self, parent: &SessionMeta, id: &str) -> Result<RoleLaunch, String> {
        let catalog = self.role_catalog();
        let Some(role) = catalog.roles.iter().find(|role| role.id == id) else {
            let ids: Vec<&str> = catalog.roles.iter().map(|role| role.id.as_str()).collect();
            return Err(::djg_l10n::t!(
                "没有叫「{id}」的子任务角色（可能已被删除）。可选：{ids}";
                id: id, ids: ids.join(", ")
            ));
        };
        let limit = self.delegation_limit(parent);
        if parent.depth() >= limit {
            return Err(::djg_l10n::t!("子任务已经到层数上限（{n} 层），不能再派生。"; n: limit));
        }
        let remaining = self.remaining_tokens(parent);
        if remaining == Some(0) {
            return Err(::djg_l10n::t!("这次任务的预计用量额度已经用完，不再派生子任务。").into());
        }

        let child_depth = parent.depth() + 1;
        let inherited = parent.role.as_ref();
        let read_only = role.read_only || parent.read_only();
        let tools = intersect(inherited.and_then(|pin| pin.tools.as_ref()), role.tools.as_ref());
        let max_child_depth =
            stricter(inherited.and_then(|pin| pin.max_child_depth), role.max_depth.map(|levels| child_depth + levels));
        let token_budget = match (role.budget, remaining) {
            (Some(own), Some(left)) => Some(own.min(left)),
            (Some(own), None) => Some(own),
            (None, _) => None,
        };
        let (model, model_recipient, notice) = self.role_model(parent, role);
        let mut notices: Vec<String> = notice.into_iter().collect();
        if tools.as_ref().is_some_and(Vec::is_empty) {
            notices.push(::djg_l10n::t!(
                "角色「{name}」限定的工具和父任务能用的工具没有交集，这个子任务没有任何工具可用。"; name: role.name
            ));
        }
        let (mode, sandbox) = if read_only {
            (PermissionMode::Plan, SandboxMode::ReadOnly)
        } else {
            (parent.permission_mode, parent.sandbox_mode)
        };
        Ok(RoleLaunch {
            pin: RolePin {
                id: role.id.clone(),
                name: role.name.clone(),
                revision: role.revision,
                instructions: role.instructions.clone(),
                read_only,
                tools,
                max_steps: role.max_steps,
                max_child_depth,
            },
            mode,
            sandbox,
            model,
            model_recipient,
            token_budget,
            notices,
        })
    }
}

#[derive(Clone, Debug)]
pub struct SubagentRequest {
    pub description: String,
    pub prompt: String,
    /// 角色标识（内置的或自己建的）。
    pub role: String,
}

#[derive(Clone, Debug)]
pub struct SubagentOutcome {
    pub session_id: String,
    pub text: String,
    pub is_error: bool,
}

/// 子 Agent 的执行后端。v0.1 只有进程内实现；以后可以接 ACP 驱动 Claude Code/Codex。
#[async_trait]
pub trait SubagentBackend: Send + Sync {
    fn id(&self) -> &str;

    /// `on_start` 在子会话创建后立即调用，便于 UI 马上挂上进度视图。
    async fn run(
        &self,
        cx: &ToolContext,
        req: SubagentRequest,
        on_start: Box<dyn FnOnce(String) + Send>,
    ) -> SubagentOutcome;
}

pub struct InProcessSubagents;

#[async_trait]
impl SubagentBackend for InProcessSubagents {
    fn id(&self) -> &str {
        "in-process"
    }

    async fn run(
        &self,
        cx: &ToolContext,
        req: SubagentRequest,
        on_start: Box<dyn FnOnce(String) + Send>,
    ) -> SubagentOutcome {
        let h = &cx.harness;
        let parent = cx.session.meta();
        let failed = |text: String| SubagentOutcome { session_id: String::new(), text, is_error: true };
        let launch = match h.launch_role(&parent, &req.role) {
            Ok(launch) => launch,
            Err(e) => return failed(e),
        };
        let slot = match h.try_acquire_subagent() {
            Ok(slot) => slot,
            Err(e) => return failed(e),
        };
        let child = match h.create_role_session(&parent, &cx.call_id, req.description.clone(), &launch) {
            Ok(c) => c,
            Err(e) => return failed(::djg_l10n::t!("创建子会话失败：{e}"; e: e)),
        };
        on_start(child.id.clone());

        let agent = h.agent(&child);
        struct SubagentRunGuard {
            agent: Option<crate::Agent>,
            slot: Option<crate::harness::SubagentSlot>,
            rt: tokio::runtime::Handle,
        }
        impl Drop for SubagentRunGuard {
            fn drop(&mut self) {
                if let Some(agent) = self.agent.take() {
                    agent.interrupt();
                    if let Some(slot) = self.slot.take() {
                        // 子 Agent 尚未完全退出前保留并发名额，避免被提前 drop 后突破并发上限。
                        self.rt.spawn(async move {
                            let _slot = slot;
                            agent.wait_idle().await;
                        });
                    }
                }
            }
        }
        let mut run_guard = SubagentRunGuard { agent: Some(agent.clone()), slot: Some(slot), rt: h.runtime().clone() };
        agent.send(Inbound::User(vec![Part::text(req.prompt)]));
        let idle = agent.wait_idle();
        tokio::pin!(idle);
        if cx.cancel.is_cancelled() {
            agent.interrupt();
            (&mut idle).await;
        } else {
            tokio::select! {
                biased;
                _ = cx.cancel.cancelled() => {
                    agent.interrupt();
                    (&mut idle).await;
                }
                _ = &mut idle => {}
            }
        }
        run_guard.agent = None;
        drop(run_guard);

        let (status, reason) = child.run_outcome();
        let is_error = status != crate::schedule::RunStatus::Done || child.save_error().is_some();
        let last = child.with_events(|events| {
            events
                .iter()
                .rev()
                .find_map(|e| match &e.kind {
                    EventKind::AssistantMessage { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .unwrap_or_default()
                .to_owned()
        });
        let text = if is_error {
            let reason = child.save_error().unwrap_or(reason);
            if last.is_empty() { reason } else { format!("{reason}\n\n{last}") }
        } else {
            last
        };
        SubagentOutcome { session_id: child.id.clone(), text, is_error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(id: &str) -> AgentRole {
        AgentRole { id: id.into(), name: "Role".into(), ..Default::default() }
    }

    #[test]
    fn 内置角色_标识固定_三个只读一个通用一个独立验证() {
        let ids: Vec<String> = AgentRole::builtins().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, [GENERAL_ROLE, EXPLORE_ROLE, REVIEW_ROLE, TEST_ANALYSIS_ROLE, VERIFIER_ROLE]);
        let read_only: Vec<bool> = AgentRole::builtins().into_iter().map(|r| r.read_only).collect();
        assert_eq!(read_only, [false, true, true, true, false]);
        assert!(AgentRole::builtins().iter().all(|r| r.builtin && r.validate().is_ok() && r.revision == 1));
        assert!(AgentRole::builtin(REVIEW_ROLE).unwrap().instructions.contains("Do not modify anything"));
        let verifier = AgentRole::builtin(VERIFIER_ROLE).unwrap();
        let verifier_tools = verifier.tools.as_ref().expect("verifier restricts tools");
        assert!(verifier_tools.iter().any(|t| t == "bash"));
        assert!(!verifier_tools.iter().any(|t| matches!(t.as_str(), "write" | "edit")));
        assert!(AgentRole::builtin("custom").is_none());
    }

    #[test]
    fn 角色写得对不对() {
        assert!(role("reviewer-2").validate().is_ok());
        for bad in ["", "Review", "2fast", "has space", "中文", &"a".repeat(MAX_ROLE_ID_CHARS + 1)] {
            assert!(role(bad).validate().is_err(), "{bad:?} must be rejected");
        }
        let with = |f: fn(&mut AgentRole)| {
            let mut r = role("ok");
            f(&mut r);
            r.validate()
        };
        assert!(with(|r| r.name = "  ".into()).is_err());
        assert!(with(|r| r.name = "a\nb".into()).is_err());
        assert!(with(|r| r.description = "x".repeat(MAX_ROLE_DESCRIPTION_CHARS + 1)).is_err());
        assert!(with(|r| r.description = "line one\nline two".into()).is_err());
        assert!(with(|r| r.instructions = "x".repeat(MAX_ROLE_INSTRUCTION_CHARS + 1)).is_err());
        assert!(with(|r| r.instructions = "x".repeat(MAX_ROLE_INSTRUCTION_CHARS)).is_ok());
        assert!(with(|r| r.tools = Some(vec!["read".into(), "Bash".into()])).is_err());
        assert!(with(|r| r.tools = Some(vec![String::new()])).is_err());
        assert!(with(|r| r.tools = Some(Vec::new())).is_ok(), "no tools at all is a legal (if odd) choice");
        assert!(with(|r| r.max_steps = Some(0)).is_err());
        assert!(with(|r| r.max_steps = Some(MAX_ROLE_STEPS + 1)).is_err());
        assert!(with(|r| r.max_steps = Some(MAX_ROLE_STEPS)).is_ok());
        assert!(with(|r| r.budget = Some(MIN_ROLE_BUDGET - 1)).is_err());
        assert!(with(|r| r.budget = Some(MIN_ROLE_BUDGET)).is_ok());
        assert!(with(|r| r.max_depth = Some(MAX_ROLE_DEPTH + 1)).is_err());
        assert!(with(|r| r.max_depth = Some(0)).is_ok());
        assert!(with(|r| r.revision = 0).is_err());
    }

    #[test]
    fn 逐个看自建角色能不能生效() {
        let ok = |checks: &[Option<String>]| checks.iter().map(Option::is_none).collect::<Vec<_>>();
        let list = vec![role("a"), role("general"), role("a"), role("Bad"), role("b")];
        assert_eq!(ok(&check_custom_roles(&list)), [true, false, false, false, true]);
        assert!(check_custom_roles(&[]).is_empty());
        for id in AgentRole::BUILTIN_IDS {
            assert!(check_custom_roles(&[role(id)])[0].is_some(), "{id} is taken by a built-in role");
        }
        // 超过个数上限的不生效；写得不对的不占名额
        let many: Vec<AgentRole> = (0..MAX_CUSTOM_ROLES + 2).map(|i| role(&format!("r{i}"))).collect();
        let checks = check_custom_roles(&many);
        assert!(checks[..MAX_CUSTOM_ROLES].iter().all(Option::is_none));
        assert!(checks[MAX_CUSTOM_ROLES..].iter().all(Option::is_some));
        let mut with_bad = vec![role("Bad")];
        with_bad.extend(many.into_iter().take(MAX_CUSTOM_ROLES));
        let checks = check_custom_roles(&with_bad);
        assert!(checks[0].is_some() && checks[1..].iter().all(Option::is_none), "a broken entry takes no slot");
        assert!(checks.iter().flatten().all(|reason| !reason.is_empty()));
    }

    #[test]
    fn 只有内容变了才算新版本() {
        let a = role("a");
        let mut b = a.clone();
        b.revision = 7;
        b.builtin = true;
        assert!(a.same_content(&b), "revision and the builtin flag are not content");
        b.instructions = "different".into();
        assert!(!a.same_content(&b));
        let mut c = a.clone();
        c.read_only = true;
        assert!(!a.same_content(&c));
        let mut d = a.clone();
        d.tools = Some(vec![]);
        assert!(!a.same_content(&d), "no restriction and an empty list are different things");
        let (mut e, mut f) = (a.clone(), a.clone());
        e.tools = Some(vec!["read".into(), "grep".into()]);
        f.tools = Some(vec!["grep".into(), "read".into()]);
        assert!(e.same_content(&f), "the order of the tool list is not content");
        f.tools = Some(vec!["grep".into()]);
        assert!(!e.same_content(&f));
    }

    #[test]
    fn 取交集和取较严的() {
        let (a, b) = (vec!["read".to_string(), "grep".to_string()], vec!["grep".to_string(), "bash".to_string()]);
        assert_eq!(intersect(None, None), None);
        assert_eq!(intersect(Some(&a), None), Some(a.clone()));
        assert_eq!(intersect(None, Some(&b)), Some(b.clone()));
        assert_eq!(intersect(Some(&a), Some(&b)), Some(vec!["grep".to_string()]));
        assert_eq!(intersect(Some(&a), Some(&Vec::new())), Some(Vec::new()), "an empty list leaves nothing");
        assert_eq!(stricter(Some(3), Some(5)), Some(3));
        assert_eq!(stricter(Some(9), None), Some(9));
        assert_eq!(stricter::<u32>(None, None), None);
    }

    #[test]
    fn 角色配置的写法_落盘字段固定() {
        let mut r = role("reviewer");
        r.tools = Some(vec!["read".into()]);
        r.model_preference = Some(ModelRef::new("p", "m"));
        r.max_steps = Some(30);
        r.budget = Some(50_000);
        r.max_depth = Some(1);
        r.builtin = true;
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["id"], "reviewer");
        assert_eq!(json["revision"], 1);
        assert_eq!(json["tools"], serde_json::json!(["read"]));
        assert_eq!(json["model_preference"], serde_json::json!({"provider": "p", "model": "m"}));
        assert_eq!(
            (json["max_steps"].as_u64(), json["budget"].as_u64(), json["max_depth"].as_u64()),
            (Some(30), Some(50_000), Some(1))
        );
        assert!(json.get("builtin").is_none(), "the builtin flag never reaches the disk");
        // 只有标识和名字的最小写法也读得进来，其余取默认
        let minimal: AgentRole = serde_json::from_value(serde_json::json!({"id": "x", "name": "X"})).unwrap();
        assert_eq!((minimal.revision, minimal.read_only, minimal.tools.is_none()), (1, false, true));
        // 没设的限制不写出来（TOML 写不出 None）
        let bare = serde_json::to_value(role("bare")).unwrap();
        for key in ["tools", "model_preference", "max_steps", "budget", "max_depth"] {
            assert!(bare.get(key).is_none(), "{key} stays out of the file when unset");
        }
    }

    #[test]
    fn 旧会话没有角色快照也读得出来_探索子任务仍然只读() {
        let meta: SessionMeta = serde_json::from_value(serde_json::json!({
            "id": "s", "title": "t", "workspace": "/w",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "profile": "explore"
        }))
        .unwrap();
        assert!(meta.role.is_none());
        assert!(meta.read_only(), "an old explore child has no pin, but stays read-only");
        let general: SessionMeta = serde_json::from_value(serde_json::json!({
            "id": "s", "title": "t", "workspace": "/w",
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "profile": "general"
        }))
        .unwrap();
        assert!(!general.read_only());
    }
}
