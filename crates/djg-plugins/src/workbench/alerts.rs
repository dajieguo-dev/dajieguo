//! 把引擎事件变成站内提醒：谁在等你审批、哪次运行没做完。
//!
//! 提醒只写状态和跳转位置，不写命令、差异、文件内容或模型回复；审批只能在原来的审批卡片上处理，
//! 提醒里没有任何可执行的授权。同一个审批、同一次运行同一个原因只会有一条（去重键）。

use djg_core::FailureKind;
use djg_core::interaction::{ApprovalRequest, QuestionRequest};

use super::notify::Notification;

/// 提醒指向的会话是谁：显示用的名字，以及它是不是定时任务开出来的。
#[derive(Clone, Debug, Default)]
pub struct Who {
    /// 会话标题。
    pub title: String,
    /// 项目目录的名字（全局任务没有）。
    pub project: Option<String>,
    pub project_id: Option<String>,
    pub scheduled: bool,
}

impl Who {
    fn label(&self) -> String {
        match (&self.project, self.title.trim()) {
            (Some(project), title) if !title.is_empty() => format!("{project} · {title}"),
            (Some(project), _) => project.clone(),
            (None, title) if !title.is_empty() => title.to_owned(),
            (None, _) => ::djg_l10n::t!("未命名对话").to_owned(),
        }
    }
}

/// 一个操作在等你批准。
pub fn approval(req: &ApprovalRequest, who: &Who) -> Notification {
    let mut note = Notification::new(
        format!("approval:{}", req.id),
        "approval",
        ::djg_l10n::t!("等你审批：{name}"; name: who.label()),
    );
    note.body =
        ::djg_l10n::t!("有一个「{tool}」操作在等你批准；批准或拒绝只能在对话里的审批卡片上进行。"; tool: req.tool);
    note.session_id = Some(req.root_session_id.clone());
    note.project_id = who.project_id.clone();
    note.reason_code = Some(if who.scheduled { "scheduled" } else { "interactive" }.into());
    note
}

/// 模型有问题要问你（或有计划等你确认）。
pub fn question(req: &QuestionRequest, who: &Who) -> Notification {
    let mut note = Notification::new(
        format!("approval:{}", req.id),
        "approval",
        ::djg_l10n::t!("等你回答：{name}"; name: who.label()),
    );
    note.body = ::djg_l10n::t!("模型在对话里问了你问题，回答之后它才会继续。").to_owned();
    note.session_id = Some(req.root_session_id.clone());
    note.project_id = who.project_id.clone();
    note.reason_code = Some(if who.scheduled { "scheduled" } else { "interactive" }.into());
    note
}

/// 你亲自发起的一轮没做完。主动停止、预算和平台限制不算失败；定时任务的失败由调度器自己说，这里不重复。
pub fn failure(run_id: &str, session_id: &str, kind: Option<FailureKind>, who: &Who) -> Option<Notification> {
    if who.scheduled || kind.is_some_and(FailureKind::neutral) {
        return None;
    }
    let kind = kind.unwrap_or(FailureKind::Unknown);
    let mut note = Notification::new(
        format!("failure:{run_id}:{}", kind.code()),
        "failure",
        ::djg_l10n::t!("没有做完：{name}"; name: who.label()),
    );
    note.body = kind.label().to_owned();
    note.reason_code = Some(kind.code().into());
    note.run_id = Some(run_id.to_owned());
    note.session_id = Some(session_id.to_owned());
    note.project_id = who.project_id.clone();
    Some(note)
}

