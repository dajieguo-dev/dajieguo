//! 项目记忆（方案 P03）在工作台状态库里的存取。
//!
//! 记忆是用户自己写、或者确认过模型草稿的文字，属于一个项目（`project_id`）：文件夹改名、移动之后记忆跟着项目走，
//! 同名的两个项目、同一个项目的不同对话和全局任务之间互不相通。每次改了文字或类型，旧的一版留在历史里；
//! 删除记忆连它的历史一起删。模型提出的只是草稿，放在单独的表里，用户采纳之前不会发给任何人。

use std::path::Path;
use std::sync::Arc;

use djg_core::{
    MAX_DRAFTS, MAX_MEMORIES, Memory, MemoryDraft, MemoryKind, MemoryOrigin, MemoryRevision, ProjectMemory,
    clean_memory_text, new_id,
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::context::project_known;
use super::{Workbench, db, now_ms};
use crate::config::ConfigStore;

const MEMORY_COLUMNS: &str = "memory_id, kind, text, revision, enabled, source_session, source_event, created_at, updated_at, expires_at, preferred";

/// 草稿一行：`draft_id`、`kind`、`text`、来源对话、来源事件、`created_at`。
type DraftRow = (String, String, String, Option<String>, Option<i64>, i64);
type MemoryRow = (String, String, String, i64, i64, Option<String>, Option<i64>, i64, i64, Option<i64>, i64);

fn memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
    ))
}

/// 不认识的类型不能当作没有这条记忆：整份记忆读不出来，请求就不带记忆，面板上说明原因。
fn kind_of(raw: &str) -> Result<MemoryKind, String> {
    MemoryKind::parse(raw)
        .ok_or_else(|| ::djg_l10n::t!("项目记忆里有这个版本不认识的类型「{kind}」，请升级软件。"; kind: raw))
}

fn origin_of(session: Option<String>, event: Option<i64>) -> Option<MemoryOrigin> {
    session.map(|session_id| MemoryOrigin {
        session_id,
        event_seq: event.and_then(|n| u64::try_from(n).ok()).unwrap_or(0),
    })
}

fn memory_of(row: MemoryRow) -> Result<Memory, String> {
    let (id, kind, text, revision, enabled, session, event, created_at, updated_at, expires_at, preferred) = row;
    Ok(Memory {
        id,
        kind: kind_of(&kind)?,
        text,
        revision: u32::try_from(revision).unwrap_or(u32::MAX),
        enabled: enabled != 0,
        preferred: preferred != 0,
        origin: origin_of(session, event),
        created_at,
        updated_at,
        expires_at,
    })
}

fn load_memory(tx: &Transaction<'_>, project_id: &str, id: &str) -> Result<Option<Memory>, String> {
    let row = tx
        .query_row(
            &format!("SELECT {MEMORY_COLUMNS} FROM project_memories WHERE project_id = ?1 AND memory_id = ?2"),
            params![project_id, id],
            memory_row,
        )
        .optional()
        .map_err(db)?;
    row.map(memory_of).transpose()
}

fn count(tx: &Transaction<'_>, table: &str, project_id: &str) -> Result<usize, String> {
    let n: i64 = tx
        .query_row(&format!("SELECT count(*) FROM {table} WHERE project_id = ?1"), [project_id], |r| r.get(0))
        .map_err(db)?;
    Ok(usize::try_from(n).unwrap_or(usize::MAX))
}

fn ensure_room(tx: &Transaction<'_>, project_id: &str) -> Result<(), String> {
    let active: i64 = tx.query_row(
        "SELECT count(*) FROM project_memories WHERE project_id = ?1 AND enabled <> 0 AND (expires_at IS NULL OR expires_at > ?2)",
        params![project_id, now_ms()], |row| row.get(0),
    ).map_err(db)?;
    if active >= MAX_MEMORIES as i64 {
        return Err(::djg_l10n::t!("这个项目的记忆已经满了（最多 {max} 条），请先删除一些旧的。"; max: MAX_MEMORIES));
    }
    Ok(())
}

