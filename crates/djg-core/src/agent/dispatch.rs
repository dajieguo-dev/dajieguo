//! 受控调度。工作流只决定何时准备、派发和排空，不能提权或越过独占屏障。
use super::*;
use futures::future::BoxFuture;
use std::collections::BTreeMap;
use tokio::task::JoinSet;

struct Completed {
    call: ToolCall,
    out: ToolOutput,
    post: Option<(PendingToolCall, ToolContext)>,
    started: Instant,
}

type Body = BoxFuture<'static, Completed>;

fn rejected(call: ToolCall, out: ToolOutput, started: Instant) -> Body {
    Box::pin(std::future::ready(Completed { call, out, post: None, started }))
}

fn note_restriction(
    session: &Session,
    run_id: Option<uuid::Uuid>,
    call: &ToolCall,
    kind: crate::LimitationKind,
    message: &str,
) {
    crate::restriction::record_restriction(
        &session.id,
        run_id,
        crate::restriction::RestrictionDetail {
            tool: call.name.clone(),
            call_id: Some(call.id.clone()),
            kind,
            message: message.to_owned(),
            run_id,
        },
    );
}

fn gui_tool(call: &ToolCall, ts: &TurnState) -> bool {
    ts.definition(&call.name).is_some_and(|definition| {
        definition
            .capabilities
            .effects
            .iter()
            .any(|effect| matches!(effect, crate::ToolEffect::Browser | crate::ToolEffect::Computer))
    })
}

fn gui_paused() -> ToolOutput {
    ToolOutput::err(::djg_l10n::t!("上一个界面操作未完成，已跳过这一步。请先核对结果，再重新决定剩余操作。"))
}

