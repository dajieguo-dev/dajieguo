//! 人机交互：审批与提问。引擎登记一个 oneshot，发 LiveEvent；UI 调 resolve_* 完成。

use indexmap::IndexMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::control::{ControlResult, InteractionGuard};
use crate::event::{Bus, HarnessEvent, LiveEvent};
use crate::tool::ToolKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Normal,
    High,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: String,
    /// 子 Agent 的审批要显示在根会话里。
    pub root_session_id: String,
    pub call_id: String,
    pub tool: String,
    pub tool_kind: ToolKind,
    pub summary: String,
    pub detail: Option<String>,
    pub paths: Vec<String>,
    /// 为什么需要询问。
    pub reason: String,
    pub risk: Risk,
    /// 「本会话/始终允许同类」会覆盖的范围描述；为空表示不提供该选项。
    pub scope_label: Option<String>,
    /// 发起审批时的权限版本。规则、模式、沙箱变化后版本不同，旧的「允许」不再有效。
    #[serde(default)]
    pub policy_revision: u64,
    /// 工具参数的摘要：审批只对这一份参数有效。
    #[serde(default)]
    pub args_digest: String,
    /// 文件修改能不能留下恢复版本的预估（只有编辑类工具有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<crate::tool::RestoreForecast>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllowScope {
    Once,
    Session,
    Always,
}

#[derive(Clone, Debug)]
pub enum ApprovalDecision {
    Allow(AllowScope),
    Deny { feedback: Option<String> },
    Recheck,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionItem {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub id: String,
    pub session_id: String,
    pub root_session_id: String,
    pub call_id: String,
    pub items: Vec<QuestionItem>,
    /// 随问题一起展示的 Markdown（如待批准的计划）。
    pub preview: Option<String>,
}

/// 每道题选中的标签或用户自填文本。
pub type Answers = Vec<Vec<String>>;

#[derive(Clone, Debug)]
pub enum PendingInteraction {
    Approval(ApprovalRequest),
    Question(QuestionRequest),
}

impl PendingInteraction {
    pub fn id(&self) -> &str {
        match self {
            Self::Approval(a) => &a.id,
            Self::Question(q) => &q.id,
        }
    }

    pub fn root_session_id(&self) -> &str {
        match self {
            Self::Approval(a) => &a.root_session_id,
            Self::Question(q) => &q.root_session_id,
        }
    }

    /// 界面把它交回引擎时带上的身份。
    pub fn guard(&self) -> InteractionGuard {
        match self {
            Self::Approval(a) => InteractionGuard {
                interaction_id: a.id.clone(),
                call_id: a.call_id.clone(),
                root_session_id: a.root_session_id.clone(),
                tool: a.tool.clone(),
                args_digest: a.args_digest.clone(),
                policy_revision: a.policy_revision,
            },
            Self::Question(q) => InteractionGuard {
                interaction_id: q.id.clone(),
                call_id: q.call_id.clone(),
                root_session_id: q.root_session_id.clone(),
                tool: String::new(),
                args_digest: String::new(),
                policy_revision: 0,
            },
        }
    }
}

enum Pending {
    Approval(ApprovalRequest, oneshot::Sender<ApprovalDecision>),
    Question(QuestionRequest, oneshot::Sender<Option<Answers>>),
}

pub struct Interactions {
    bus: Bus,
    pending: Mutex<IndexMap<String, Pending>>,
}

impl Interactions {
    pub fn new(bus: Bus) -> Self {
        Self { bus, pending: Mutex::new(IndexMap::new()) }
    }

    pub async fn request_approval(
        &self,
        req: ApprovalRequest,
        cancel: &CancellationToken,
        still_needed: impl FnOnce() -> bool,
    ) -> ApprovalDecision {
        self.request_approval_for_run(req, cancel, still_needed, None).await
    }