/// 这段文字已经是一条记忆了（不分大小写）。`except` 是正在改的那一条自己。
fn text_taken(tx: &Transaction<'_>, project_id: &str, text: &str, except: Option<&str>) -> Result<bool, String> {
    let found: Option<String> = tx
        .query_row(
            "SELECT memory_id FROM project_memories \
             WHERE project_id = ?1 AND lower(text) = lower(?2) AND memory_id <> ?3 LIMIT 1",
            params![project_id, text, except.unwrap_or_default()],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?;
    Ok(found.is_some())
}

fn draft_taken(tx: &Transaction<'_>, project_id: &str, text: &str) -> Result<bool, String> {
    let found: Option<String> = tx
        .query_row(
            "SELECT draft_id FROM memory_drafts WHERE project_id = ?1 AND lower(text) = lower(?2) LIMIT 1",
            params![project_id, text],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?;
    Ok(found.is_some())
}

fn insert_memory(tx: &Transaction<'_>, project_id: &str, memory: &Memory) -> Result<(), String> {
    tx.execute(
        &format!(
            "INSERT INTO project_memories (project_id, {MEMORY_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"
        ),
        params![
            project_id,
            memory.id,
            memory.kind.as_str(),
            memory.text,
            memory.revision,
            i64::from(memory.enabled),
            memory.origin.as_ref().map(|o| o.session_id.as_str()),
            memory.origin.as_ref().map(|o| i64::try_from(o.event_seq).unwrap_or(i64::MAX)),
            memory.created_at,
            memory.updated_at,
            memory.expires_at,
            i64::from(memory.preferred),
        ],
    )
    .map_err(db)?;
    Ok(())
}

fn not_found() -> String {
    ::djg_l10n::t!("没有找到这条记忆。").into()
}

fn already_known() -> String {
    ::djg_l10n::t!("已经记过这一条了。").into()
}

fn load_draft(tx: &Transaction<'_>, project_id: &str, id: &str) -> Result<Option<MemoryDraft>, String> {
    let row: Option<DraftRow> = tx
        .query_row(
            "SELECT draft_id, kind, text, source_session, source_event, created_at \
             FROM memory_drafts WHERE project_id = ?1 AND draft_id = ?2",
            params![project_id, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()
        .map_err(db)?;
    row.map(|(id, kind, text, session, event, created_at)| {
        Ok(MemoryDraft { id, kind: kind_of(&kind)?, text, origin: origin_of(session, event), created_at })
    })
    .transpose()
}

impl Workbench {
    pub fn global_preferences(&self) -> Result<Vec<String>, String> {
        self.read(|conn| {
            conn.prepare("SELECT text FROM global_preferences ORDER BY position, memory_id")?
                .query_map([], |row| row.get(0))?
                .collect()
        })
    }

    /// 用户明确保存的个人偏好。整批核验和保存，重复行合成一条。
    pub fn save_global_preferences(&self, lines: &[String]) -> Result<(), String> {
        let mut texts = Vec::new();
        for line in lines {
            let text = clean_memory_text(line)?;
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
        if texts.len() > 20 {
            return Err(::djg_l10n::t!("全局偏好最多 20 条。").into());
        }
        self.write(|tx| {
            let previous: Vec<(String, String)> = tx
                .prepare("SELECT memory_id, text FROM global_preferences")
                .map_err(db)?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(db)?
                .collect::<Result<_, _>>()
                .map_err(db)?;
            for (id, text) in previous {
                if !texts.contains(&text) {
                    tx.execute("DELETE FROM global_preferences WHERE memory_id = ?1", [id]).map_err(db)?;
                }
            }
            for (position, text) in texts.iter().enumerate() {
                tx.execute(
                    "INSERT INTO global_preferences (memory_id, text, position, created_at) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(text) DO UPDATE SET position = excluded.position",
                    params![new_id(), text, position as i64, now_ms()],
                )
                .map_err(db)?;
            }
            Ok(())
        })
    }

    pub fn set_memory_preferred(&self, project: &str, memory: &str, preferred: bool) -> Result<bool, String> {
        self.write(|tx| {
            let changed = tx
                .execute(
                    "UPDATE project_memories SET preferred = ?3 WHERE project_id = ?1 AND memory_id = ?2",
                    params![project, memory, i64::from(preferred)],
                )
                .map_err(db)?;
            Ok(changed > 0)
        })
    }

    /// 项目的全部记忆（含停用和过期的），先记的在前。
    pub fn memories(&self, project_id: &str) -> Result<Vec<Memory>, String> {
        let rows: Vec<MemoryRow> = self.read(|conn| {
            conn.prepare(&format!(
                "SELECT {MEMORY_COLUMNS} FROM project_memories WHERE project_id = ?1 ORDER BY created_at, memory_id"
            ))?
            .query_map([project_id], memory_row)?
            .collect()
        })?;
        rows.into_iter().map(memory_of).collect()
    }

    /// 用户自己写一条记忆。同样的文字不记两次，一个项目最多 `MAX_MEMORIES` 条。
    pub fn add_memory(
        &self,
        project_id: &str,
        kind: MemoryKind,
        text: &str,
        expires_at: Option<i64>,
    ) -> Result<Memory, String> {
        let text = clean_memory_text(text)?;
        self.write(|tx| {
            project_known(tx, project_id)?;
            ensure_room(tx, project_id)?;
            if text_taken(tx, project_id, &text, None)? {
                return Err(already_known());
            }
            let now = now_ms();
            let memory = Memory {
                id: new_id(),
                kind,
                text,
                revision: 1,
                preferred: false,
                enabled: true,
                origin: None,
                created_at: now,
                updated_at: now,
                expires_at,
            };
            insert_memory(tx, project_id, &memory)?;
            Ok(memory)
        })
    }

    /// 纠正一条记忆：改了文字或类型就加一版、旧的一版进历史；只改有效期不加版。
    pub fn update_memory(
        &self,
        project_id: &str,
        id: &str,
        kind: MemoryKind,
        text: &str,
        expires_at: Option<i64>,
    ) -> Result<Memory, String> {
        let text = clean_memory_text(text)?;
        self.write(|tx| {
            let current = load_memory(tx, project_id, id)?.ok_or_else(not_found)?;
            let now = now_ms();
            if current.enabled && current.expired(now) && expires_at.is_none_or(|until| until > now) {
                ensure_room(tx, project_id)?;
            }
            if current.kind != kind || current.text != text {
                if text_taken(tx, project_id, &text, Some(id))? {
                    return Err(already_known());
                }
                tx.execute(
                    "INSERT INTO memory_revisions (memory_id, revision, kind, text, changed_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, current.revision, current.kind.as_str(), current.text, now],
                )
                .map_err(db)?;
                tx.execute(
                    "UPDATE project_memories SET kind = ?3, text = ?4, revision = revision + 1, updated_at = ?5, \
                     expires_at = ?6 WHERE project_id = ?1 AND memory_id = ?2",
                    params![project_id, id, kind.as_str(), text, now, expires_at],
                )
                .map_err(db)?;
            } else if current.expires_at != expires_at {
                tx.execute(
                    "UPDATE project_memories SET updated_at = ?3, expires_at = ?4 \
                     WHERE project_id = ?1 AND memory_id = ?2",
                    params![project_id, id, now, expires_at],
                )
                .map_err(db)?;
            }
            load_memory(tx, project_id, id)?.ok_or_else(not_found)
        })
    }

    /// 停用或重新启用。停用的记忆还留着，只是不再发给模型。本来就没有这一条返回 `false`。
    pub fn set_memory_enabled(&self, project_id: &str, id: &str, enabled: bool) -> Result<bool, String> {
        self.write(|tx| {
            if enabled && let Some(note) = load_memory(tx, project_id, id)?
                && !note.enabled && !note.expired(now_ms()) { ensure_room(tx, project_id)?; }
            let changed = tx
                .execute(
                    "UPDATE project_memories SET enabled = ?3, updated_at = ?4 WHERE project_id = ?1 AND memory_id = ?2",
                    params![project_id, id, i64::from(enabled), now_ms()],
                )
                .map_err(db)?;
            Ok(changed > 0)
        })
    }

    /// 删除一条记忆和它的全部历史版本。本来就没有这一条返回 `false`。
    pub fn delete_memory(&self, project_id: &str, id: &str) -> Result<bool, String> {
        self.write(|tx| {
            if load_memory(tx, project_id, id)?.is_none() {
                return Ok(false);
            }
            tx.execute("DELETE FROM memory_revisions WHERE memory_id = ?1", [id]).map_err(db)?;
            tx.execute(
                "DELETE FROM project_memories WHERE project_id = ?1 AND memory_id = ?2",
                params![project_id, id],
            )
            .map_err(db)?;
            Ok(true)
        })
    }

    /// 一条记忆被改写之前的各个版本，最近的在前（不含现在的这一版）。
    pub fn memory_history(&self, project_id: &str, id: &str) -> Result<Vec<MemoryRevision>, String> {
        let rows: Vec<(i64, String, String, i64)> = self.read(|conn| {
            conn.prepare(
                "SELECT r.revision, r.kind, r.text, r.changed_at FROM memory_revisions r \
                 JOIN project_memories m ON m.memory_id = r.memory_id \
                 WHERE m.project_id = ?1 AND r.memory_id = ?2 ORDER BY r.revision DESC",
            )?
            .query_map(params![project_id, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect()
        })?;
        rows.into_iter()
            .map(|(revision, kind, text, replaced_at)| {
                Ok(MemoryRevision {
                    revision: u32::try_from(revision).unwrap_or(u32::MAX),
                    kind: kind_of(&kind)?,
                    text,
                    replaced_at,
                })
            })
            .collect()
    }

    /// 模型提出、还在等用户确认的草稿，先提的在前。
    pub fn memory_drafts(&self, project_id: &str) -> Result<Vec<MemoryDraft>, String> {
        let rows: Vec<DraftRow> = self.read(|conn| {
            conn.prepare(
                "SELECT draft_id, kind, text, source_session, source_event, created_at \
                 FROM memory_drafts WHERE project_id = ?1 ORDER BY created_at, draft_id",
            )?
            .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect()
        })?;
        rows.into_iter()
            .map(|(id, kind, text, session, event, created_at)| {
                Ok(MemoryDraft { id, kind: kind_of(&kind)?, text, origin: origin_of(session, event), created_at })
            })
            .collect()
    }

    /// 存一条模型提出的草稿。同样的内容已经记过、或已经在等确认，返回 `None`；
    /// 待确认的草稿满了、记忆满了就拒绝：模型不能用草稿淹没用户。
    pub fn add_memory_draft(
        &self,
        project_id: &str,
        kind: MemoryKind,
        text: &str,
        origin: Option<MemoryOrigin>,
    ) -> Result<Option<MemoryDraft>, String> {
        let text = clean_memory_text(text)?;
        self.write(|tx| {
            project_known(tx, project_id)?;
            tx.execute("DELETE FROM memory_drafts WHERE project_id = ?1 AND created_at < ?2",
                params![project_id, now_ms() - 14 * 24 * 3600 * 1000_i64]).map_err(db)?;
            if text_taken(tx, project_id, &text, None)? || draft_taken(tx, project_id, &text)? {
                return Ok(None);
            }
            if count(tx, "memory_drafts", project_id)? >= MAX_DRAFTS {
                return Err(::djg_l10n::t!(
                    "已经有 {max} 条记忆草稿在等用户确认，请等用户处理之后再提。";
                    max: MAX_DRAFTS
                ));
            }
            ensure_room(tx, project_id)?;
            let draft = MemoryDraft { id: new_id(), kind, text, origin, created_at: now_ms() };
            tx.execute(
                "INSERT INTO memory_drafts (draft_id, project_id, kind, text, source_session, source_event, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    draft.id,
                    project_id,
                    draft.kind.as_str(),
                    draft.text,
                    draft.origin.as_ref().map(|o| o.session_id.as_str()),
                    draft.origin.as_ref().map(|o| i64::try_from(o.event_seq).unwrap_or(i64::MAX)),
                    draft.created_at
                ],
            )
            .map_err(db)?;
            Ok(Some(draft))
        })
    }

    /// 用户采纳一条草稿：可以先改类型、文字和有效期。草稿换成一条记忆，来源（哪次对话的哪个事件）保留。
    /// 失败时草稿原样留着。
    pub fn accept_memory_draft(
        &self,
        project_id: &str,
        draft_id: &str,
        kind: MemoryKind,
        text: &str,
        expires_at: Option<i64>,
    ) -> Result<Memory, String> {
        let text = clean_memory_text(text)?;
        self.write(|tx| {
            let draft = load_draft(tx, project_id, draft_id)?
                .ok_or_else(|| ::djg_l10n::t!("这条建议已经不在了。").to_string())?;
            ensure_room(tx, project_id)?;
            if text_taken(tx, project_id, &text, None)? {
                return Err(already_known());
            }
            let now = now_ms();
            let memory = Memory {
                id: new_id(),
                kind,
                text,
                revision: 1,
                preferred: false,
                enabled: true,
                origin: draft.origin,
                created_at: now,
                updated_at: now,
                expires_at,
            };
            insert_memory(tx, project_id, &memory)?;
            tx.execute("DELETE FROM memory_drafts WHERE draft_id = ?1", [draft_id]).map_err(db)?;
            Ok(memory)
        })
    }

    /// 只在用户明确选择后追加到 workspace.md，避免同一条同时进入两套记忆。
    pub fn accept_workspace_draft(&self, project: &str, id: &str) -> Result<(), String> {
        use djg_core::workspace::WorkspaceSource;
        self.write(|tx| {
            let draft =
                load_draft(tx, project, id)?.ok_or_else(|| ::djg_l10n::t!("这条建议已经不在了。").to_string())?;
            let updated = tx
                .execute("UPDATE workspaces SET revision=revision+1 WHERE project_id=?1 AND enabled=1", [project])
                .map_err(db)?;
            if updated == 0 {
                return Err(::djg_l10n::t!("请先启用多目录工作区。").into());
            }
            let text = clean_memory_text(&draft.text)?;
            let before = self.notes(project)?;
            let line = format!("- {text}");
            if before.lines().any(|old| old.trim() == line) {
                return Err(already_known());
            }
            let separator = if before.is_empty() || before.ends_with('\n') { "" } else { "\n" };
            let after = format!("{before}{separator}{line}\n");
            tx.execute("DELETE FROM memory_drafts WHERE project_id=?1 AND draft_id=?2", params![project, id])
                .map_err(db)?;
            self.write_workspace_notes(project, &before, &after)
        })
    }

    /// 丢弃一条草稿。本来就没有这一条返回 `false`。
    pub fn discard_memory_draft(&self, project_id: &str, draft_id: &str) -> Result<bool, String> {
        self.write(|tx| {
            let removed = tx
                .execute(
                    "DELETE FROM memory_drafts WHERE project_id = ?1 AND draft_id = ?2",
                    params![project_id, draft_id],
                )
                .map_err(db)?;
            Ok(removed > 0)
        })
    }
}

/// 引擎用的项目记忆来源：状态库，加上「全局任务没有项目」的判断（全局任务的工作文件夹由设置决定）。
pub struct ProjectMemorySource {
    workbench: Arc<Workbench>,
    config: Arc<ConfigStore>,
}

impl ProjectMemorySource {
    pub fn new(workbench: Arc<Workbench>, config: Arc<ConfigStore>) -> Self {
        Self { workbench, config }
    }
}

impl ProjectMemory for ProjectMemorySource {
    fn applies(&self, workspace: &Path) -> bool {
        super::project::canonical(workspace) != super::project::canonical(&self.config.default_workspace())
    }

    fn project_id(&self, workspace: &Path) -> Result<Option<String>, String> {
        self.applies(workspace).then(|| self.workbench.project_for(workspace)).transpose()
    }

    fn mode(&self, workspace: &Path) -> djg_core::memory::MemoryMode {
        let config = self.config.get();
        self.project_id(workspace)
            .ok()
            .flatten()
            .and_then(|id| config.memory.projects.get(&id)?.mode)
            .unwrap_or(config.memory.project_default)
    }

    fn permits_recipient(&self, workspace: &Path, recipient: &djg_core::ProviderConfig) -> bool {
        let Ok(project) = self.project_id(workspace) else { return false };
        let config = self.config.get();
        project.and_then(|id| config.memory.projects.get(&id)).is_none_or(|settings| {
            (!settings.local_only || recipient.local)
                && (settings.allowed_providers.is_empty() || settings.allowed_providers.contains(&recipient.id))
        })
    }

    fn global_preferences(&self, project: Option<&str>, provider: &djg_core::ProviderConfig) -> Vec<String> {
        let config = self.config.get();
        if !config.memory.global_enabled
            || (!provider.local && !config.memory.global_cloud)
            || project.and_then(|id| config.memory.projects.get(id)).is_some_and(|p| p.exclude_global)
        {
            return Vec::new();
        }
        self.workbench.global_preferences().unwrap_or_default()
    }

    fn save_explicit(
        &self,
        workspace: &Path,
        kind: MemoryKind,
        text: &str,
        origin: Option<MemoryOrigin>,
    ) -> Result<bool, String> {
        let Some(id) = self.project_id(workspace)? else { return Ok(false) };
        self.workbench.write(|tx| {
            if text_taken(tx, &id, text, None)? {
                return Ok(false);
            }
            ensure_room(tx, &id)?;
            let now = now_ms();
            insert_memory(
                tx,
                &id,
                &Memory {
                    id: new_id(),
                    kind,
                    text: clean_memory_text(text)?,
                    revision: 1,
                    preferred: false,
                    enabled: true,
                    origin,
                    created_at: now,
                    updated_at: now,
                    expires_at: Some(now + 30 * 24 * 3600 * 1000),
                },
            )?;
            Ok(true)
        })
    }

    fn memories(&self, workspace: &Path) -> Result<Vec<Memory>, String> {
        if !self.applies(workspace) {
            return Ok(Vec::new());
        }
        let project = self.workbench.project_for(workspace)?;
        self.workbench.memories(&project)
    }

    fn propose(
        &self,
        workspace: &Path,
        kind: MemoryKind,
        text: &str,
        origin: Option<MemoryOrigin>,
    ) -> Result<Option<MemoryDraft>, String> {
        if !self.applies(workspace) {
            return Err(::djg_l10n::t!("全局任务不属于任何项目，不能记项目记忆。").into());
        }
        let project = self.workbench.project_for(workspace)?;
        self.workbench.add_memory_draft(&project, kind, text, origin)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::paths::AppPaths;

    fn dir(wb: &Workbench, name: &str) -> (PathBuf, String) {
        let path = std::env::temp_dir().join(format!("djg-memory-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        let id = wb.project_for(&path).unwrap();
        (path, id)
    }

    fn texts(wb: &Workbench, project: &str) -> Vec<String> {
        wb.memories(project).unwrap().into_iter().map(|m| m.text).collect()
    }

    #[test]
    fn 全局偏好单独存储并在整批核验后才替换() {
        let wb = Workbench::in_memory();
        let project = dir(&wb, "global");
        wb.save_global_preferences(&["Prefer short replies".into(), "Prefer short replies".into()]).unwrap();
        assert_eq!(wb.global_preferences().unwrap(), vec!["Prefer short replies"]);
        assert!(wb.save_global_preferences(&["".into()]).is_err());
        assert_eq!(wb.global_preferences().unwrap(), vec!["Prefer short replies"]);
        assert!(wb.memories(&project.1).unwrap().is_empty());
        wb.save_global_preferences(&[]).unwrap();
        assert!(wb.global_preferences().unwrap().is_empty());
        std::fs::remove_dir_all(project.0).unwrap();
    }

    #[test]
    fn 记忆可以添加读出纠正停用和删除() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "crud");
        assert!(wb.memories(&project).unwrap().is_empty());

        let first = wb.add_memory(&project, MemoryKind::Convention, "  用 pnpm，\n不用 npm  ", None).unwrap();
        assert_eq!(
            (first.kind, first.text.as_str(), first.revision),
            (MemoryKind::Convention, "用 pnpm， 不用 npm", 1)
        );
        assert!(first.enabled && first.origin.is_none() && first.expires_at.is_none());
        let second = wb.add_memory(&project, MemoryKind::Decision, "不引入 ORM", Some(i64::MAX)).unwrap();
        assert_eq!(texts(&wb, &project), vec!["用 pnpm， 不用 npm", "不引入 ORM"], "oldest first");
        assert_eq!(second.expires_at, Some(i64::MAX));

        // 纠正：加一版，旧的一版进历史
        let fixed = wb.update_memory(&project, &first.id, MemoryKind::Convention, "前端用 pnpm", None).unwrap();
        assert_eq!((fixed.revision, fixed.text.as_str()), (2, "前端用 pnpm"));
        assert_eq!(fixed.created_at, first.created_at, "a correction does not make the memory new");
        let again = wb.update_memory(&project, &first.id, MemoryKind::Fact, "前端用 pnpm", None).unwrap();
        assert_eq!((again.revision, again.kind), (3, MemoryKind::Fact), "changing only the type is a new revision too");
        let history = wb.memory_history(&project, &first.id).unwrap();
        assert_eq!(
            history.iter().map(|r| (r.revision, r.kind, r.text.as_str())).collect::<Vec<_>>(),
            vec![(2, MemoryKind::Convention, "前端用 pnpm"), (1, MemoryKind::Convention, "用 pnpm， 不用 npm")],
            "newest replaced version first, the current one is not part of the history"
        );
        // 只改有效期不加版
        let expiring = wb.update_memory(&project, &first.id, MemoryKind::Fact, "前端用 pnpm", Some(5)).unwrap();
        assert_eq!((expiring.revision, expiring.expires_at), (3, Some(5)));
        assert_eq!(wb.memory_history(&project, &first.id).unwrap().len(), 2);

        // 停用和启用
        assert!(wb.set_memory_enabled(&project, &first.id, false).unwrap());
        assert!(!wb.memories(&project).unwrap()[0].enabled);
        assert!(wb.set_memory_enabled(&project, &first.id, true).unwrap());
        assert!(wb.memories(&project).unwrap()[0].enabled);
        assert!(!wb.set_memory_enabled(&project, "no-such", false).unwrap());

        // 删除连历史一起删
        assert!(wb.delete_memory(&project, &first.id).unwrap());
        assert_eq!(texts(&wb, &project), vec!["不引入 ORM"]);
        assert!(wb.memory_history(&project, &first.id).unwrap().is_empty());
        let leftover: i64 =
            wb.read(|c| c.query_row("SELECT count(*) FROM memory_revisions", [], |r| r.get(0))).unwrap();
        assert_eq!(leftover, 0, "deleting a memory deletes its old versions too");
        assert!(!wb.delete_memory(&project, &first.id).unwrap());
    }

    #[test]
    fn 同名项目和别的项目的记忆互不相通() {
        let wb = Workbench::in_memory();
        let base = std::env::temp_dir().join(format!("djg-memory-same-{}", uuid::Uuid::new_v4()));
        let (a, b) = (base.join("one/app"), base.join("two/app"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let (pa, pb) = (wb.project_for(&a).unwrap(), wb.project_for(&b).unwrap());
        assert_ne!(pa, pb, "two folders with the same name are two projects");

        let mine = wb.add_memory(&pa, MemoryKind::Fact, "only in A", None).unwrap();
        assert_eq!(texts(&wb, &pa), vec!["only in A"]);
        assert!(wb.memories(&pb).unwrap().is_empty());

        // 拿着别的项目的 id 改不了、删不了、停不了
        assert!(wb.update_memory(&pb, &mine.id, MemoryKind::Fact, "hijacked", None).is_err());
        assert!(!wb.delete_memory(&pb, &mine.id).unwrap());
        assert!(!wb.set_memory_enabled(&pb, &mine.id, false).unwrap());
        assert!(wb.memory_history(&pb, &mine.id).unwrap().is_empty());
        assert_eq!(texts(&wb, &pa), vec!["only in A"]);
        assert!(wb.memories(&pa).unwrap()[0].enabled);

        // 同样的文字在另一个项目里是另一条
        wb.add_memory(&pb, MemoryKind::Fact, "only in A", None).unwrap();
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn 写不对的记忆存不进去_库里原样不动() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "invalid");
        let ok = wb.add_memory(&project, MemoryKind::Fact, "Keep Me", None).unwrap();

        assert!(wb.add_memory(&project, MemoryKind::Fact, "   ", None).is_err());
        assert!(wb.add_memory(&project, MemoryKind::Fact, "password: hunter2hunter2", None).is_err());
        assert!(wb.add_memory(&project, MemoryKind::Fact, &"字".repeat(1000), None).is_err());
        assert!(wb.add_memory("no-such-project", MemoryKind::Fact, "text", None).is_err());
        assert!(wb.add_memory(&project, MemoryKind::Fact, "keep me", None).is_err(), "the same text, any case");
        assert!(
            wb.update_memory(&project, &ok.id, MemoryKind::Fact, concat!("token=", "abcdefgh12345"), None).is_err()
        );
        assert!(wb.update_memory(&project, "no-such", MemoryKind::Fact, "text", None).is_err());
        let other = wb.add_memory(&project, MemoryKind::Fact, "Other", None).unwrap();
        assert!(wb.update_memory(&project, &other.id, MemoryKind::Fact, "KEEP ME", None).is_err());

        assert_eq!(texts(&wb, &project), vec!["Keep Me", "Other"]);
        assert!(wb.memory_history(&project, &ok.id).unwrap().is_empty(), "a refused edit leaves no revision behind");
    }

    #[test]
    fn 一个项目的记忆有条数上限() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "cap");
        for i in 0..MAX_MEMORIES {
            wb.add_memory(&project, MemoryKind::Fact, &format!("note {i}"), None).unwrap();
        }
        assert!(wb.add_memory(&project, MemoryKind::Fact, "one too many", None).is_err());
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "a draft too many", None).is_err());
        assert_eq!(wb.memories(&project).unwrap().len(), MAX_MEMORIES);
        // 删掉一条就又能记
        let first = wb.memories(&project).unwrap().remove(0);
        wb.delete_memory(&project, &first.id).unwrap();
        wb.add_memory(&project, MemoryKind::Fact, "one more", None).unwrap();
    }

    #[test]
    fn 草稿要采纳才成为记忆_来源保留_可以先改() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "draft");
        let origin = MemoryOrigin { session_id: "session-1".into(), event_seq: 42 };

        let draft = wb
            .add_memory_draft(&project, MemoryKind::Convention, "提交信息用中文", Some(origin.clone()))
            .unwrap()
            .expect("a new suggestion");
        assert!(wb.memories(&project).unwrap().is_empty(), "a draft is not a memory");
        assert_eq!(wb.memory_drafts(&project).unwrap(), vec![draft.clone()]);

        // 同样的内容不重复提
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "提交信息用中文", None).unwrap().is_none());
        assert_eq!(wb.memory_drafts(&project).unwrap().len(), 1);

        let memory =
            wb.accept_memory_draft(&project, &draft.id, MemoryKind::Decision, "提交信息一律用中文", Some(9)).unwrap();
        assert_eq!(
            (memory.kind, memory.text.as_str(), memory.expires_at),
            (MemoryKind::Decision, "提交信息一律用中文", Some(9))
        );
        assert_eq!(memory.origin, Some(origin), "the conversation it came from is kept");
        assert!(wb.memory_drafts(&project).unwrap().is_empty());
        assert_eq!(wb.memories(&project).unwrap(), vec![memory]);
        // 已经记过的，不会再被提出来
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "提交信息一律用中文", None).unwrap().is_none());
        // 采纳过的草稿不能再采纳一次
        assert!(wb.accept_memory_draft(&project, &draft.id, MemoryKind::Fact, "x", None).is_err());
    }

    #[test]
    fn 采纳失败时草稿还在_丢弃只影响自己的项目() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "accept-fail");
        let (_, other) = dir(&wb, "accept-other");
        wb.add_memory(&project, MemoryKind::Fact, "taken", None).unwrap();
        let draft = wb.add_memory_draft(&project, MemoryKind::Fact, "draft", None).unwrap().unwrap();

        assert!(wb.accept_memory_draft(&project, &draft.id, MemoryKind::Fact, "Taken", None).is_err());
        assert!(
            wb.accept_memory_draft(
                &project,
                &draft.id,
                MemoryKind::Fact,
                concat!("sk-", "abcdefghijklmnopqrstuvwx"),
                None
            )
            .is_err()
        );
        assert!(wb.accept_memory_draft(&other, &draft.id, MemoryKind::Fact, "draft", None).is_err(), "not their draft");
        assert_eq!(wb.memory_drafts(&project).unwrap().len(), 1, "a failed accept keeps the draft");
        assert_eq!(wb.memories(&project).unwrap().len(), 1);

        assert!(!wb.discard_memory_draft(&other, &draft.id).unwrap());
        assert_eq!(wb.memory_drafts(&project).unwrap().len(), 1);
        assert!(wb.discard_memory_draft(&project, &draft.id).unwrap());
        assert!(wb.memory_drafts(&project).unwrap().is_empty());
        assert!(!wb.discard_memory_draft(&project, &draft.id).unwrap());
    }

    #[test]
    fn 待确认的草稿有上限() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "draft-cap");
        for i in 0..MAX_DRAFTS {
            wb.add_memory_draft(&project, MemoryKind::Fact, &format!("suggestion {i}"), None).unwrap().unwrap();
        }
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "suggestion extra", None).is_err());
        // 重复的不算新提，也不占名额
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "suggestion 0", None).unwrap().is_none());
        let first = wb.memory_drafts(&project).unwrap().remove(0);
        wb.discard_memory_draft(&project, &first.id).unwrap();
        assert!(wb.add_memory_draft(&project, MemoryKind::Fact, "suggestion extra", None).unwrap().is_some());
    }

    #[test]
    fn 不认识的类型让整份记忆读不出来而不是悄悄少一条() {
        let wb = Workbench::in_memory();
        let (_, project) = dir(&wb, "unknown-kind");
        wb.add_memory(&project, MemoryKind::Fact, "fine", None).unwrap();
        wb.write(|tx| {
            tx.execute(
                "INSERT INTO project_memories (memory_id, project_id, kind, text, created_at, updated_at) \
                 VALUES ('future', ?1, 'from_the_future', 'text', 1, 1)",
                [&project],
            )
            .map_err(db)?;
            Ok(())
        })
        .unwrap();
        assert!(wb.memories(&project).is_err());
    }

    #[test]
    fn 全局任务没有项目记忆() {
        let base = std::env::temp_dir().join(format!("djg-memory-global-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::at(base.join("data"));
        paths.ensure().unwrap();
        let config = ConfigStore::open(paths);
        let wb = Workbench::in_memory();
        let source = ProjectMemorySource::new(wb.clone(), config.clone());

        let global = config.ensure_default_workspace().unwrap();
        let (project_dir, project) = dir(&wb, "not-global");
        wb.add_memory(&project, MemoryKind::Fact, "project note", None).unwrap();
        // 全局任务的工作文件夹（即使库里有人给它建了项目）没有记忆，也不接受草稿
        let global_project = wb.project_for(&global).unwrap();
        wb.add_memory(&global_project, MemoryKind::Fact, "stray note", None).unwrap();
        assert!(!source.applies(&global) && source.applies(&project_dir));
        assert!(source.memories(&global).unwrap().is_empty());
        assert!(source.propose(&global, MemoryKind::Fact, "from a global task", None).is_err());

        assert_eq!(source.memories(&project_dir).unwrap().len(), 1);
        let draft = source.propose(&project_dir, MemoryKind::Fact, "proposed", None).unwrap().unwrap();
        assert_eq!(wb.memory_drafts(&project).unwrap(), vec![draft]);
        std::fs::remove_dir_all(base).ok();
    }
}
