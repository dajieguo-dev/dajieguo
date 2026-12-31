//! 与 Agent 编排相关的工具：subagent、job_output、job_kill、exit_plan_mode。

use std::time::Duration;

use async_trait::async_trait;
use djg_core::interaction::{QuestionItem, QuestionOption, QuestionRequest};
use djg_core::job::{JobKind, JobStatus};
use djg_core::subagent::{GENERAL_ROLE, SubagentRequest};
use djg_core::{PermissionMode, Tool, ToolContext, ToolDisplay, ToolIntent, ToolKind, ToolOutput, new_id};
use serde_json::{Value, json};

use super::{opt_bool, opt_str, opt_u64, req_str};

// ---------------------------------------------------------------- subagent

pub struct SubagentTool;

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> String {
        "Launch a sub-agent to handle a self-contained task in its own context and return only its final report. \
Use it to explore a large codebase, research a question, review code, or do an independent piece of work without \
filling your own context. Launch several sub-agents in the same message to run them in parallel.\n\
\n\
`kind` picks the sub-agent's role (default `general`): `general` can also edit files and run commands with the same \
permissions as you; `explore` is read-only (search, read, run read-only commands) and best for investigation. The \
system prompt lists every role that is available. A role can only narrow what the sub-agent may do, never widen it, \
and asking for a role that does not exist is an error.\n\
\n\
The sub-agent knows nothing about this conversation: write a complete, specific prompt (goal, relevant paths, what to \
report back). Its report is returned to you and is not shown to the user, so summarize what matters. With \
`run_in_background: true` the call returns immediately and you are notified when the sub-agent finishes."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "description": { "type": "string", "description": "A short (3-6 words) title for the task." },
                "prompt": { "type": "string", "description": "The full, self-contained task for the sub-agent." },
                "kind": { "type": "string", "description": "Role of the sub-agent: one of the role ids listed in the system prompt (default general)." },
                "run_in_background": { "type": "boolean", "description": "Return immediately and get notified on completion." }
            },
            "required": ["description", "prompt"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Agent
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let desc = opt_str(args, "description").unwrap_or(::djg_l10n::t!("子任务"));
        ToolIntent::new(::djg_l10n::t!("子任务：{desc}"; desc: desc))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let description = match req_str(&args, "description") {
            Ok(d) => d.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let prompt = match req_str(&args, "prompt") {
            Ok(p) if !p.trim().is_empty() => p.to_string(),
            Ok(_) => return ToolOutput::err(::djg_l10n::t!("prompt 不能为空")),
            Err(e) => return ToolOutput::err(e),
        };
        let role = opt_str(&args, "kind").map_or_else(|| GENERAL_ROLE.to_string(), |k| k.trim().to_ascii_lowercase());
        // 先确认角色在、层数和额度都允许：错了立刻告诉模型（后台任务也一样），不会悄悄换成通用角色
        if let Err(e) = cx.harness.launch_role(&cx.session.meta(), &role) {
            return ToolOutput::err(e);
        }
        let req = SubagentRequest { description: description.clone(), prompt, role };
        let backend = cx.harness.subagent_backend().clone();

        // 无人值守任务的完成与预算结算必须等待整棵子任务树。
        if opt_bool(&args, "run_in_background").unwrap_or(false) && !cx.unattended() {
            let mut bg = cx.clone();
            let label = ::djg_l10n::t!("子任务：{description}"; description: description);
            let job_id = cx.harness.jobs().spawn(
                &cx.session.id,
                cx.root_run_id,
                &cx.cancel,
                label,
                JobKind::Subagent,
                move |h| async move {
                    bg.cancel = h.cancel.clone();
                    let outcome = backend.run(&bg, req, Box::new(|_| {})).await;
                    h.append(&outcome.text);
                    if outcome.is_error {
                        JobStatus::Failed(outcome.text.lines().next().unwrap_or(::djg_l10n::t!("失败")).to_string())
                    } else {
                        JobStatus::Completed { exit_code: Some(0) }
                    }
                },
            );
            let job_id = match job_id {
                Ok(id) => id,
                Err(e) => return ToolOutput::err(e),
            };
            return ToolOutput::ok(
                ::djg_l10n::t!("子任务「{description}」已在后台启动（{job_id}）。它完成后你会收到通知；也可以用 job_output 查看进度。"; description: description, job_id: job_id))
            .display(ToolDisplay::Job { job_id });
        }

        let progress_cx = cx.clone();
        let title = description.clone();
        let on_start: Box<dyn FnOnce(String) + Send> = Box::new(move |child_id| {
            progress_cx.set_display(ToolDisplay::Subagent { session_id: child_id, title });
        });
        let outcome = backend.run(&cx, req, on_start).await;
        let out = if outcome.is_error { ToolOutput::err(outcome.text) } else { ToolOutput::ok(outcome.text) };
        if outcome.session_id.is_empty() {
            out
        } else {
            out.display(ToolDisplay::Subagent { session_id: outcome.session_id, title: description })
        }
    }
}

// ---------------------------------------------------------------- job_output / job_kill

