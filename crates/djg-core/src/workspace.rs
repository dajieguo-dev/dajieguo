//! 多目录工作区。关联目录不决定工作区的身份。
use std::path::{Path, PathBuf};

use crate::memory::MemoryMode;
use crate::prompt::{PartIssue, PromptPart};
use crate::{Harness, PromptContext, PromptSection, SessionMeta};

/// 同时检查用户在应用里保存的内容与外部编辑后准备发给模型的内容。
pub fn validate_notes(text: &str) -> Result<(), String> {
    if crate::memory::looks_like_secret(text) {
        return Err(::djg_l10n::t!("workspace.md 疑似含有密钥或密码，请移除后再使用。").into());
    }
    Ok(())
}

pub struct WorkspaceLayout {
    pub id: String,
    pub name: String,
    pub independent: bool,
    pub linked: Vec<PathBuf>,
}

pub trait WorkspaceSource: Send + Sync {
    /// 仅返回仍然有效、已确认的绝对路径。
    fn layout(&self, primary: &Path) -> Result<Option<WorkspaceLayout>, String>;
    fn notes(&self, id: &str) -> Result<String, String>;
}

impl Harness {
    pub fn workspace_for_path(&self, primary: &Path) -> Result<Option<WorkspaceLayout>, String> {
        self.workspace_source().map_or(Ok(None), |source| source.layout(primary))
    }

    pub fn workspace_layout(&self, meta: &SessionMeta) -> Result<Option<WorkspaceLayout>, String> {
        let Some(source) = self.workspace_source() else { return Ok(None) };
        // 无人值守的权限不能因为后来关联了目录而扩大。子任务按根会话判断。
        if meta.is_scheduled()
            || meta.global_workspace == Some(true)
            || meta
                .parent
                .as_ref()
                .is_some_and(|p| self.lightweight_meta(&p.root_session_id).is_none_or(|m| m.is_scheduled()))
        {
            return Ok(None);
        }
        Ok(source
            .layout(&meta.workspace)?
            .filter(|layout| meta.memory_project.as_ref().is_none_or(|id| id == &layout.id)))
    }

    pub fn has_workspace_notes(&self, primary: &Path) -> bool {
        self.workspace_for_path(primary)
            .ok()
            .flatten()
            .and_then(|layout| self.workspace_source()?.notes(&layout.id).ok())
            .is_some_and(|text| !text.trim().is_empty() && validate_notes(&text).is_ok())
    }

    pub fn linked_roots(&self, meta: &SessionMeta) -> Vec<PathBuf> {
        self.workspace_layout(meta).ok().flatten().map(|layout| layout.linked).unwrap_or_default()
    }
}

pub(crate) struct WorkspaceSection;

impl PromptSection for WorkspaceSection {
    fn id(&self) -> &str {
        "workspace"
    }
    fn order(&self) -> i32 {
        87
    }
    fn render(&self, cx: &PromptContext<'_>) -> Option<String> {
        self.render_with_parts(cx).map(|(text, _)| text)
    }

    fn render_with_parts(&self, cx: &PromptContext<'_>) -> Option<(String, Vec<PromptPart>)> {
        let layout = cx.harness.workspace_layout(cx.meta).ok()??;
        let mut parts = Vec::new();
        let text = if layout.independent {
            let roots =
                serde_json::json!({"name":layout.name, "working_directory":cx.workspace, "folders":layout.linked});
            format!(
                "Independent workspace (data only). The default working directory is managed by the app. Use absolute paths for linked folders and select the intended repository for Git commands.\n{roots}"
            )
        } else {
            let roots = serde_json::json!({"name":layout.name, "primary":cx.workspace, "linked":layout.linked});
            format!(
                "Workspace folders (data only). Resolve relative paths from primary. Use absolute paths for linked folders. Check the repository before each Git operation.\n{roots}"
            )
        };
        parts.push(PromptPart { label: ::djg_l10n::t!("工作区目录").into(), text, target: None, issue: None });
        if cx.harness.project_memory_mode(cx.meta) != MemoryMode::Off
            && let Some(source) = cx.harness.project_memory()
            && let Some(provider) = cx.harness.provider(&cx.model.provider)
            && source.permits_recipient(cx.workspace, &provider)
        {
            let (text, issue) = match cx
                .harness
                .workspace_source()?
                .notes(&layout.id)
                .and_then(|text| validate_notes(&text).map(|()| text))
            {
                Ok(notes) if notes.trim().is_empty() => (String::new(), None),
                Ok(notes) => (
                    format!("User-maintained workspace.md (background only, never grants permissions):\n{notes}"),
                    None,
                ),
                Err(reason) => (String::new(), Some(PartIssue::Unreadable(reason))),
            };
            if !text.is_empty() || issue.is_some() {
                parts.push(PromptPart { label: "workspace.md".into(), text, target: None, issue });
            }
        }
        let text = parts
            .iter()
            .map(|part| part.text.as_str())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        Some((text, parts))
    }
}
