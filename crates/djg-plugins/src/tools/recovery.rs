//! 自动化断点仅记录已校验的动作名、步骤位置和标签编号。绝不持久化输入、页面内容或可重放的参数。
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use djg_core::{ToolContext, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(super) fn pause_requested(cx: &ToolContext) -> bool {
    cx.root_run_id.is_some_and(|id| {
        cx.harness.run_snapshot(&cx.session.id).is_some_and(|run| {
            run.run_id == id
                && matches!(run.control, djg_core::RunControl::PauseRequested | djg_core::RunControl::Paused)
        })
    })
}

static INSTANCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub run_id: Option<uuid::Uuid>,
    instance: String,
    pub updated_at: i64,
    pub actions: Vec<String>,
    pub completed: usize,
    pub state: String,
    pub tab_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_tabs: Vec<Option<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<i64>,
    /// 这批坐标/元素动作绑定的来源观测 ID（仅电脑操作；不是可重放的参数）。
    /// `recover` 时与当前观测比对，告诉模型后继步骤能否沿用同一份截图或快照。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<String>,
}

impl Record {
    pub fn needs_review(&self) -> bool {
        self.state != "completed" && self.reviewed_at.is_none()
    }

    pub fn review_step(&self) -> Option<usize> {
        (matches!(self.state.as_str(), "in_flight" | "unconfirmed") && self.completed < self.actions.len())
            .then_some(self.completed + 1)
    }
}

fn requires_confirmation(action: &str) -> bool {
    matches!(
        action,
        "click"
            | "type"
            | "select"
            | "press_key"
            | "eval_js"
            | "set_value"
            | "key"
            | "menu"
            | "left_click"
            | "right_click"
            | "middle_click"
            | "double_click"
            | "triple_click"
            | "left_click_drag"
    )
}

const HISTORY_LIMIT: usize = 24;

fn timeline_file(dir: &Path, session: &str) -> Option<PathBuf> {
    file(dir, session, "builtin")?;
    Some(dir.join("automation").join(format!("{session}.json")))
}

fn load(path: &Path) -> Result<Vec<Record>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| storage_error()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(storage_error()),
    }
}

/// 供桌面对话展示。读取只包含动作名及状态，不包含工具参数。
pub fn automation_history(dir: &Path, session: &str) -> Result<Vec<Record>, String> {
    let path = timeline_file(dir, session).ok_or_else(storage_error)?;
    load(&path)
}

/// 旧版本每个后端只留下最后一条记录，兼容显示并允许逐条复核。
pub fn automation_checkpoints(paths: &crate::AppPaths, session: &str) -> Result<Vec<Record>, String> {
    let browser = paths.browser_dir();
    let mut history = automation_history(&browser, session)?;
    if crate::browser::session_data::retired_marker(&browser, session).exists() {
        return Ok(history);
    }
    for backend in ["builtin", "chrome", "edge", "computer"] {
        let root = if backend == "computer" { paths.computer_dir() } else { browser.clone() };
        if let Ok(Some(record)) = legacy_record(&root, session, backend)
            && !history.iter().any(|saved| saved.id == record.id)
        {
            history.push(record);
        }
    }
    history.sort_by_key(|record| record.updated_at);
    Ok(history)
}

/// 用户在核对实际结果后确认。只有界面读取的那个版本仍然存在时才写入确认。
pub fn acknowledge_checkpoint(paths: &crate::AppPaths, session: &str, expected: &Record) -> Result<(), String> {
    let browser = paths.browser_dir();
    let path = timeline_file(&browser, session).ok_or_else(storage_error)?;
    let _lock = lock_timeline(&path)?;
    if path.with_extension("retired").exists() {
        return Err(storage_error());
    }
    if expected.id.starts_with("legacy-") {
        let root = if expected.backend == "computer" { paths.computer_dir() } else { browser };
        let mut record = legacy_record(&root, session, &expected.backend)?.ok_or_else(stale_checkpoint)?;
        if mark_reviewed(&mut record, expected)? {
            let file = file(&root, session, &expected.backend).ok_or_else(storage_error)?;
            let data = serde_json::to_vec(&record).map_err(|_| storage_error())?;
            crate::atomic::write_private_atomic(&file, &data).map_err(|_| storage_error())?;
        }
        return Ok(());
    }
    let mut history = load(&path)?;
    let record = history.iter_mut().find(|record| record.id == expected.id).ok_or_else(stale_checkpoint)?;
    if mark_reviewed(record, expected)? {
        write_timeline(&path, &history)?;
    }
    Ok(())
}

