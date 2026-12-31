//! 自动化断点仅记录已校验的动作名、步骤位置和标签编号。绝不持久化输入、页面内容或可重放的参数。
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use djg_core::{ToolContext, ToolOutput};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
}

impl Record {
    pub fn needs_review(&self) -> bool {
        self.state != "completed"
    }

    pub fn review_step(&self) -> Option<usize> {
        (matches!(self.state.as_str(), "in_flight" | "unconfirmed") && self.completed < self.actions.len())
            .then_some(self.completed + 1)
    }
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
            let parent = timeline.parent().ok_or_else(storage_error)?;
            std::fs::create_dir_all(parent).map_err(|_| storage_error())?;
            // 多窗口或多个应用实例都要在同一个会话文件内追加，避免覆盖其他工具的断点。
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(timeline.with_extension("lock"))
                .map_err(|_| storage_error())?;
            crate::atomic::lock_with_grace(&lock, std::time::Duration::from_millis(200))
                .map_err(|_| storage_error())?;
            let mut history = load(timeline)?;
            if let Some(saved) = history.iter_mut().find(|record| record.id == self.record.id) {
                saved.clone_from(&self.record);
            } else {
                history.push(self.record.clone());
                if history.len() > HISTORY_LIMIT {
                    history.drain(..history.len() - HISTORY_LIMIT);
                }
            }
            let data = serde_json::to_vec(&history).map_err(|_| storage_error())?;
            return crate::atomic::write_private_atomic(timeline, &data).map_err(|_| storage_error());
        }
        let data = serde_json::to_vec(&self.record).map_err(|_| storage_error())?;
        crate::atomic::write_private_atomic(path, &data).map_err(|_| storage_error())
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
            }
            if self.record.actions[index] == "close_tab" {
                self.record.tab_id = None;
            }
            if self.record.completed == self.record.actions.len() { "completed" } else { "between_steps" }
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
) -> Result<Value, String> {
    let record = automation_history(dir, session)?
        .into_iter()
        .rev()
        .find(|r| r.backend == backend && checkpoint.is_none_or(|id| id == r.id));
    let record = match record {
        Some(record) => record,
        None if checkpoint.is_some() => return Err(::djg_l10n::t!("当前对话在此操作环境下没有恢复记录。").into()),
        None => legacy_record(legacy, session, backend)?,
    };
    render_record(record, backend)
}

fn legacy_record(dir: &Path, session: &str, backend: &str) -> Result<Record, String> {
    let path = file(dir, session, backend).ok_or_else(storage_error)?;
    let bytes = std::fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ::djg_l10n::t!("当前对话在此操作环境下没有恢复记录。").to_string()
        } else {
            storage_error()
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|_| storage_error())
}

fn render_record(record: Record, backend: &str) -> Result<Value, String> {
    if record.actions.is_empty()
        || record.actions.len() > 8
        || record.completed > record.actions.len()
        || !matches!(
            record.state.as_str(),
            "in_flight" | "unconfirmed" | "completed" | "between_steps" | "observation_failed"
        )
    {
        return Err(storage_error());
    }
    let same = record.instance == *INSTANCE;
    let uncertain = matches!(record.state.as_str(), "in_flight" | "unconfirmed");
    Ok(json!({
        "backend":backend,"checkpoint":record.id,"state":record.state,"updated_at":record.updated_at,
        "actions":record.actions,"completed_steps":record.completed,
        "review_step": record.review_step(),
        "first_not_started":(record.completed+usize::from(uncertain)<record.actions.len()).then_some(record.completed+1+usize::from(uncertain)),
        "same_process":same,"tab_id":record.tab_id.filter(|_|same),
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
        let progress = recover(&dir, &dir, "one", "chrome", None).unwrap();
        assert_eq!(progress["state"], "in_flight");
        assert_eq!(progress["review_step"], 2);
        assert_eq!(progress["first_not_started"], 3);
        assert_eq!(progress["tab_id"], 42);
        assert!(recover(&dir, &dir, "one", "builtin", None).is_err());
        assert!(recover(&dir, &dir, "other", "chrome", None).is_err());
        assert!(recover(&dir, &dir, "../one", "chrome", None).is_err());
        let raw = std::fs::read_to_string(j.path.as_ref().unwrap()).unwrap();
        assert!(!raw.contains("sensitive-input") && !raw.contains("private"));
        j.record.instance = "previous".into();
        j.save("in_flight").unwrap();
        assert_eq!(recover(&dir, &dir, "one", "chrome", None).unwrap()["tab_id"], Value::Null);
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
        let status = recover(&dir, &dir, "one", "computer", None).unwrap();
        assert_eq!(status["actions"], json!(["key"]));
        assert_eq!(status["state"], "unconfirmed");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