pub struct JobOutputTool;

#[async_trait]
impl Tool for JobOutputTool {
    fn name(&self) -> &str {
        "job_output"
    }

    fn description(&self) -> String {
        "Read the new output of a background job (a background command or sub-agent) and report its status. Each call \
returns only output produced since the previous call. Use `wait_ms` to wait (up to 60 seconds) for new output or job \
completion before reading."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "The job id, e.g. job_1a2b3c4d." },
                "wait_ms": { "type": "integer", "description": "Wait up to this many milliseconds for new output or job completion (default 0, max 60000)." }
            },
            "required": ["job_id"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }

    fn concurrency_safe(&self) -> bool {
        // 读取共享增量游标 read_upto：并发读同一个任务会互相切走一半输出，必须串行。
        false
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("查看任务 {}", opt_str(args, "job_id").unwrap_or("")))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let id = match req_str(&args, "job_id") {
            Ok(i) => i.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let jobs = cx.harness.jobs();
        match jobs.info(&id) {
            Some(info) if info.session_id == cx.session.id => {}
            _ => return ToolOutput::err(::djg_l10n::t!("找不到任务「{id}」"; id: id)),
        }
        let wait = opt_u64(&args, "wait_ms").unwrap_or(0).min(60_000);
        if wait > 0 {
            tokio::select! {
                _ = jobs.wait_new_output(&id, Duration::from_millis(wait)) => {}
                _ = cx.cancel.cancelled() => return ToolOutput::err(::djg_l10n::t!("[已中断] 等待被取消")),
            }
        }
        match jobs.read_output(&id) {
            Some((text, info)) => {
                let body = if text.trim().is_empty() { ::djg_l10n::t!("(没有新输出)").to_string() } else { text };
                ToolOutput::ok(format!("[{} · {} · {}]\n{body}", info.id, info.label, info.status.label()))
                    .display(ToolDisplay::Job { job_id: info.id })
            }
            None => ToolOutput::err(::djg_l10n::t!("找不到任务「{id}」"; id: id)),
        }
    }
}

pub struct JobKillTool;

#[async_trait]
impl Tool for JobKillTool {
    fn name(&self) -> &str {
        "job_kill"
    }

    fn description(&self) -> String {
        "Stop a running background job (command or sub-agent).".to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "The job id, e.g. job_1a2b3c4d." }
            },
            "required": ["job_id"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("终止任务 {}", opt_str(args, "job_id").unwrap_or("")))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let id = match req_str(&args, "job_id") {
            Ok(i) => i.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let jobs = cx.harness.jobs();
        match jobs.info(&id) {
            Some(info) if info.session_id == cx.session.id => {
                if !info.status.is_running() {
                    return ToolOutput::ok(::djg_l10n::t!("任务 {id} 已经结束（{}）。", info.status.label(); id: id));
                }
            }
            _ => return ToolOutput::err(::djg_l10n::t!("找不到任务「{id}」"; id: id)),
        }
        jobs.kill(&id);
        let info = jobs.wait(&id, Duration::from_secs(5)).await;
        let state = info.map(|i| i.status.label()).unwrap_or_default();
        ToolOutput::ok(::djg_l10n::t!("已请求终止任务 {id}（当前状态：{state}）。"; id: id, state: state))
    }
}

// ---------------------------------------------------------------- exit_plan_mode

pub struct ExitPlanModeTool;

// 选项的名字用当前语言显示；用户选了哪个，也按当前语言的名字来对。
fn approve_auto_edit() -> &'static str {
    ::djg_l10n::t!("批准并自动应用编辑")
}

fn approve_full_auto() -> &'static str {
    ::djg_l10n::t!("批准并全自动执行")
}

fn approve_ask() -> &'static str {
    ::djg_l10n::t!("批准并逐步确认")
}

fn keep_planning() -> &'static str {
    ::djg_l10n::t!("继续完善计划")
}

#[async_trait]
impl Tool for ExitPlanModeTool {
    fn name(&self) -> &str {
        "exit_plan_mode"
    }

    fn description(&self) -> String {
        "Use this only in plan mode, once you have finished researching and have a concrete implementation plan. \
Pass the complete plan in Markdown (what you will change, which files, in what order, how to verify). The user \
reviews it and either approves (which leaves plan mode so you can start implementing) or asks you to refine it. \
Do not use it for research tasks that do not involve implementing anything."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "plan": { "type": "string", "description": "The implementation plan, in Markdown." }
            },
            "required": ["plan"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Think
    }

    fn plan_mode_only(&self) -> bool {
        true
    }