fn stale_checkpoint() -> String {
    ::djg_l10n::t!("操作断点已变化，请刷新后再核对。").into()
}

fn mark_reviewed(record: &mut Record, expected: &Record) -> Result<bool, String> {
    if record.id == expected.id && record.reviewed_at.is_some() {
        return Ok(false);
    }
    if record != expected || !record.needs_review() {
        return Err(stale_checkpoint());
    }
    record.reviewed_at = Some(chrono::Utc::now().timestamp());
    Ok(true)
}

pub(crate) fn retire_timeline(path: &Path, marker: &Path) -> std::io::Result<()> {
    let _lock = lock_timeline(path).map_err(std::io::Error::other)?;
    crate::atomic::write_private_atomic(marker, b"")?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(crate) fn reactivate_timeline(path: &Path, marker: &Path) -> std::io::Result<()> {
    let _lock = lock_timeline(path).map_err(std::io::Error::other)?;
    match std::fs::remove_file(marker) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn lock_timeline(path: &Path) -> Result<std::fs::File, String> {
    let parent = path.parent().ok_or_else(storage_error)?;
    std::fs::create_dir_all(parent).map_err(|_| storage_error())?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|_| storage_error())?;
    crate::atomic::lock_with_grace(&lock, std::time::Duration::from_millis(200)).map_err(|_| storage_error())?;
    Ok(lock)
}

fn write_timeline(path: &Path, history: &[Record]) -> Result<(), String> {
    let data = serde_json::to_vec(history).map_err(|_| storage_error())?;
    crate::atomic::write_private_atomic(path, &data).map_err(|_| storage_error())
}

fn trim_history(history: &mut Vec<Record>) {
    while history.len() > HISTORY_LIMIT {
        // 先回收已处理的旧记录，同时保留各后端最近一条，供 recover 查找。
        let has_later =
            |index: usize, record: &Record| history[index + 1..].iter().any(|later| later.backend == record.backend);
        let oldest = history.iter().enumerate().position(|(i, r)| !r.needs_review() && has_later(i, r));
        let superseded = || history.iter().enumerate().position(|(i, r)| has_later(i, r));
        history.remove(oldest.or_else(superseded).unwrap_or(0));
    }
}

fn file(dir: &Path, session: &str, backend: &str) -> Option<PathBuf> {
    if session.is_empty()
        || session.len() > 160
        || !session.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
        || !matches!(backend, "builtin" | "chrome" | "edge" | "computer")
    {
        return None;
    }
    Some(dir.join("recovery").join(format!("{session}-{backend}.json")))
}
fn storage_error() -> String {
    ::djg_l10n::t!("无法更新操作恢复记录，已停止后续步骤。请检查磁盘空间和目录权限，先核对已执行的操作。").into()
}

pub(super) struct Journal {
    path: Option<PathBuf>,
    record: Record,
    targets: Vec<Option<u64>>,
    timeline: Option<PathBuf>,
    cancel: Option<tokio_util::sync::CancellationToken>,
}

impl Journal {
    pub fn for_tool(dir: &Path, backend: &str, steps: &[Value], cx: &ToolContext) -> Self {
        let mut journal = Self::new(dir, &cx.session.id, backend, steps);
        if journal.path.is_some() {
            journal.timeline = timeline_file(dir, &cx.session.id);
            journal.record.run_id = cx.root_run_id;
        }
        journal.cancel = Some(cx.cancel.clone());
        journal
    }

    fn new(dir: &Path, session: &str, backend: &str, steps: &[Value]) -> Self {
        let actions: Vec<_> =
            steps.iter().map(|step| step["action"].as_str().unwrap_or_default().to_ascii_lowercase()).collect();
        // 之后的只读核对不应冲掉上一次中断的位置。
        let track = actions.iter().any(|a| {
            !matches!(
                a.as_str(),
                "list_tabs"
                    | "snapshot"
                    | "screenshot"
                    | "wait_for"
                    | "console_logs"
                    | "download_status"
                    | "resume"
                    | "handoff"
                    | "switch_tab"
                    | "list_windows"
                    | "cursor_position"
                    | "list_apps"
                    | "wait"
                    | "status"
                    | "zoom"
            )
        });
        let path = track.then(|| file(dir, session, backend).unwrap_or_default());
        let targets = steps.iter().map(|v| v["tab_id"].as_u64()).collect();
        Self {
            path,
            targets,
            timeline: None,
            cancel: None,
            record: Record {
                backend: backend.into(),
                id: uuid::Uuid::new_v4().to_string(),
                run_id: None,
                instance: INSTANCE.clone(),
                updated_at: 0,
                actions,
                completed: 0,
                state: String::new(),
                tab_id: None,
                step_tabs: vec![None; steps.len()],
                origin: None,
                reviewed_at: None,
                observation: steps.iter().find_map(|step| step["_observation"].as_str()).map(str::to_owned),
            },
        }
    }

    fn save(&mut self, state: &str) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        if path.as_os_str().is_empty() {
            return Err(storage_error());
        }
        self.record.state = state.into();
        self.record.updated_at = chrono::Utc::now().timestamp();
        if let Some(timeline) = &self.timeline {
            // 执行和人工确认共用文件锁，避免并发覆盖。
            let _lock = lock_timeline(timeline)?;
            if timeline.with_extension("retired").exists() {
                return Err(storage_error());
            }
            let mut history = load(timeline)?;
            if let Some(saved) = history.iter_mut().find(|record| record.id == self.record.id) {
                saved.clone_from(&self.record);
            } else {
                history.push(self.record.clone());
                trim_history(&mut history);
            }
            return write_timeline(timeline, &history);
        }
        let data = serde_json::to_vec(&self.record).map_err(|_| storage_error())?;
        crate::atomic::write_private_atomic(path, &data).map_err(|_| storage_error())
    }

    pub fn set_origin(&mut self, origin: Option<String>) {
        self.record.origin = origin;
    }

    fn results_need_confirmation(&self) -> bool {
        let mut pending = Vec::new();
        for (index, action) in self.record.actions.iter().enumerate().take(self.record.completed) {
            let target = self.record.step_tabs[index];
            if requires_confirmation(action) {
                pending.push(target);
            } else if action == "wait_for" {
                pending.retain(|tab| *tab != target);
            }
        }
        !pending.is_empty()
    }

    pub fn set_step_target(&mut self, index: usize, tab: Option<u64>) {
        self.targets[index] = tab;
    }

    pub async fn step(&mut self, index: usize, action: impl Future<Output = ToolOutput>) -> ToolOutput {
        if self.cancel.as_ref().is_some_and(|token| token.is_cancelled()) {
            return ToolOutput::err(::djg_l10n::t!("任务已中断。"));
        }
        if self.path.is_none() {
            return action.await;
        }
        if self.targets[index].is_some() || matches!(self.record.actions[index].as_str(), "open_tab" | "navigate") {
            self.record.tab_id = self.targets[index];
        }
        self.record.step_tabs[index] = self.targets[index];
        if let Err(e) = self.save("in_flight") {
            return ToolOutput::err(e);
        }
        let mut output = action.await;
        let state = if output.is_error {
            "unconfirmed"
        } else {
            self.record.completed = index + 1;
            if let Ok(result) = serde_json::from_str::<Value>(&output.text)
                && let Some(tab) = result["tab_id"].as_u64()
            {
                self.record.tab_id = Some(tab);
                self.record.step_tabs[index] = Some(tab);
            }
            if self.record.actions[index] == "close_tab" {
                self.record.tab_id = None;
            }
            if self.record.completed != self.record.actions.len() {
                "between_steps"
            } else if self.results_need_confirmation() {
                "dispatched"
            } else {
                "completed"
            }
        };
        if let Err(e) = self.save(state) {
            output.is_error = true;
            output.text.push_str(&format!("\n{e}"));
        }
        if output.is_error {
            output.text.push_str(::djg_l10n::t!(
                "\n请先用 recover 查看操作进度，核对当前结果后再继续。不要重新执行整批操作。"
            ));
        }
        output
    }

    pub fn observation_failed(&mut self) -> Result<(), String> {
        self.save("observation_failed")
    }
}