    /// 在原有广播之外，让按运行订阅的客户端能够核对审批归属。
    pub async fn request_approval_for_run(
        &self,
        req: ApprovalRequest,
        cancel: &CancellationToken,
        still_needed: impl FnOnce() -> bool,
        root_run_id: Option<uuid::Uuid>,
    ) -> ApprovalDecision {
        let (tx, rx) = oneshot::channel();
        let id = req.id.clone();
        let session_id = req.session_id.clone();
        {
            let mut pending = self.pending.lock();
            if !still_needed() {
                return ApprovalDecision::Recheck;
            }
            pending.insert(id.clone(), Pending::Approval(req.clone(), tx));
            self.bus.emit_for_run(
                HarnessEvent::Live { session_id: session_id.clone(), event: LiveEvent::ApprovalRequested(req) },
                root_run_id,
            );
        }
        let _guard = PendingGuard { interactions: self, id, session_id };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => ApprovalDecision::Deny { feedback: Some(::djg_l10n::t!("用户中断了任务").into()) },
            d = rx => d.unwrap_or(ApprovalDecision::Deny { feedback: None }),
        }
    }

    /// 返回 None 表示被取消。
    pub async fn ask(&self, req: QuestionRequest, cancel: &CancellationToken) -> Option<Answers> {
        self.ask_if(req, cancel, || true).await
    }

    pub async fn ask_if(
        &self,
        req: QuestionRequest,
        cancel: &CancellationToken,
        still_needed: impl FnOnce() -> bool,
    ) -> Option<Answers> {
        self.ask_if_for_run(req, cancel, still_needed, None).await
    }