    fn intent(&self, _args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("提交计划，等待批准"))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let plan = match req_str(&args, "plan") {
            Ok(p) if !p.trim().is_empty() => p.to_string(),
            Ok(_) => return ToolOutput::err(::djg_l10n::t!("plan 不能为空")),
            Err(e) => return ToolOutput::err(e),
        };
        let opt =
            |label: &str, desc: &str| QuestionOption { label: label.to_string(), description: Some(desc.to_string()) };
        let exec_hint = cx
            .harness
            .settings()
            .plan
            .auto_switch
            .then(|| cx.harness.resolve_executor_target(&cx.session.meta()))
            .flatten()
            .map(|(m, _)| m.label());
        let question_text = match &exec_hint {
            Some(model) => ::djg_l10n::t!(
                "是否批准这个计划并切换至执行模型 {model} 开始实施？";
                model: model
            ),
            None => ::djg_l10n::t!("是否批准这个计划并开始实施？").to_string(),
        };
        let req = QuestionRequest {
            id: new_id(),
            session_id: cx.session.id.clone(),
            root_session_id: cx.session.meta().root_id(),
            call_id: cx.call_id.clone(),
            items: vec![QuestionItem {
                question: question_text,
                header: Some(::djg_l10n::t!("计划").to_string()),
                options: vec![
                    opt(approve_auto_edit(), ::djg_l10n::t!("退出规划模式，文件编辑自动应用，命令仍按权限规则询问")),
                    opt(approve_full_auto(), ::djg_l10n::t!("退出规划模式，编辑和命令都自动执行，不再询问")),
                    opt(approve_ask(), ::djg_l10n::t!("退出规划模式，每次编辑与命令都先征求你的同意")),
                    opt(keep_planning(), ::djg_l10n::t!("留在规划模式，你可以在输入框写下修改意见")),
                ],
                multi_select: false,
            }],
            preview: Some(plan),
        };
        let still_planning = || cx.permission_mode() == PermissionMode::Plan;
        let answers = cx.harness.interactions().ask_if_for_run(req, &cx.cancel, still_planning, cx.root_run_id).await;
        if !still_planning() {
            return ToolOutput::ok("Plan mode is off. Continue under the current permissions.");
        }
        let Some(answers) = answers else {
            if cx.cancel.is_cancelled() {
                return ToolOutput::err(::djg_l10n::t!("[已中断] 用户中断了任务。"));
            }
            return ToolOutput::err(::djg_l10n::t!("用户没有批准计划，仍处于规划模式。请继续完善计划或向用户提问。"));
        };
        let choice = answers.first().and_then(|a| a.first()).cloned().unwrap_or_default();
        let target = if choice == approve_auto_edit() {
            Some(PermissionMode::AutoEdit)
        } else if choice == approve_full_auto() {
            Some(PermissionMode::Auto)
        } else if choice == approve_ask() {
            Some(PermissionMode::Ask)
        } else {
            None
        };
        match target {
            Some(mode) => {
                let model_before = cx.session.meta().model.map(|m| m.label());
                let warning = match cx.harness.switch_permission_mode(&cx.session.id, mode) {
                    Ok(w) => w,
                    Err(e) => return ToolOutput::err(::djg_l10n::t!("切换模式失败：{e}"; e: e)),
                };
                let model_after = cx.session.meta().model.map(|m| m.label());
                let handoff = if model_after != model_before
                    && let Some(after) = &model_after
                {
                    format!(" Execution is now handed off to model {after}; follow the approved plan strictly.")
                } else {
                    String::new()
                };
                if let Some(w) = warning {
                    ToolOutput::ok(format!(
                        "The user approved the plan and plan mode is now off. Note: {w}\n\
Start implementing it; use the todo list to track progress."
                    ))
                } else {
                    ToolOutput::ok(format!(
                        "The user approved the plan and plan mode is now off.{handoff} Start implementing it; \
use the todo list to track progress."
                    ))
                }
            }
            None if choice == keep_planning() || choice.is_empty() => ToolOutput::ok(
                "The user wants the plan refined and you remain in plan mode. Ask what they want changed \
or continue researching, then call exit_plan_mode again with an improved plan.",
            ),
            None => ToolOutput::ok(format!(
                "The user did not approve yet and left this feedback on the plan:\n{choice}\n\
You remain in plan mode. Revise the plan accordingly and call exit_plan_mode again."
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::Harness;
    use djg_core::schedule::{RunStatus, Schedule, Task};

    #[tokio::test]
    async fn 无人值守的后台子任务等待结束且失败不会被吞掉() {
        let h = Harness::builder(tokio::runtime::Handle::current()).build();
        let task = Task::new("test", "test", Schedule::Every { minutes: 60 }, 0);
        let s = h.new_scheduled_session(std::env::temp_dir(), &task, "test".into()).unwrap();
        let cx = ToolContext {
            harness: h.clone(),
            session: s.clone(),
            call_id: "test".into(),
            cancel: Default::default(),
            workspace: s.workspace(),
            observer: Default::default(),
            depth: 0,
            root_run_id: None,
        };
        let out =
            SubagentTool.execute(json!({"description":"test","prompt":"test","run_in_background":true}), cx).await;
        let Some(ToolDisplay::Subagent { session_id, .. }) = out.display else { panic!("expected foreground child") };
        assert!(h.jobs_of(&s.id).is_empty());
        assert!(!h.agent_status(&session_id).is_busy());
        assert!(out.is_error);
        assert_eq!(h.session(&session_id).unwrap().run_outcome().0, RunStatus::Failed);
    }
}