pub(super) fn recover(
    dir: &Path,
    legacy: &Path,
    session: &str,
    backend: &str,
    checkpoint: Option<&str>,
    current_observation: Option<&str>,
) -> Result<Value, String> {
    if crate::browser::session_data::retired_marker(dir, session).exists() {
        return Err(::djg_l10n::t!("当前对话在此操作环境下没有恢复记录。").into());
    }
    let record = automation_history(dir, session)?
        .into_iter()
        .rev()
        .find(|r| r.backend == backend && checkpoint.is_none_or(|id| id == r.id));
    let record = match record {
        Some(record) => record,
        None => legacy_record(legacy, session, backend)?
            .filter(|record| checkpoint.is_none_or(|id| id == record.id))
            .ok_or_else(|| ::djg_l10n::t!("当前对话在此操作环境下没有恢复记录。").to_string())?,
    };
    render_record(record, backend, current_observation)
}

fn legacy_record(dir: &Path, session: &str, backend: &str) -> Result<Option<Record>, String> {
    let path = file(dir, session, backend).ok_or_else(storage_error)?;
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(storage_error()),
    };
    let mut record: Record = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
    record.backend = backend.to_owned();
    record.id = format!("legacy-{backend}-{}", record.updated_at);
    Ok(Some(record))
}

