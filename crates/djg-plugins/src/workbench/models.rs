//! 项目级模型偏好（方案 P06）：每个项目最多一条，记「用哪个服务商的哪个模型」。
//!
//! 只存服务商 id、模型 id、思考强度、上下文上限，以及用户保存时确认过的接收方指纹；
//! 不存 API Key、地址或请求头——这些始终在设置的服务商里。项目的身份是 `project_id`，
//! 文件夹改名、移动之后偏好跟着项目走。

use std::path::Path;

use djg_core::{MIN_CONTEXT_LIMIT, ModelPreference, ModelRef, ProjectModels, ReasoningEffort};
use rusqlite::{OptionalExtension, params};

use super::{Workbench, db, now_ms};

/// 数据库里的一条偏好。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectModel {
    pub project_id: String,
    pub provider_id: String,
    pub model_id: String,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub context_limit: Option<u64>,
    /// 保存时确认过的接收方指纹。
    pub recipient: String,
    pub updated_at: i64,
}

impl ProjectModel {
    pub fn model(&self) -> ModelRef {
        ModelRef::new(self.provider_id.clone(), self.model_id.clone())
    }
}

impl From<ProjectModel> for ModelPreference {
    fn from(row: ProjectModel) -> Self {
        ModelPreference {
            model: row.model(),
            reasoning_effort: row.reasoning_effort,
            context_limit: row.context_limit,
            recipient: row.recipient,
        }
    }
}

fn effort_text(effort: ReasoningEffort) -> &'static str {
    effort.as_str()
}

/// 老版本不认识的取值（以后增加强度档位）当作没选，跟随全局，不让整条偏好作废。
fn effort_from(text: Option<String>) -> Option<ReasoningEffort> {
    let text = text?;
    ReasoningEffort::ALL.into_iter().find(|effort| effort.as_str() == text)
}

impl Workbench {
    pub fn project_model(&self, project_id: &str) -> Result<Option<ProjectModel>, String> {
        self.read(|conn| {
            conn.query_row(
                "SELECT project_id, provider_id, model_id, reasoning_effort, context_limit, recipient, updated_at \
                 FROM project_models WHERE project_id = ?1",
                [project_id],
                |row| {
                    Ok(ProjectModel {
                        project_id: row.get(0)?,
                        provider_id: row.get(1)?,
                        model_id: row.get(2)?,
                        reasoning_effort: effort_from(row.get(3)?),
                        context_limit: row.get::<_, Option<i64>>(4)?.and_then(|n| u64::try_from(n).ok()),
                        recipient: row.get(5)?,
                        updated_at: row.get(6)?,
                    })
                },
            )
            .optional()
        })
    }

