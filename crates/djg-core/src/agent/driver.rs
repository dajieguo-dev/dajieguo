//! 完整回合驱动的宿主适配。推进时只借出协议数据，所有副作用都走原有执行管线。
use super::*;
use djg_protocol::{ContextMessage, DriverEvent, DriverRequest, HostAction, ToolDescriptor, ToolResult};
use futures::FutureExt;

pub(super) struct DriverRun {
    state: Value,
    pub event: Option<DriverEvent>,
    pub pending: Vec<ToolCall>,
    pub injected: Vec<String>,
}

impl Agent {
    fn driver_tools(&self) -> Vec<ToolDescriptor> {
        self.0.harness.resolved_tools(&self.0.session.meta()).into_iter().map(|t| (*t.descriptor).clone()).collect()
    }

    pub(super) fn start_driver(&self, model: Option<&ModelRef>) -> DriverRun {
        let session = &self.0.session;
        let input = session.with_events(|events| {
            events
                .iter()
                .rev()
                .find_map(|e| match &e.kind {
                    EventKind::UserMessage { parts, .. } => Some(Message::user_parts(parts.clone()).text()),
                    _ => None,
                })
                .unwrap_or_default()
        });
        DriverRun {
            state: Value::Null,
            event: Some(DriverEvent::Started {
                input,
                model: model.cloned().or_else(|| self.resolve_model(&session.meta())),
                tools: self.driver_tools(),
            }),
            pending: Vec::new(),
            injected: Vec::new(),
        }
    }

    pub(super) fn driver_results(
        &self,
        count: usize,
        order: Option<&std::collections::HashMap<String, usize>>,
    ) -> DriverEvent {
        let mut results = self.0.session.with_events(|events| {
            events
                .iter()
                .rev()
                .filter_map(|e| match &e.kind {
                    EventKind::ToolResult { call_id, name, content, is_error, .. } => Some(ToolResult {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        content: content.clone(),
                        is_error: *is_error,
                    }),
                    _ => None,
                })
                .take(count)
                .collect::<Vec<_>>()
        });
        if let Some(order) = order {
            // 旧版调度器按完成顺序落盘，协议按原始调用顺序反馈。
            results.sort_by_key(|r| order.get(&r.call_id).copied());
        } else {
            results.reverse();
        }
        DriverEvent::Tools { results }
    }

