//! 自动化断点仅记录已校验的动作名、步骤位置和标签编号。绝不持久化输入、页面内容或可重放的参数。
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use djg_core::ToolOutput;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

static INSTANCE: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

#[derive(Serialize, Deserialize)]
struct Record {
    instance: String,
    updated_at: i64,
    actions: Vec<String>,
    completed: usize,
    state: String,
    tab_id: Option<u64>,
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
}

impl Journal {
    pub fn new(dir: &Path, session: &str, backend: &str, steps: &[Value]) -> Self {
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
            record: Record {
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
        let data = serde_json::to_vec(&self.record).map_err(|_| storage_error())?;
        crate::atomic::write_private_atomic(path, &data).map_err(|_| storage_error())
    }

    pub async fn step(&mut self, index: usize, action: impl Future<Output = ToolOutput>) -> ToolOutput {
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

pub(super) fn recover(dir: &Path, session: &str, backend: &str) -> Result<Value, String> {
    let path = file(dir, session, backend).ok_or_else(storage_error)?;
    let bytes = std::fs::read(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ::djg_l10n::t!("当前对话在此操作环境下没有恢复记录。").to_string()
        } else {
            storage_error()
        }
    })?;
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| storage_error())?;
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
        "backend":backend,"state":record.state,"updated_at":record.updated_at,
        "actions":record.actions,"completed_steps":record.completed,
        "review_step": if uncertain {Some(record.completed+1)}else{None},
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
        let progress = recover(&dir, "one", "chrome").unwrap();
        assert_eq!(progress["state"], "in_flight");
        assert_eq!(progress["review_step"], 2);
        assert_eq!(progress["first_not_started"], 3);
        assert_eq!(progress["tab_id"], 42);
        assert!(recover(&dir, "one", "builtin").is_err());
        assert!(recover(&dir, "other", "chrome").is_err());
        assert!(recover(&dir, "../one", "chrome").is_err());
        let raw = std::fs::read_to_string(j.path.as_ref().unwrap()).unwrap();
        assert!(!raw.contains("sensitive-input") && !raw.contains("private"));
        j.record.instance = "previous".into();
        j.save("in_flight").unwrap();
        assert_eq!(recover(&dir, "one", "chrome").unwrap()["tab_id"], Value::Null);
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
        let status = recover(&dir, "one", "computer").unwrap();
        assert_eq!(status["actions"], json!(["key"]));
        assert_eq!(status["state"], "unconfirmed");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