/// 会话保存失败：磁盘满了、目录没权限……（每天最多提醒一次同样的事）
pub fn storage(day: &str, detail: &str) -> Notification {
    let mut note = Notification::new(format!("storage:save:{day}"), "storage", ::djg_l10n::t!("对话没有保存成功"));
    note.body = detail.to_owned();
    note.reason_code = Some("save".into());
    note
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::interaction::Risk;
    use djg_core::tool::ToolKind;

    fn who(scheduled: bool) -> Who {
        Who { title: "refactor".into(), project: Some("web".into()), project_id: Some("p1".into()), scheduled }
    }

    fn request(id: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            session_id: "child".into(),
            root_session_id: "root".into(),
            call_id: "c1".into(),
            tool: "bash".into(),
            tool_kind: ToolKind::Execute,
            summary: "rm -rf /secret-project".into(),
            detail: Some("token=abc123".into()),
            paths: vec!["/secret-project".into()],
            reason: "r".into(),
            risk: Risk::High,
            scope_label: None,
            policy_revision: 3,
            args_digest: "d".into(),
            restore: None,
        }
    }

    #[test]
    fn 审批提醒指向根会话且不带命令正文() {
        let note = approval(&request("i1"), &who(false));
        assert_eq!(note.dedupe_key, "approval:i1");
        assert_eq!(note.kind, "approval");
        assert_eq!(note.session_id.as_deref(), Some("root"), "a sub-agent's approval opens the root session");
        assert_eq!(note.project_id.as_deref(), Some("p1"));
        assert_eq!(note.interaction_id(), Some("i1"));
        let text = format!("{} {}", note.title, note.body);
        for secret in ["rm -rf", "secret-project", "token=abc123"] {
            assert!(!text.contains(secret), "the reminder must not carry command text: {secret}");
        }
        assert!(text.contains("bash") && text.contains("web"));
    }

    #[test]
    fn 定时任务的审批提醒带上来源以便沿用旧的系统通知开关() {
        assert_eq!(approval(&request("i2"), &who(true)).reason_code.as_deref(), Some("scheduled"));
        assert_eq!(approval(&request("i3"), &who(false)).reason_code.as_deref(), Some("interactive"));
    }

    #[test]
    fn 失败提醒只给自己发起的真失败() {
        let me = who(false);
        let note = failure("r1", "s1", Some(FailureKind::Auth), &me).expect("a real failure is reported");
        assert_eq!(note.dedupe_key, "failure:r1:auth");
        assert_eq!(note.run_id.as_deref(), Some("r1"));
        assert_eq!(note.session_id.as_deref(), Some("s1"));
        assert_eq!(note.body, FailureKind::Auth.label());
        // 没有结构化原因也要说一声
        assert_eq!(failure("r2", "s1", None, &me).unwrap().dedupe_key, "failure:r2:unknown");
        // 预算、平台限制不算失败；定时任务的失败由调度器说
        assert!(failure("r3", "s1", Some(FailureKind::Budget), &me).is_none());
        assert!(failure("r4", "s1", Some(FailureKind::Platform), &me).is_none());
        assert!(failure("r5", "s1", Some(FailureKind::Auth), &who(true)).is_none());
    }

    #[test]
    fn 没有标题和项目时也有名字可写() {
        let nameless = Who::default();
        assert!(!nameless.label().is_empty());
        let only_project = Who { project: Some("web".into()), ..Who::default() };
        assert_eq!(only_project.label(), "web");
        let only_title = Who { title: "t".into(), ..Who::default() };
        assert_eq!(only_title.label(), "t");
    }

    #[test]
    fn 存储提醒按天去重() {
        let a = storage("2026-12-15", "disk full");
        let b = storage("2026-12-16", "disk full");
        assert_ne!(a.dedupe_key, b.dedupe_key);
        assert_eq!(a.kind, "storage");
        assert_eq!(a.body, "disk full");
    }

    // ---- 记录线程：从引擎事件到站内提醒 ----

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use djg_core::Harness;
    use djg_core::event::{EventKind, HarnessEvent, LiveEvent, SessionEvent};
    use djg_core::schedule::{RunStatus, Schedule, Task};

    use crate::config::ConfigStore;
    use crate::workbench::Workbench;

    /// 记录线程在另一个线程里处理事件，等它处理完（最多五秒）。
    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if ready() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    struct Rig {
        dir: std::path::PathBuf,
        config: Arc<ConfigStore>,
        harness: Harness,
        wb: Arc<Workbench>,
    }

    impl Rig {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(djg_core::new_id());
            let paths = crate::AppPaths::at(dir.clone());
            paths.ensure().unwrap();
            let config = ConfigStore::open(paths);
            let harness = Harness::builder(tokio::runtime::Handle::current()).build();
            let wb = Workbench::in_memory();
            crate::workbench::runs::spawn_recorder(harness.clone(), wb.clone(), config.clone());
            Self { dir, config, harness, wb }
        }

        fn project(&self, name: &str) -> std::path::PathBuf {
            let dir = self.dir.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn notes(&self, kind: &str) -> Vec<Notification> {
            self.wb.notifications(Some(kind), false, 50).unwrap()
        }

        fn live(&self, session_id: &str, event: LiveEvent) {
            self.harness.bus().emit(HarnessEvent::Live { session_id: session_id.to_owned(), event });
        }

        fn finished(&self, session_id: &str, run: uuid::Uuid, failure: Option<FailureKind>) {
            self.harness.bus().emit(HarnessEvent::Session {
                session_id: session_id.to_owned(),
                event: Arc::new(SessionEvent {
                    seq: 1,
                    ts: chrono::Utc::now(),
                    run_id: Some(run),
                    kind: EventKind::TurnFinished { status: RunStatus::Failed, message: "boom".into(), failure },
                }),
            });
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn 审批弹出时记一条提醒重复的不再记处理后标已读() {
        let rig = Rig::new();
        let session = rig.harness.new_session(rig.project("web")).unwrap();
        let mut req = request("i1");
        req.root_session_id = session.id.clone();
        rig.live(&session.id, LiveEvent::ApprovalRequested(req.clone()));
        rig.live(&session.id, LiveEvent::ApprovalRequested(req));
        wait_for("approval note", || !rig.notes("approval").is_empty());

        let notes = rig.notes("approval");
        assert_eq!(notes.len(), 1, "the same approval is reminded once");
        assert_eq!(notes[0].session_id.as_deref(), Some(session.id.as_str()));
        assert!(notes[0].project_id.is_some() && notes[0].unread());
        assert!(notes[0].title.contains("web"), "the title names the project: {}", notes[0].title);
        assert_eq!(rig.wb.unread_notifications_of("approval").unwrap(), 1);

        // 在审批卡片上处理了：提醒不再催，未读数跟着掉
        rig.live(&session.id, LiveEvent::InteractionResolved { id: "i1".into() });
        wait_for("approval resolved", || rig.wb.unread_notifications_of("approval").unwrap() == 0);
        assert_eq!(rig.notes("approval").len(), 1, "the note is kept, only read");
    }

    #[tokio::test]
    async fn 自己发起的真失败有提醒中立的和定时任务的没有() {
        let rig = Rig::new();
        let mine = rig.harness.new_session(rig.project("web")).unwrap();
        let task = Task::new("nightly", "check", Schedule::Every { minutes: 5 }, 0);
        let scheduled = rig.harness.new_scheduled_session(rig.project("api"), &task, "nightly".into()).unwrap();

        // 三个不该提醒的在前：预算用尽、定时任务的失败，最后一个真失败当作「处理完了」的信号
        rig.finished(&mine.id, uuid::Uuid::now_v7(), Some(FailureKind::Budget));
        rig.finished(&scheduled.id, uuid::Uuid::now_v7(), Some(FailureKind::Auth));
        let real = uuid::Uuid::now_v7();
        rig.finished(&mine.id, real, Some(FailureKind::Auth));
        wait_for("failure note", || !rig.notes("failure").is_empty());

        let notes = rig.notes("failure");
        assert_eq!(notes.len(), 1, "only the real failure of my own run is reported: {notes:?}");
        assert_eq!(notes[0].dedupe_key, format!("failure:{real}:auth"));
        assert_eq!(notes[0].session_id.as_deref(), Some(mine.id.as_str()));
        assert_eq!(notes[0].body, FailureKind::Auth.label());
    }

    #[tokio::test]
    async fn 静音的种类仍记下来但不算未读() {
        let rig = Rig::new();
        rig.config.update(|c| c.notifications.muted = vec!["failure".into()]).unwrap();
        let session = rig.harness.new_session(rig.project("web")).unwrap();
        rig.finished(&session.id, uuid::Uuid::now_v7(), Some(FailureKind::Network));
        wait_for("muted note", || !rig.notes("failure").is_empty());
        assert!(!rig.notes("failure")[0].unread());
        assert_eq!(rig.wb.unread_notifications_of("failure").unwrap(), 0);
    }

    #[tokio::test]
    async fn 会话保存不了时每天只提醒一次() {
        // 默认的内存存储不是持久的，引擎会一直报「会话存储不可用」
        let rig = Rig::new();
        rig.harness.bus().emit(HarnessEvent::SessionsChanged);
        rig.harness.bus().emit(HarnessEvent::SessionsChanged);
        wait_for("storage note", || !rig.notes("storage").is_empty());
        // 再来一个事件当作「前面都处理完了」的信号
        let session = rig.harness.new_session(rig.project("web")).unwrap();
        rig.live(
            &session.id,
            LiveEvent::ApprovalRequested({
                let mut req = request("i9");
                req.root_session_id = session.id.clone();
                req
            }),
        );
        wait_for("barrier", || !rig.notes("approval").is_empty());
        assert_eq!(rig.notes("storage").len(), 1);
        assert!(rig.notes("storage")[0].project_id.is_none());
    }
}