    /// 在原有广播之外，让按运行订阅的客户端能够核对提问归属。
    pub async fn ask_if_for_run(
        &self,
        req: QuestionRequest,
        cancel: &CancellationToken,
        still_needed: impl FnOnce() -> bool,
        root_run_id: Option<uuid::Uuid>,
    ) -> Option<Answers> {
        let (tx, rx) = oneshot::channel();
        let id = req.id.clone();
        let session_id = req.session_id.clone();
        {
            let mut pending = self.pending.lock();
            if !still_needed() {
                return None;
            }
            pending.insert(id.clone(), Pending::Question(req.clone(), tx));
            self.bus.emit_for_run(
                HarnessEvent::Live { session_id: session_id.clone(), event: LiveEvent::QuestionRequested(req) },
                root_run_id,
            );
        }
        let _guard = PendingGuard { interactions: self, id, session_id };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            a = rx => a.unwrap_or(None),
        }
    }

    pub fn resolve_approval(&self, id: &str, decision: ApprovalDecision) -> bool {
        let tx = {
            let mut pending = self.pending.lock();
            if !matches!(pending.get(id), Some(Pending::Approval(..))) {
                return false;
            }
            match pending.shift_remove(id) {
                Some(Pending::Approval(_, tx)) => tx,
                _ => return false,
            }
        };
        tx.send(decision).is_ok()
    }

    /// 运行被停止：这个根会话名下还在等用户的审批一律按拒绝结束，提问按取消结束。
    pub fn cancel_root(&self, root_session_id: &str) {
        let mut pending = self.pending.lock();
        let ended = pending.extract_if(.., |_, interaction| match interaction {
            Pending::Approval(req, _) => req.root_session_id == root_session_id,
            Pending::Question(req, _) => req.root_session_id == root_session_id,
        });
        for (_, interaction) in ended {
            match interaction {
                Pending::Approval(_, tx) => {
                    let _ =
                        tx.send(ApprovalDecision::Deny { feedback: Some(::djg_l10n::t!("任务已停止").into()) });
                }
                Pending::Question(_, tx) => {
                    let _ = tx.send(None);
                }
            }
        }
    }

    /// 带身份核对的审批：只有仍在等待、且就是用户看到的那一条时才生效。
    /// 拒绝永远安全，不要求版本一致；「允许」要求权限版本与发起时一致，否则返回 `Stale`，让界面重新判断。
    pub fn resolve_approval_checked(
        &self,
        guard: &InteractionGuard,
        decision: ApprovalDecision,
        current_revision: u64,
    ) -> ControlResult {
        let mut pending = self.pending.lock();
        let Some(Pending::Approval(req, _)) = pending.get(&guard.interaction_id) else {
            return ControlResult::AlreadyDone;
        };
        let same = req.call_id == guard.call_id
            && req.root_session_id == guard.root_session_id
            && req.tool == guard.tool
            && req.args_digest == guard.args_digest
            && req.policy_revision == guard.policy_revision;
        let allowing = matches!(decision, ApprovalDecision::Allow(_));
        if !same || allowing && req.policy_revision != current_revision {
            return ControlResult::Stale;
        }
        match pending.shift_remove(&guard.interaction_id) {
            Some(Pending::Approval(_, tx)) => {
                if tx.send(decision).is_ok() {
                    ControlResult::Accepted
                } else {
                    ControlResult::AlreadyDone
                }
            }
            _ => ControlResult::AlreadyDone,
        }
    }

    /// 带身份核对的回答。
    pub fn resolve_question_checked(&self, guard: &InteractionGuard, answers: Option<Answers>) -> ControlResult {
        let mut pending = self.pending.lock();
        let Some(Pending::Question(req, _)) = pending.get(&guard.interaction_id) else {
            return ControlResult::AlreadyDone;
        };
        if req.call_id != guard.call_id || req.root_session_id != guard.root_session_id {
            return ControlResult::Stale;
        }
        match pending.shift_remove(&guard.interaction_id) {
            Some(Pending::Question(_, tx)) => {
                if tx.send(answers).is_ok() {
                    ControlResult::Accepted
                } else {
                    ControlResult::AlreadyDone
                }
            }
            _ => ControlResult::AlreadyDone,
        }
    }

    pub fn resolve_question(&self, id: &str, answers: Option<Answers>) -> bool {
        let tx = {
            let mut pending = self.pending.lock();
            if !matches!(pending.get(id), Some(Pending::Question(..))) {
                return false;
            }
            match pending.shift_remove(id) {
                Some(Pending::Question(_, tx)) => tx,
                _ => return false,
            }
        };
        tx.send(answers).is_ok()
    }

    /// 切换到全自动时按新权限重新判断待审批的调用，并结束仍在等用户批准的计划。
    pub fn permissions_changed(&self, root_session_id: &str, auto: bool) {
        let decision = if auto {
            ApprovalDecision::Recheck
        } else {
            ApprovalDecision::Deny { feedback: Some(::djg_l10n::t!("权限已更改，请重新检查操作").into()) }
        };
        let mut pending = self.pending.lock();
        let changed = pending.extract_if(.., |_, interaction| match interaction {
            Pending::Approval(req, _) => req.root_session_id == root_session_id,
            Pending::Question(req, _) => auto && req.root_session_id == root_session_id && req.preview.is_some(),
        });
        for (_, interaction) in changed {
            if let Pending::Approval(_, tx) = interaction {
                let _ = tx.send(decision.clone());
            }
        }
    }

    /// 某个根会话下所有待处理的交互（含子 Agent）。
    pub fn pending_for(&self, root_session_id: &str) -> Vec<PendingInteraction> {
        self.pending
            .lock()
            .values()
            .map(|p| match p {
                Pending::Approval(r, _) => PendingInteraction::Approval(r.clone()),
                Pending::Question(r, _) => PendingInteraction::Question(r.clone()),
            })
            .filter(|p| p.root_session_id() == root_session_id)
            .collect()
    }

    pub fn pending_all(&self) -> Vec<PendingInteraction> {
        self.pending
            .lock()
            .values()
            .map(|p| match p {
                Pending::Approval(r, _) => PendingInteraction::Approval(r.clone()),
                Pending::Question(r, _) => PendingInteraction::Question(r.clone()),
            })
            .collect()
    }
}

/// 保证请求审批/提问的 Future 在正常返回、取消、提前 drop 或 panic 时都会清理 pending 条目并通知界面。
struct PendingGuard<'a> {
    interactions: &'a Interactions,
    id: String,
    session_id: String,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.interactions.pending.lock().shift_remove(&self.id);
        self.interactions.bus.emit(HarnessEvent::Live {
            session_id: std::mem::take(&mut self.session_id),
            event: LiveEvent::InteractionResolved { id: std::mem::take(&mut self.id) },
        });
    }
}