    fn driver_message(&self, text: String, calls: Vec<ToolCall>) {
        self.0.session.append_for_run(
            EventKind::AssistantMessage {
                text,
                reasoning: None,
                finish: if calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls },
                tool_calls: calls,
                usage: None,
                model: None,
                provider_data: None,
                timing: None,
            },
            self.run_id(),
        );
    }

    fn driver_error(&self, message: impl Into<String>) -> StepOutcome {
        self.notice(NoticeLevel::Error, message);
        StepOutcome::Failed(crate::FailureKind::Protocol)
    }

    pub(super) async fn advance_driver(
        &self,
        driver: &dyn crate::AgentDriver,
        ts: &mut TurnState,
        cancel: &CancellationToken,
        turn_model: Option<&ModelRef>,
        max_steps: u32,
    ) -> StepOutcome {
        let session = &self.0.session;
        let h = &self.0.harness;
        let run = ts.driver.as_mut().expect("driver not initialized");
        let invalid = || self.driver_error(::djg_l10n::t!("回合驱动返回了无效动作。"));
        let Some(event) = run.event.take() else { return invalid() };
        let request = DriverRequest {
            protocol: djg_protocol::VERSION,
            session_id: session.id.clone(),
            run_id: self.0.control.lock().run_id.expect("missing run id").to_string(),
            state: run.state.take(),
            event,
            step: ts.steps,
            max_steps,
            injected: std::mem::take(&mut run.injected),
        };
        self.set_status(AgentStatus::Thinking);
        let advance = std::panic::AssertUnwindSafe(async { driver.advance(request).await }).catch_unwind();
        let Some(result) = cancel.run_until_cancelled(advance).await else { return StepOutcome::Interrupted };
        let Ok(Ok(transition)) = result else {
            return self.driver_error(::djg_l10n::t!("回合驱动执行失败。"));
        };
        if !self.before_dispatch(cancel).await {
            return StepOutcome::Interrupted;
        }
        run.state = transition.state;
        let meta = session.meta();
        let base = turn_model.cloned().or_else(|| self.resolve_model(&meta));
        let action = transition.action;
        if !run.pending.is_empty()
            && !matches!(
                action,
                HostAction::ExecutePending | HostAction::RejectPending { .. } | HostAction::Fail { .. }
            )
        {
            return invalid();
        }
        // 独立工具调用、读取上下文也要复核项目身份。
        if let Some(expected) = &meta.memory_project
            && !h
                .project_memory()
                .is_some_and(|source| source.project_id(&meta.workspace).is_ok_and(|id| id.as_ref() == Some(expected)))
        {
            return self
                .driver_error(::djg_l10n::t!("这个会话的项目目录身份已变更。请重新绑定项目，或在当前目录新建对话。"));
        }
        let event = match action {
            HostAction::RequestModel { model, instruction } => {
                if let Some(target) = &model
                    && Some(target) != base.as_ref()
                {
                    // 驱动不能自行改变接收方、覆盖锁定的子任务和定时任务模型或开启新路由。
                    if meta.is_scheduled()
                        || meta.is_child()
                        || crate::routing_group::is_group_ref(target)
                        || base.as_ref().is_none_or(|m| m.provider != target.provider)
                        || h.provider(&target.provider).is_none_or(|p| p.model(&target.model).is_none())
                        || h.needs_model_recipient_confirmation(&session.id, target)
                    {
                        return self.driver_error(::djg_l10n::t!("回合驱动不能切换到此模型。"));
                    }
                }
                if let Some(text) = instruction {
                    self.append_inbound(Inbound::Injected(text));
                }
                return self.run_step(cancel, ts, model.as_ref().or(turn_model)).await;
            }
            HostAction::ExecutePending if !run.pending.is_empty() => {
                let calls = std::mem::take(&mut run.pending);
                return self.run_batch(calls, ts, cancel, false).await;
            }
            HostAction::RejectPending { reason } if !run.pending.is_empty() => {
                let count = run.pending.len();
                for call in std::mem::take(&mut run.pending) {
                    self.record_result(&call, ToolOutput::err(reason.clone()), Instant::now(), cancel).await;
                }
                self.driver_results(count, None)
            }
            HostAction::CallTools { calls } if !calls.is_empty() && calls.len() <= 128 => {
                let mut batch = Vec::with_capacity(calls.len());
                ts.definitions.clear();
                for call in calls {
                    let name = call.identity.name.clone();
                    let Some(t) = h.resolve_tool(&name, &meta) else { return invalid() };
                    if t.descriptor.identity != call.identity || !call.arguments.is_object() {
                        return invalid();
                    }
                    if t.descriptor.schema.parameters.get("required").and_then(Value::as_array).is_some_and(|keys| {
                        keys.iter()
                            .filter_map(Value::as_str)
                            .any(|key| call.arguments.get(key).is_none_or(Value::is_null))
                    }) {
                        return invalid();
                    }
                    ts.definitions.push(t.descriptor);
                    batch.push(ToolCall { id: format!("call_{}", short_id()), name, arguments: call.arguments });
                }
                let mut recorded = batch.clone();
                for call in &mut recorded {
                    crate::memory::omit_memory_argument(call);
                }
                self.driver_message(String::new(), recorded);
                return self.run_batch(batch, ts, cancel, false).await;
            }
            HostAction::BuildContext => {
                let Some(model) = base else { return invalid() };
                let Ok(rules) = h.context_rules(&meta.workspace) else {
                    return self.driver_error(::djg_l10n::t!("上下文规则已变化，请检查后重试。"));
                };
                let tools = self.driver_tools();
                let schemas = if h.model_uses_tools(&model) {
                    tools.iter().map(|t| t.schema.clone()).collect()
                } else {
                    Vec::new()
                };
                let system = h.prompt_with_tools(&meta, &model, &schemas).text;
                let messages = h
                    .request_messages(session, &rules, &model)
                    .0
                    .into_iter()
                    .map(|m| ContextMessage {
                        role: match m.role {
                            crate::Role::User => "user",
                            crate::Role::Assistant => "assistant",
                            crate::Role::System => "system",
                            crate::Role::Tool => "tool",
                        }
                        .into(),
                        text: m.text(),
                    })
                    .collect();
                DriverEvent::Context { system, messages, tools }
            }
            HostAction::Compact { focus, local } => {
                self.set_status(AgentStatus::Compacting);
                let error = compaction::compact_manually(self, cancel, &focus, local).await.err();
                DriverEvent::Compacted { error }
            }
            HostAction::Checkpoint => {
                session.flush_meta();
                if session.save_error().is_some() {
                    return self.driver_error(::djg_l10n::t!("回合驱动执行失败。"));
                }
                DriverEvent::Checkpoint { sequence: session.with_events(|events| events.last().map_or(0, |e| e.seq)) }
            }
            HostAction::Wait { millis } => {
                if cancel.run_until_cancelled(tokio::time::sleep(Duration::from_millis(millis))).await.is_none() {
                    return StepOutcome::Interrupted;
                }
                DriverEvent::Waited
            }
            HostAction::Finish { text } => {
                if let Some(text) = text {
                    if text.trim().is_empty() {
                        return invalid();
                    }
                    self.live(LiveEvent::TextDelta(text.clone()));
                    self.driver_message(text, Vec::new());
                }
                return StepOutcome::Finished;
            }
            HostAction::Fail { message } => return self.driver_error(message),
            _ => return invalid(),
        };
        run.event = Some(event);
        StepOutcome::Continue
    }
}