impl Agent {
    pub(super) async fn execute_calls(&self, calls: Vec<ToolCall>, cancel: &CancellationToken, ts: &mut TurnState) {
        let settings = self.0.harness.settings_for(&self.0.session.meta());
        // 本回合开始时已经锁定并发上限，运行中修改配置只影响下一回合。
        let limit = ts.max_parallel_tools.max(1);
        let strategy = settings.tool_dispatch_strategy;
        let mut jobs = JoinSet::new();
        let mut ready: BTreeMap<usize, (Completed, Instant)> = BTreeMap::new();
        let (mut next, mut commit) = (0, 0);
        let mut stopping = false;
        let mut gui_failed = false;
        while commit < calls.len() {
            while let Some((done, executed_at)) = ready.remove(&commit) {
                let wait_commit_ms = executed_at.elapsed().as_millis() as u64;
                let total_ms = done.started.elapsed().as_millis() as u64;
                let call_id = done.call.id.clone();
                let tool_name = done.call.name.clone();
                let failed = done.out.is_error;
                self.commit_call(done, cancel).await;
                self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolCommitted {
                    run_id: self.run_id(),
                    call_id,
                    tool: tool_name,
                    wait_commit_ms,
                    total_ms,
                    failed,
                }));
                commit += 1;
            }
            if commit == calls.len() {
                return;
            }
            if next < calls.len() && !stopping && jobs.len() < limit {
                // 暂停先让已开始的工作结算，再等待恢复。
                if jobs.is_empty() {
                    stopping = !self.before_dispatch(cancel).await;
                } else if cancel.is_cancelled() {
                    stopping = true;
                }
            }
            let signal = if next == calls.len()
                || stopping
                || (!jobs.is_empty() && *self.0.run_control.borrow() != RunControl::Running)
            {
                if jobs.is_empty() {
                    self.interrupt_remaining(&calls[next..]);
                    return;
                }
                Signal::Flush
            } else if gui_tool(&calls[next], ts)
                || !ts.definition(&calls[next].name).is_some_and(|d| d.capabilities.parallel)
            {
                if jobs.is_empty() { Signal::Exclusive } else { Signal::Barrier }
            } else if jobs.len() >= limit {
                Signal::Saturated
            } else if jobs.is_empty() {
                Signal::ParallelIdle
            } else {
                Signal::ParallelBusy
            };
            let command = match ts.drive(signal) {
                Command::Inherit => strategy.command_for(signal),
                other => other,
            };
            match command {
                Command::Inherit if next == 0 => {
                    self.execute_legacy(calls, cancel, ts).await;
                    return;
                }
                Command::Serial if jobs.is_empty() => {
                    let call = calls[next].clone();
                    let gui = gui_tool(&call, ts);
                    if gui && gui_failed {
                        self.record_result(&call, gui_paused(), Instant::now(), cancel).await;
                    } else {
                        let failed = self.run_tool_call(call, cancel, ts).await;
                        gui_failed |= gui && failed;
                    }
                    commit += 1;
                    next += 1;
                }
                Command::Spawn | Command::Prepare if matches!(signal, Signal::ParallelIdle | Signal::ParallelBusy) => {
                    let index = next;
                    let call = calls[index].clone();
                    let definition = ts.definition(&call.name).cloned();
                    self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolDispatched {
                        run_id: self.run_id(),
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        batch_index: index,
                    }));
                    if command == Command::Prepare {
                        // 先按模型顺序完成审批。已派发的工具在等待审批期间仍能运行。
                        let body = self.prepare_call(call, cancel, definition).await;
                        jobs.spawn(async move { (index, body.await, Instant::now()) });
                    } else {
                        let agent = self.clone();
                        let token = cancel.clone();
                        jobs.spawn(async move {
                            let done = agent.prepare_call(call, &token, definition).await.await;
                            (index, done, Instant::now())
                        });
                    }
                    next += 1;
                }
                _ if !jobs.is_empty() => {
                    if matches!(signal, Signal::Barrier) && next < calls.len() {
                        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolWaiting {
                            run_id: self.run_id(),
                            call_id: calls[next].id.clone(),
                            tool: calls[next].name.clone(),
                            reason: crate::diagnostics::ToolWaitReason::ExclusiveBarrier,
                        }));
                    } else if matches!(signal, Signal::Saturated) && next < calls.len() {
                        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolWaiting {
                            run_id: self.run_id(),
                            call_id: calls[next].id.clone(),
                            tool: calls[next].name.clone(),
                            reason: crate::diagnostics::ToolWaitReason::ConcurrencyLimit,
                        }));
                    }
                    while let Some(result) = jobs.join_next().await {
                        let (index, done, executed_at) = result.expect("tool worker failed");
                        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolExecuted {
                            run_id: self.run_id(),
                            call_id: done.call.id.clone(),
                            tool: done.call.name.clone(),
                            exec_ms: executed_at.duration_since(done.started).as_millis() as u64,
                            failed: done.out.is_error,
                        }));
                        if index > commit {
                            self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolWaiting {
                                run_id: self.run_id(),
                                call_id: done.call.id.clone(),
                                tool: done.call.name.clone(),
                                reason: crate::diagnostics::ToolWaitReason::OrderCommit {
                                    blocker_call_id: calls[commit].id.clone(),
                                },
                            }));
                        }
                        ready.insert(index, (done, executed_at));
                        if command == Command::WaitAny || (command == Command::WaitHead && index == commit) {
                            break;
                        }
                        // 屏障排空时可逐项提交，避免等待后序长任务才让用户看到结果。
                        while let Some((done, executed_at)) = ready.remove(&commit) {
                            let wait_commit_ms = executed_at.elapsed().as_millis() as u64;
                            let total_ms = done.started.elapsed().as_millis() as u64;
                            let call_id = done.call.id.clone();
                            let tool_name = done.call.name.clone();
                            let failed = done.out.is_error;
                            self.commit_call(done, cancel).await;
                            self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ToolCommitted {
                                run_id: self.run_id(),
                                call_id,
                                tool: tool_name,
                                wait_commit_ms,
                                total_ms,
                                failed,
                            }));
                            commit += 1;
                        }
                    }
                }
                _ => {
                    // 原生扩展给出无效动作时也不能越过边界。
                    self.interrupt_remaining(&calls[next..]);
                    return;
                }
            }
        }
    }

    async fn run_tool_call(&self, call: ToolCall, cancel: &CancellationToken, ts: &TurnState) -> bool {
        let definition = ts.definition(&call.name).cloned();
        let done = self.prepare_call(call, cancel, definition).await.await;
        self.commit_call(done, cancel).await
    }

    async fn commit_call(&self, mut done: Completed, cancel: &CancellationToken) -> bool {
        if let Some((pending, cx)) = done.post {
            for hook in self.0.harness.hooks() {
                if cancel.run_until_cancelled(hook.post_tool(&pending, &cx, &mut done.out)).await.is_none() {
                    done.out = ToolOutput::err(::djg_l10n::t!("任务已中断。"));
                    break;
                }
            }
        }
        let failed = self.record_result(&done.call, done.out, done.started, cancel).await;
        // 只有回执已落盘才关闭写前意图。写入已经发生而回执追加失败（只留在内存）时必须保留未关闭的意图，
        // 否则进程重启后恢复扫描会跳过这笔未确认的写入；待保存成功或下次恢复扫描再按回执关闭。
        if self.0.session.tool_receipt_state(&done.call.id, self.run_id()) == crate::session::ReceiptState::Saved {
            if let Err(e) =
                crate::recovery::close_write_intent(&self.0.session.artifact_dir(), &done.call.id, "completed")
            {
                log::warn!("关闭工具写前意图记录失败 {}: {e}", done.call.id);
            }
        } else {
            log::warn!("工具 {} 的回执尚未落盘，保留写前意图待恢复核对", done.call.id);
        }
        failed
    }
    pub(super) fn interrupt_remaining(&self, calls: &[ToolCall]) {
        let kinds = calls
            .iter()
            .map(|c| EventKind::ToolResult {
                call_id: c.id.clone(),
                name: c.name.clone(),
                content: ::djg_l10n::t!("[已中断：该工具调用没有执行]").to_string(),
                is_error: true,
                status: Some(RunStatus::Interrupted),
                display: None,
                duration_ms: 0,
                images: Vec::new(),
            })
            .collect();
        self.0.session.append_many_for_run(kinds, self.run_id());
    }
    async fn execute_legacy(&self, calls: Vec<ToolCall>, cancel: &CancellationToken, ts: &TurnState) {
        let max_par = ts.max_parallel_tools.max(1);
        let safe: Vec<bool> = calls
            .iter()
            .map(|c| !gui_tool(c, ts) && ts.definition(&c.name).is_some_and(|d| d.capabilities.parallel))
            .collect();
        let mut i = 0;
        let mut gui_failed = false;
        while i < calls.len() {
            if !self.before_dispatch(cancel).await {
                self.interrupt_remaining(&calls[i..]);
                return;
            }
            if safe[i] {
                let mut j = i + 1;
                while j < calls.len() && safe[j] && j - i < max_par {
                    j += 1;
                }
                let futs = calls[i..j].iter().cloned().map(|c| async move { self.run_tool_call(c, cancel, ts).await });
                futures::future::join_all(futs).await;
                i = j;
            } else {
                let call = calls[i].clone();
                let gui = gui_tool(&call, ts);
                if gui && gui_failed {
                    self.record_result(&call, gui_paused(), Instant::now(), cancel).await;
                } else {
                    let failed = self.run_tool_call(call, cancel, ts).await;
                    gui_failed |= gui && failed;
                }
                i += 1;
            }
        }
    }

    async fn prepare_call(
        &self,
        mut call: ToolCall,
        cancel: &CancellationToken,
        expected: Option<Arc<crate::ToolDescriptor>>,
    ) -> Body {
        let started = Instant::now();
        let mut recorded_call = call.clone();
        let concealed = crate::memory::omit_memory_argument(&mut recorded_call);
        let h = &self.0.harness;
        let session = &self.0.session;
        let meta = session.meta();

        let resolved = h.resolve_tool(&call.name, &meta);
        let Some(crate::tool::ResolvedTool { tool, descriptor }) = resolved else {
            let names: Vec<String> = h.visible_tools(&meta).iter().map(|t| t.name().to_string()).collect();
            session
                .append_async_for_run(
                    self.run_id(),
                    EventKind::ToolCall {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: recorded_call.arguments.clone(),
                        tool_kind: ToolKind::Other,
                        summary: call.name.clone(),
                    },
                )
                .await;
            let out = ToolOutput::err(::djg_l10n::t!(
                "工具「{}」不存在，或在当前模式下不可用。可用工具：{}",
                call.name,
                names.join(", ")
            ));
            note_restriction(session, self.run_id(), &call, crate::LimitationKind::InvalidArguments, &out.text);
            return rejected(call.clone(), out, started);
        };
        let kind = tool.kind();
        tool.redact_recorded_arguments(&mut recorded_call.arguments);

        if expected.as_ref().is_none_or(|d| d.identity != descriptor.identity) {
            session
                .append_async_for_run(
                    self.run_id(),
                    EventKind::ToolCall {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: recorded_call.arguments.clone(),
                        tool_kind: kind,
                        summary: call.name.clone(),
                    },
                )
                .await;
            let out = ToolOutput::err(::djg_l10n::t!("工具定义已变化，请重新发起调用。"));
            note_restriction(session, self.run_id(), &call, crate::LimitationKind::PermissionDenied, &out.text);
            return rejected(call, out, started);
        }
        if call.args_invalid() {
            session
                .append_async_for_run(
                    self.run_id(),
                    EventKind::ToolCall {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: recorded_call.arguments.clone(),
                        tool_kind: kind,
                        summary: call.name.clone(),
                    },
                )
                .await;
            let raw = recorded_call.arguments.as_str().unwrap_or_default();
            let preview: String = raw.chars().take(200).collect();
            let out = ToolOutput::err(
                ::djg_l10n::t!("工具参数不是合法的 JSON（输出可能被截断）：{preview}\n请重新生成完整且合法的 JSON 参数。"; preview: preview),
            );
            note_restriction(session, self.run_id(), &call, crate::LimitationKind::InvalidArguments, &out.text);
            return rejected(call, out, started);
        }

        // 项目上下文的排除规则：碰到被排除的路径就不执行，也不去读它的内容（连审批预览都不生成）
        if let Some(reason) = h.context_refusal(tool.as_ref(), &call.arguments, &meta.workspace) {
            session
                .append_async_for_run(
                    self.run_id(),
                    EventKind::ToolCall {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: recorded_call.arguments.clone(),
                        tool_kind: kind,
                        summary: call.name.clone(),
                    },
                )
                .await;
            note_restriction(session, self.run_id(), &call, crate::LimitationKind::PermissionDenied, &reason);
            return rejected(call, ToolOutput::err(reason), started);
        }

        let cx = ToolContext {
            harness: h.clone(),
            session: session.clone(),
            call_id: call.id.clone(),
            cancel: cancel.clone(),
            workspace: meta.workspace.clone(),
            observer: self.0.observer.clone(),
            depth: meta.depth(),
            root_run_id: meta
                .parent
                .as_ref()
                .and_then(|parent| parent.root_run_id)
                .or_else(|| self.0.control.lock().run_id),
        };
        let preparation = cancel.run_until_cancelled(tool.prepare(&mut call.arguments, &cx)).await;
        let intent = tool.intent(if concealed { &recorded_call.arguments } else { &call.arguments }, &cx);
        session
            .append_async_for_run(
                self.run_id(),
                EventKind::ToolCall {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: recorded_call.arguments.clone(),
                    tool_kind: kind,
                    summary: intent.summary.clone(),
                },
            )
            .await;
        let edit_paths = if descriptor.capabilities.has(crate::ToolEffect::Write) {
            intent.paths.iter().map(|path| path.canonicalize().ok()).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let pending = PendingToolCall { call: call.clone(), kind, intent };

        if let Some(Err(reason)) = preparation {
            return rejected(call, ToolOutput::err(reason), started);
        }
        let mut denied: Option<String> = None;
        for hook in h.hooks() {
            let gate = cancel.run_until_cancelled(hook.pre_resolved_tool(&pending, &cx, &descriptor)).await;
            if let Some(ToolGate::Deny(reason)) = gate {
                denied = Some(reason);
                break;
            }
            if gate.is_none() {
                break;
            }
        }

        let self_run_id = self.run_id();
        let policy_revision = if kind == ToolKind::Edit || descriptor.capabilities.has(crate::ToolEffect::Write) {
            h.policy_revision(&meta.root_id())
        } else {
            0
        };
        let conflict_entries: Vec<(std::path::PathBuf, Option<[u8; 32]>)> =
            if kind == ToolKind::Edit || descriptor.capabilities.has(crate::ToolEffect::Write) {
                let mut paths = pending.intent.paths.clone();
                if paths.is_empty()
                    && let Some(raw) = call.arguments.get("path").and_then(|v| v.as_str())
                {
                    paths.push(crate::tool::resolve_path(&cx.workspace, raw));
                }
                paths
                    .into_iter()
                    .map(|p| {
                        let d = cx.observer.observed_digest(&p);
                        (p, d)
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let ws_policy = crate::workspace_guard::WorkspaceWriteTracker::global().policy_for(&meta.root_id());
        let conflict_root = cx.root_run_id.or(self_run_id);

        let cancel = cancel.clone();
        let session = session.clone();
        Box::pin(async move {
            let conflict_check = if denied.is_none() && !cancel.is_cancelled() && !conflict_entries.is_empty() {
                Some(crate::workspace_guard::WorkspaceWriteTracker::global().check_writes(
                    &cx.workspace,
                    &cx.session.id,
                    conflict_root,
                    ws_policy,
                    &conflict_entries,
                ))
            } else {
                None
            };
            let out = match denied {
                Some(reason) => {
                    let classified = crate::restriction::classify_tool_error(&call.name, &reason, false);
                    let kind = match classified {
                        crate::LimitationKind::BudgetExceeded | crate::LimitationKind::InvalidArguments => classified,
                        _ => crate::LimitationKind::PermissionDenied,
                    };
                    note_restriction(&session, self_run_id, &call, kind, &reason);
                    ToolOutput::err(reason)
                }
                None if cancel.is_cancelled() => {
                    let msg = ::djg_l10n::t!("任务已中断。");
                    note_restriction(&session, self_run_id, &call, crate::LimitationKind::Cancelled, msg);
                    ToolOutput::err(msg)
                }
                None if conflict_check.as_ref().is_some_and(|d| !d.allowed) => {
                    let msg = conflict_check
                        .as_ref()
                        .map(|d| d.conflicts.iter().map(|c| c.message.as_str()).collect::<Vec<_>>().join("; "))
                        .unwrap_or_else(|| "workspace conflict".into());
                    note_restriction(&session, self_run_id, &call, crate::LimitationKind::WorkspaceConflict, &msg);
                    ToolOutput::err(msg)
                }
                None if cx
                    .harness
                    .resolve_tool(&call.name, &session.meta())
                    .is_none_or(|current| current.descriptor.identity != descriptor.identity) =>
                {
                    let msg = ::djg_l10n::t!("工具定义已变化，请重新发起调用。");
                    note_restriction(&session, self_run_id, &call, crate::LimitationKind::PermissionDenied, msg);
                    ToolOutput::err(msg)
                }
                None if descriptor.capabilities.has(crate::ToolEffect::Write)
                    && (pending
                        .intent
                        .paths
                        .iter()
                        .zip(edit_paths)
                        .any(|(path, original)| original != path.canonicalize().ok())
                        || tool.intent(&call.arguments, &cx).detail != pending.intent.detail) =>
                {
                    let msg = ::djg_l10n::t!("文件在审批期间发生变化，请重新读取并申请修改。");
                    note_restriction(&session, self_run_id, &call, crate::LimitationKind::PermissionDenied, msg);
                    ToolOutput::err(msg)
                }
                None if descriptor.capabilities.effects.iter().any(|effect| {
                    use crate::ToolEffect::*;
                    matches!(effect, Write | Execute | Computer | Browser | External)
                }) && session.save_error().is_some() =>
                {
                    let msg = ::djg_l10n::t!("会话记录尚未保存，已暂停会产生改动的操作。");
                    note_restriction(&session, self_run_id, &call, crate::LimitationKind::ExecutionFailed, msg);
                    ToolOutput::err(msg)
                }
                None => {
                    if let Some(decision) = &conflict_check
                        && !decision.conflicts.is_empty()
                    {
                        for c in &decision.conflicts {
                            log::warn!("跨会话工作区写入冲突警告：{}", c.message);
                            session
                                .append_async_for_run(
                                    self_run_id,
                                    EventKind::Notice { level: crate::NoticeLevel::Warn, text: c.message.clone() },
                                )
                                .await;
                        }
                    }
                    let needs_intent = crate::recovery::is_file_write_tool(&call.name, kind)
                        || descriptor.capabilities.has(crate::ToolEffect::Write);
                    let intent_error = if needs_intent {
                        let (path, expected) = crate::recovery::expected_file_change(
                            &call.name,
                            &call.arguments,
                            &cx.workspace,
                            &pending.intent.paths,
                        );
                        let record = crate::recovery::WriteIntentRecord {
                            session_id: session.id.clone(),
                            run_id: self_run_id,
                            call_id: call.id.clone(),
                            tool: call.name.clone(),
                            path,
                            expected,
                            policy_revision,
                            permission_mode: session.meta().permission_mode,
                            created_at_ms: chrono::Utc::now().timestamp_millis(),
                            closed: false,
                            resolution: None,
                        };
                        crate::recovery::begin_write_intent(&session.artifact_dir(), &record).err()
                    } else {
                        None
                    };
                    if let Some(err) = intent_error {
                        let msg = ::djg_l10n::t!("无法记录写入前恢复意图，已拒绝执行写入：{err}"; err: err);
                        note_restriction(&session, self_run_id, &call, crate::LimitationKind::ExecutionFailed, &msg);
                        ToolOutput::err(msg)
                    } else {
                        let exec = tool.execute(call.arguments.clone(), cx.clone());
                        tokio::pin!(exec);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                // 给工具 3 秒做清理（杀子进程等），之后强行丢弃。
                                match tokio::time::timeout(Duration::from_secs(3), &mut exec).await {
                                    Ok(out) => out,
                                    Err(_) => ToolOutput::err(::djg_l10n::t!("[已中断]")),
                                }
                            }
                            out = &mut exec => out,
                        }
                    }
                }
            };

            if out.is_error {
                // 分支内已按明确来源写入过分类；这里只给执行体自身返回的错误兜底（用通用分类）。
                let already = crate::restriction::restrictions_for_run(&session.id, self_run_id.unwrap_or_default())
                    .into_iter()
                    .any(|d| d.call_id.as_deref() == Some(call.id.as_str()));
                if !already {
                    note_restriction(
                        &session,
                        self_run_id,
                        &call,
                        crate::restriction::classify_tool_error(&call.name, &out.text, cancel.is_cancelled()),
                        &out.text,
                    );
                }
            } else if kind == ToolKind::Edit || descriptor.capabilities.has(crate::ToolEffect::Write) {
                // 成功写入后更新会话观察基准与进程级最近写入者（自定义写工具也能受益）。
                for (path, _) in &conflict_entries {
                    if let Ok(bytes) = std::fs::read(path) {
                        cx.observer.record_content(path, &bytes);
                        crate::workspace_guard::WorkspaceWriteTracker::global().record_write_hash(
                            &session.id,
                            path,
                            &cx.workspace,
                            crate::sha256_hex(&bytes),
                        );
                    }
                }
            }

            Completed { call, out, post: Some((pending, cx)), started }
        })
    }
}