    /// 保存（覆盖）一个项目的偏好。`updated_at` 由这里写，调用方给的忽略。
    pub fn set_project_model(&self, row: &ProjectModel) -> Result<(), String> {
        if row.provider_id.trim().is_empty() || row.model_id.trim().is_empty() {
            return Err(::djg_l10n::t!("请先选一个模型。").into());
        }
        if let Some(limit) = row.context_limit
            && limit < MIN_CONTEXT_LIMIT
        {
            return Err(::djg_l10n::t!("上下文上限不能小于 {min} 个 token。"; min: MIN_CONTEXT_LIMIT));
        }
        let limit = row.context_limit.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        self.write(|tx| {
            let known: Option<String> = tx
                .query_row("SELECT project_id FROM projects WHERE project_id = ?1", [&row.project_id], |r| r.get(0))
                .optional()
                .map_err(db)?;
            if known.is_none() {
                return Err(::djg_l10n::t!("没有找到这个项目。").into());
            }
            tx.execute(
                "INSERT INTO project_models \
                 (project_id, provider_id, model_id, reasoning_effort, context_limit, recipient, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(project_id) DO UPDATE SET provider_id = excluded.provider_id, \
                 model_id = excluded.model_id, reasoning_effort = excluded.reasoning_effort, \
                 context_limit = excluded.context_limit, recipient = excluded.recipient, \
                 updated_at = excluded.updated_at",
                params![
                    row.project_id,
                    row.provider_id,
                    row.model_id,
                    row.reasoning_effort.map(effort_text),
                    limit,
                    row.recipient,
                    now_ms()
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// 恢复为跟随全局。本来就没有偏好返回 `false`。
    pub fn clear_project_model(&self, project_id: &str) -> Result<bool, String> {
        self.write(|tx| {
            let removed = tx.execute("DELETE FROM project_models WHERE project_id = ?1", [project_id]).map_err(db)?;
            Ok(removed > 0)
        })
    }
}

impl ProjectModels for Workbench {
    fn preference(&self, workspace: &Path) -> Result<Option<ModelPreference>, String> {
        let project = self.project_for(workspace)?;
        Ok(self.project_model(&project)?.map(ModelPreference::from))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(project_id: &str, provider: &str, model: &str) -> ProjectModel {
        ProjectModel {
            project_id: project_id.into(),
            provider_id: provider.into(),
            model_id: model.into(),
            reasoning_effort: Some(ReasoningEffort::Low),
            context_limit: Some(32_000),
            recipient: "fingerprint".into(),
            updated_at: 0,
        }
    }

    fn dir(wb: &Workbench, name: &str) -> (std::path::PathBuf, String) {
        let path = std::env::temp_dir().join(format!("djg-models-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        let id = wb.project_for(&path).unwrap();
        (path, id)
    }

    #[test]
    fn 偏好可以保存读出覆盖和清除() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "crud");
        assert_eq!(wb.project_model(&id).unwrap(), None);

        wb.set_project_model(&row(&id, "ollama", "llama3")).unwrap();
        let saved = wb.project_model(&id).unwrap().unwrap();
        assert_eq!(saved.model(), ModelRef::new("ollama", "llama3"));
        assert_eq!(saved.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(saved.context_limit, Some(32_000));
        assert!(saved.updated_at > 0, "the time is written by the store");

        let mut again = row(&id, "deepseek", "deepseek-v4-pro");
        again.reasoning_effort = None;
        again.context_limit = None;
        wb.set_project_model(&again).unwrap();
        let saved = wb.project_model(&id).unwrap().unwrap();
        assert_eq!(saved.model(), ModelRef::new("deepseek", "deepseek-v4-pro"));
        assert_eq!((saved.reasoning_effort, saved.context_limit), (None, None), "an optional field can be unset");
        let count: i64 = wb.read(|c| c.query_row("SELECT count(*) FROM project_models", [], |r| r.get(0))).unwrap();
        assert_eq!(count, 1, "one row per project");

        assert!(wb.clear_project_model(&id).unwrap());
        assert_eq!(wb.project_model(&id).unwrap(), None);
        assert!(!wb.clear_project_model(&id).unwrap(), "clearing nothing says so");
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 每个项目各自一条互不影响() {
        let wb = Workbench::in_memory();
        let (path_a, a) = dir(&wb, "a");
        let (path_b, b) = dir(&wb, "b");
        wb.set_project_model(&row(&a, "ollama", "llama3")).unwrap();
        wb.set_project_model(&row(&b, "deepseek", "deepseek-v4-flash")).unwrap();

        assert_eq!(wb.preference(&path_a).unwrap().unwrap().model, ModelRef::new("ollama", "llama3"));
        assert_eq!(wb.preference(&path_b).unwrap().unwrap().model, ModelRef::new("deepseek", "deepseek-v4-flash"));
        wb.clear_project_model(&a).unwrap();
        assert_eq!(wb.preference(&path_a).unwrap(), None);
        assert!(wb.preference(&path_b).unwrap().is_some(), "clearing one project leaves the others");
        // 没登记过的文件夹没有偏好，也不会报错
        let other = std::env::temp_dir().join(format!("djg-models-none-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(wb.preference(&other).unwrap(), None);
        for path in [path_a, path_b, other] {
            std::fs::remove_dir_all(path).ok();
        }
    }

    #[test]
    fn 不合规的偏好被拒绝() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "invalid");
        let mut small = row(&id, "ollama", "llama3");
        small.context_limit = Some(MIN_CONTEXT_LIMIT - 1);
        assert!(wb.set_project_model(&small).is_err(), "a window this small cannot even hold the system prompt");
        small.context_limit = Some(MIN_CONTEXT_LIMIT);
        wb.set_project_model(&small).unwrap();
        assert!(wb.set_project_model(&row(&id, "", "llama3")).is_err());
        assert!(wb.set_project_model(&row(&id, "ollama", " ")).is_err());
        assert_eq!(
            wb.set_project_model(&row("no-such-project", "ollama", "llama3")),
            Err(::djg_l10n::t!("没有找到这个项目。").to_string()),
            "the check says so itself instead of leaving it to a database error"
        );
        assert_eq!(
            wb.project_model(&id).unwrap().unwrap().context_limit,
            Some(MIN_CONTEXT_LIMIT),
            "rejects change nothing"
        );
        std::fs::remove_dir_all(path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn 文件夹移动后偏好跟着项目走() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "moved");
        wb.set_project_model(&row(&id, "ollama", "llama3")).unwrap();
        let moved = path.with_file_name(format!("djg-models-moved-to-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&path, &moved).unwrap();
        assert_eq!(wb.project_for(&moved).unwrap(), id, "the project keeps its identity");
        assert_eq!(wb.preference(&moved).unwrap().unwrap().model, ModelRef::new("ollama", "llama3"));
        std::fs::remove_dir_all(moved).ok();
    }

    #[test]
    fn 库里不认识的思考强度当作没选() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "effort");
        wb.set_project_model(&row(&id, "ollama", "llama3")).unwrap();
        wb.write(|tx| {
            tx.execute("UPDATE project_models SET reasoning_effort = 'ultra'", []).map_err(db)?;
            Ok(())
        })
        .unwrap();
        let saved = wb.project_model(&id).unwrap().unwrap();
        assert_eq!(saved.reasoning_effort, None, "the rest of the preference still applies");
        assert_eq!(saved.model(), ModelRef::new("ollama", "llama3"));
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 库里不存密钥和地址() {
        let wb = Workbench::in_memory();
        let columns: Vec<String> = wb
            .read(|c| {
                c.prepare("SELECT name FROM pragma_table_info('project_models')")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .unwrap();
        for forbidden in ["api_key", "key", "token", "base_url", "url", "headers", "secret"] {
            assert!(
                !columns.iter().any(|name| name.contains(forbidden)),
                "{forbidden} must not be stored: {columns:?}"
            );
        }
    }
}
