//! 工作区相关的 Model 方法：全局任务文件夹、多目录工作区条目、切换与重载。
//! 原位于 `model.rs` 的同一 `impl Model` 中，2026-12-31 平移到子模块。

use std::path::{Path, PathBuf};

use djg_plugins::workbench::workspace::WorkspaceEntry;
use gpui_kit::Context;

use super::{Model, session_activity_time};
use crate::kit;

impl Model {
    /// 全局任务（不属于任何项目的对话）的工作文件夹。
    pub fn global_dir(&self) -> PathBuf {
        self.core.config.default_workspace()
    }

    /// 这个文件夹是不是全局任务的工作文件夹。
    pub fn is_global(&self, path: &Path) -> bool {
        path == self.global_dir()
    }

    pub fn workspace_label(&self, path: &Path) -> Option<&str> {
        self.workspace_entry(path).filter(|entry| entry.enabled || entry.independent).map(|entry| entry.name.as_str())
    }

    pub fn workspace_entries(&self) -> &[WorkspaceEntry] {
        &self.workspaces
    }

    pub fn workspace_entry(&self, path: &Path) -> Option<&WorkspaceEntry> {
        self.workspaces.iter().find(|entry| entry.path == path)
    }

    pub fn is_independent_workspace(&self, path: &Path) -> bool {
        if self.workspace_entry(path).is_some_and(|entry| entry.independent) {
            return true;
        }
        let managed = self.core.paths.home.join("workspace-dirs");
        path.starts_with(&managed)
    }

    pub fn recent_project_paths(&self) -> Vec<PathBuf> {
        self.core
            .config
            .get()
            .ui
            .recent_workspaces
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir() && !self.is_independent_workspace(p))
            .collect()
    }

    /// 面向界面的工作区摘要说明，不暴露内部 `workspace-dirs/<uuid>` 路径。
    pub fn workspace_summary(&self, path: &Path) -> Option<String> {
        let entry = self.workspace_entry(path)?;
        if !entry.enabled && !entry.independent {
            return None;
        }
        if !entry.enabled {
            return Some(::djg_l10n::t!("{}（已归档）", entry.name));
        }
        let mut lines = Vec::new();
        if entry.independent {
            if entry.folders.is_empty() {
                lines.push(::djg_l10n::t!("独立工作区 · 暂未关联目录").to_string());
            } else {
                lines.push(::djg_l10n::t!("独立工作区 · {} 个关联目录", entry.folders.len()));
            }
        } else {
            lines.push(::djg_l10n::t!("主目录：{}", kit::tilde(&entry.path)));
        }
        for folder in entry.folders.iter().take(6) {
            lines.push(format!("· {}", kit::tilde(folder)));
        }
        if entry.folders.len() > 6 {
            lines.push(::djg_l10n::t!("…… 还有 {} 个目录", entry.folders.len() - 6));
        }
        Some(lines.join("\n"))
    }

    /// 删除独立工作区：先归档其会话，再删库记录与 `workspace.md` / 内部目录，保留全部关联目录。
    pub fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let ws = self.core.workbench.workspace_by_id(id)?;
        if !ws.independent {
            return Err(::djg_l10n::t!("项目工作区不支持删除，请改为停用或归档。").into());
        }
        let primary = ws.primary.clone();
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|meta| {
                !meta.is_archived() && self.worktree_homes.get(&meta.id).unwrap_or(&meta.workspace) == &primary
            })
            .map(|meta| meta.id.clone())
            .collect();
        for sid in ids {
            let _ = self.core.harness.archive_session(&sid, true);
            self.views.remove(&sid);
            self.forget_chat(&sid);
        }
        self.core.workbench.delete_workspace(id)?;
        let key = primary.display().to_string();
        self.sidebar_projects.retain(|p| p != &key);
        self.pinned_projects.remove(&key);
        self.project_order.retain(|p| p != &key);
        self.session_order.remove(&key);
        if self.collapsed.remove(&key) {
            self.save_collapsed();
        }
        self.save_sidebar_layout();
        let _ = self.core.config.update(|c| {
            c.ui.recent_workspaces.retain(|p| p != &key);
            if c.ui.last_workspace.as_deref() == Some(key.as_str()) {
                c.ui.last_workspace = None;
            }
        });
        self.refresh_sessions();
        self.reload_workspaces(cx);
        if self.workspace == primary {
            let _ = self.start_global_chat(cx);
        }
        self.save_ui();
        cx.notify();
        Ok(())
    }

    /// 切换到已有对话。空工作区使用它自己的新对话草稿。
    pub fn switch_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let ws = self.core.workbench.workspace_by_id(id)?;
        if !ws.enabled || !ws.primary.is_dir() {
            return Err(::djg_l10n::t!("工作区当前不可打开，请在管理工作区中检查状态。").into());
        }
        self.reload_workspaces(cx);
        if let Some(session) = self
            .sessions
            .iter()
            .filter(|meta| self.group_of(meta) == ws.primary && !meta.is_archived())
            .max_by_key(|meta| session_activity_time(meta))
        {
            let id = session.id.clone();
            self.browse_project(ws.primary, cx);
            self.select(Some(id), cx);
        } else {
            self.set_workspace(ws.primary, cx);
        }
        Ok(())
    }

    /// 文件树和 @ 补全共用同一份目录快照。工具运行时仍会独立核对目录身份。
    pub fn workspace_paths(&self) -> Vec<PathBuf> {
        let mut paths = self.workspace_paths.borrow_mut();
        if paths.first() != Some(&self.workspace) {
            paths.clear();
            paths.push(self.workspace.clone());
            if !self.workspaces.is_empty()
                && !self.is_global(&self.workspace)
                && let Ok(Some(layout)) = self.core.harness.workspace_for_path(&self.workspace)
            {
                paths.extend(layout.linked);
            }
        }
        paths.clone()
    }

    pub fn reload_workspaces(&mut self, cx: &mut Context<Self>) {
        self.workspace_paths.get_mut().clear();
        if let Ok(workspaces) = self.core.workbench.workspaces() {
            self.workspaces = workspaces;
        }
        self.route_cache.borrow_mut().take();
        cx.notify();
    }
}