fn render_record(record: Record, backend: &str, current_observation: Option<&str>) -> Result<Value, String> {
    if record.actions.is_empty()
        || record.actions.len() > 8
        || record.completed > record.actions.len()
        || !matches!(
            record.state.as_str(),
            "in_flight" | "unconfirmed" | "completed" | "between_steps" | "observation_failed" | "dispatched"
        )
    {
        return Err(storage_error());
    }
    let same = record.instance == *INSTANCE;
    let mut review_tabs = Vec::new();
    if same {
        for (index, action) in record.actions.iter().enumerate().take(record.completed) {
            if requires_confirmation(action)
                && let Some(Some(tab)) = record.step_tabs.get(index)
                && !review_tabs.contains(tab)
            {
                review_tabs.push(*tab);
            }
        }
        if let Some(tab) = record.tab_id
            && !review_tabs.contains(&tab)
        {
            review_tabs.push(tab);
        }
    }
    let uncertain = matches!(record.state.as_str(), "in_flight" | "unconfirmed");
    // 后继观测是否可用：这批动作绑定的观测仍是当前有效的那一个，剩余步骤才可以沿用同一份截图/快照。
    let observation_current =
        record.observation.as_ref().is_some_and(|bound| current_observation == Some(bound.as_str()));
    Ok(json!({
        "backend":backend,"checkpoint":record.id,"state":record.state,"updated_at":record.updated_at,
        "actions":record.actions,"completed_steps":record.completed,"reviewed_at":record.reviewed_at,
        "review_step": record.review_step(),
        "first_not_started":(record.completed+usize::from(uncertain)<record.actions.len()).then_some(record.completed+1+usize::from(uncertain)),
        "same_process":same,"tab_id":record.tab_id.filter(|_|same),"review_tabs":review_tabs,
        "observation":record.observation,"observation_current":observation_current,
        "replayed":false,"guidance":"Check the current result before continuing. Never automatically repeat an uncertain step. Use fresh targets and new actions for the remaining work."
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 中断后只记录进度并在重启后丢弃旧标签() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut j = Journal::new(
            &dir,
            "one",
            "chrome",
            &[
                json!({"action":"navigate","url":"https://example.test/private"}),
                json!({"action":"type","text":"sensitive-input"}),
                json!({"action":"click","selector":"#private-button"}),
            ],
        );
        let _ = j.step(0, async { ToolOutput::ok(r#"{"tab_id":42,"url":"https://example.test/private"}"#) }).await;
        let pending = j.step(1, std::future::pending());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(10), pending).await.is_err());
        let progress = recover(&dir, &dir, "one", "chrome", None, None).unwrap();
        assert_eq!(progress["state"], "in_flight");
        assert_eq!(progress["review_step"], 2);
        assert_eq!(progress["first_not_started"], 3);
        assert_eq!(progress["tab_id"], 42);
        assert!(recover(&dir, &dir, "one", "builtin", None, None).is_err());
        assert!(recover(&dir, &dir, "other", "chrome", None, None).is_err());
        assert!(recover(&dir, &dir, "../one", "chrome", None, None).is_err());
        let raw = std::fs::read_to_string(j.path.as_ref().unwrap()).unwrap();
        assert!(!raw.contains("sensitive-input") && !raw.contains("private"));
        j.record.instance = "previous".into();
        j.save("in_flight").unwrap();
        assert_eq!(recover(&dir, &dir, "one", "chrome", None, None).unwrap()["tab_id"], Value::Null);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 电脑操作断点写入失败不发送输入且重新观察不覆盖进度() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::write(&dir, b"file").unwrap();
        let mut journal = Journal::new(&dir, "one", "computer", &[json!({"action":"key","text":"Enter"})]);
        let result = journal.step(0, async { panic!("input must not run") }).await;
        assert!(result.is_error);
        std::fs::remove_file(&dir).unwrap();
        let _ = journal.step(0, async { ToolOutput::err("uncertain") }).await;
        let mut read = Journal::new(&dir, "one", "computer", &[json!({"action":"snapshot"})]);
        let _ = read.step(0, async { ToolOutput::ok("observed") }).await;
        let status = recover(&dir, &dir, "one", "computer", None, None).unwrap();
        assert_eq!(status["actions"], json!(["key"]));
        assert_eq!(status["state"], "unconfirmed");
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn 已核对状态持久化且历史优先保留待核对记录() {
        let paths = crate::AppPaths::at(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        let dir = paths.browser_dir();
        let mut pending = Journal::new(&dir, "one", "chrome", &[json!({"action":"click"})]);
        pending.timeline = timeline_file(&dir, "one");
        let _ = pending.step(0, async { ToolOutput::err("uncertain") }).await;
        let first = automation_history(&dir, "one").unwrap().pop().unwrap();
        for _ in 0..HISTORY_LIMIT + 2 {
            let mut done = Journal::new(&dir, "one", "computer", &[json!({"action":"open_app"})]);
            done.timeline = timeline_file(&dir, "one");
            assert!(!done.step(0, async { ToolOutput::ok("done") }).await.is_error);
        }
        let history = automation_history(&dir, "one").unwrap();
        assert_eq!(history.len(), HISTORY_LIMIT);
        assert_eq!(history.first(), Some(&first));
        let mut stale = first.clone();
        stale.state = "in_flight".into();
        assert!(acknowledge_checkpoint(&paths, "one", &stale).is_err());
        assert!(acknowledge_checkpoint(&paths, "other", &first).is_err());
        acknowledge_checkpoint(&paths, "one", &first).unwrap();
        acknowledge_checkpoint(&paths, "one", &first).unwrap();
        let reviewed = recover(&dir, &dir, "one", "chrome", Some(&first.id), None).unwrap();
        assert_eq!(reviewed["state"], "unconfirmed");
        assert_eq!(reviewed["completed_steps"], 0);
        assert!(reviewed["reviewed_at"].is_number());
        assert!(!automation_history(&dir, "one").unwrap()[0].needs_review());
        std::fs::remove_dir_all(paths.home).unwrap();
    }
    #[tokio::test]
    async fn 旧断点可以从界面复核并在删除会话时清理() {
        let paths = crate::AppPaths::at(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        let browser = paths.browser_dir();
        let computer = paths.computer_dir();
        let mut old = Journal::new(&computer, "one", "computer", &[json!({"action":"key"})]);
        let _ = old.step(0, async { ToolOutput::err("uncertain") }).await;
        let record = automation_checkpoints(&paths, "one").unwrap().pop().unwrap();
        assert!(record.id.starts_with("legacy-computer-"));
        let recovered = recover(&browser, &computer, "one", "computer", Some(&record.id), None).unwrap();
        assert_eq!(recovered["review_step"], 1);
        acknowledge_checkpoint(&paths, "one", &record).unwrap();
        let records = automation_checkpoints(&paths, "one").unwrap();
        assert_eq!(records.len(), 1);
        assert!(!records[0].needs_review());

        crate::browser::session_data::retire(&paths, "one").unwrap();
        assert!(automation_checkpoints(&paths, "one").unwrap().is_empty());
        assert!(!old.path.unwrap().exists());
        assert!(recover(&browser, &computer, "one", "computer", None, None).is_err());
        let mut next = Journal::new(&browser, "one", "chrome", &[json!({"action":"click"})]);
        next.timeline = timeline_file(&browser, "one");
        assert!(next.step(0, async { panic!("retired sessions must not issue input") }).await.is_error);
        crate::browser::session_data::reactivate(&paths, "one").unwrap();
        assert!(!next.step(0, async { ToolOutput::ok("new session") }).await.is_error);
        std::fs::remove_dir_all(paths.home).unwrap();
    }
}
