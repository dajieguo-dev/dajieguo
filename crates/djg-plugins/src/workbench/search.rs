//! 会话消息检索索引：按 `(session_id, seq)` 主键存非子任务会话的用户与助手正文。
//!
//! 查询用 SQLite `LIKE` 的 ASCII 大小写不敏感子串能力做预筛（调用方再用 Rust `to_lowercase` 精确复核），
//! 比逐文件解析 JSONL 再逐条转小写快一到两个数量级，也不受特殊查询字符影响。表名沿用历史的 `session_fts`。

use std::collections::{HashMap, HashSet};

use djg_core::Harness;
use rusqlite::params;

use super::{Workbench, db};

/// 一条事件里可被检索的正文：非系统注入的用户文字、或助手的非空正文（与旧搜索范围一致）。
pub fn indexable_text(event: &djg_core::SessionEvent) -> Option<String> {
    use djg_core::EventKind;
    match &event.kind {
        EventKind::UserMessage { injected: false, parts, .. } => {
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| match p {
                    djg_core::Part::Text { text } if !text.is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        EventKind::AssistantMessage { text, .. } if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

impl Workbench {
    pub fn index_session_message(&self, session_id: &str, seq: u64, body: &str) -> Result<(), String> {
        self.index_session_messages(session_id, &[(seq, body.to_string())])
    }

    /// 一个事务内批量写入某会话的索引行（`INSERT OR REPLACE` 主键幂等覆盖，崩溃重启后重跑不会重复或丢行）。
    pub fn index_session_messages(&self, session_id: &str, rows: &[(u64, String)]) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            let mut stmt = tx
                .prepare("INSERT OR REPLACE INTO session_fts(session_id, seq, body) VALUES (?1, ?2, ?3)")
                .map_err(db)?;
            for (seq, body) in rows {
                stmt.execute(params![session_id, *seq as i64, body]).map_err(db)?;
            }
            Ok(())
        })
    }

    pub fn delete_session_fts(&self, session_id: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("DELETE FROM session_fts WHERE session_id = ?1", [session_id]).map_err(db)?;
            Ok(())
        })
    }

    /// 每个已索引会话当前最大的事件序号，用于启动时只补写新增部分。
    pub fn indexed_max_seq(&self) -> Result<HashMap<String, u64>, String> {
        self.read(|conn| {
            let mut stmt =
                conn.prepare("SELECT session_id, COALESCE(MAX(seq), 0) FROM session_fts GROUP BY session_id")?;
            stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64)))?.collect()
        })
    }

    pub fn indexed_session_ids(&self) -> Result<Vec<String>, String> {
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT DISTINCT session_id FROM session_fts")?;
            stmt.query_map([], |row| row.get::<_, String>(0))?.collect()
        })
    }

    /// 保留原公开方法：按关键词做预筛并返回 `(session_id, seq, snippet)` 列表。
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<(String, u64, String)>, String> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let lower = q.to_lowercase();
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, seq, body FROM session_fts WHERE body LIKE ?1 ESCAPE '\\' \
                 ORDER BY session_id ASC, seq ASC LIMIT ?2",
            )?;
            stmt.query_map(params![format!("%{}%", like_escape(&lower)), limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64, row.get::<_, String>(2)?))
            })?
            .collect()
        })
    }
}

impl djg_core::store::MessageSearch for Workbench {
    fn search_candidates(&self, query_lower: &str, limit: usize) -> Result<Vec<(String, u64, String)>, String> {
        // body LIKE 的 ASCII 大小写不敏感 + 大小写无关文字（中文等）与调用方 `to_lowercase().contains` 一致；
        // 调用方还会对 body 再做一次精确 `contains` 复核，保证绝无假阳性。
        let pattern = format!("%{}%", like_escape(query_lower));
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, seq, body FROM session_fts WHERE body LIKE ?1 ESCAPE '\\' \
                 ORDER BY session_id ASC, seq ASC LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![pattern, limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?.max(0) as u64, row.get::<_, String>(2)?))
            })?;
            mapped.collect()
        })
    }

    fn remove_session(&self, session_id: &str) -> Result<(), String> {
        self.delete_session_fts(session_id)
    }
}

fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// 启动时在记录线程上跑一遍增量回填：只处理 `seq > 已索引最大序号` 的新事件，幂等可重入。
pub fn backfill_session_index(harness: &Harness, workbench: &Workbench) {
    let sessions = harness.list_sessions();
    let valid: HashSet<&str> = sessions.iter().map(|m| m.id.as_str()).collect();
    if let Ok(indexed_ids) = workbench.indexed_session_ids() {
        let stale: Vec<&String> = indexed_ids.iter().filter(|id| !valid.contains(id.as_str())).collect();
        for id in stale {
            let _ = workbench.delete_session_fts(id);
        }
    }
    if sessions.is_empty() {
        return;
    }
    let Ok(max_seqs) = workbench.indexed_max_seq() else { return };
    let mut indexed = 0usize;
    for meta in &sessions {
        if meta.parent.is_some() {
            continue;
        }
        let last_seq = max_seqs.get(&meta.id).copied().unwrap_or(0);
        let mut pending: Vec<(u64, String)> = Vec::new();
        let read_res = harness.read_session(&meta.id, |event| {
            if event.seq > last_seq
                && let Some(body) = indexable_text(event)
            {
                pending.push((event.seq, body));
            }
        });
        if read_res.is_err() {
            continue;
        }
        if !pending.is_empty() {
            match workbench.index_session_messages(&meta.id, &pending) {
                Ok(()) => indexed += pending.len(),
                Err(e) => log::warn!("会话 {} 消息索引写入失败：{e}", meta.id),
            }
        }
    }
    if indexed > 0 {
        log::info!("会话检索索引增量回填完成：{indexed} 条消息");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::MessageSearch as _;

    #[test]
    fn 索引幂等更新与候选查询() {
        let wb = Workbench::in_memory();
        wb.index_session_message("s1", 1, "Hello Rust World").unwrap();
        wb.index_session_message("s1", 2, "中文测试文本").unwrap();
        assert_eq!(wb.indexed_max_seq().unwrap().get("s1").copied(), Some(2));
        let rows = wb.search_candidates("hello rust", 100).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "s1");
        assert_eq!(rows[0].1, 1);
        let cn = wb.search_candidates("中文测试", 100).unwrap();
        assert_eq!(cn.len(), 1);
        // 重复写同一 seq 覆盖而不产生重复行
        wb.index_session_message("s1", 1, "Hello Rust Updated").unwrap();
        assert!(wb.search_candidates("world", 100).unwrap().is_empty());
        let updated = wb.search_candidates("updated", 100).unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].2, "Hello Rust Updated");
        wb.delete_session_fts("s1").unwrap();
        assert!(wb.indexed_max_seq().unwrap().is_empty());
    }

    #[tokio::test]
    async fn 删除最后一个会话后搜索索引和修复备份均彻底清除且重启不残留() {
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("djg-del-search-{}", djg_core::new_id()));
        let paths = crate::paths::AppPaths::at(dir.clone());
        let sessions_dir = paths.sessions_dir();
        let store = Arc::new(crate::store_jsonl::JsonlStore::new(sessions_dir.clone()).unwrap());
        let wb = Workbench::open(&paths);
        let harness =
            Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).message_search(wb.clone()).build();

        let session = harness.new_session(dir.clone()).unwrap();
        let id = session.id.clone();
        session.append(djg_core::EventKind::UserMessage {
            parts: vec![djg_core::Part::text("secret-needle-987654")],
            injected: false,
            queued_id: None,
            model: None,
        });
        session.flush_meta();

        backfill_session_index(&harness, &wb);
        assert_eq!(wb.search_candidates("secret-needle-987654", 10).unwrap().len(), 1);

        // 先做一次修复产生版本备份，并额外放一个旧版固定备份，确认普通删除会一并清理
        harness.repair_session(&id).unwrap();
        let legacy_bak = sessions_dir.join(format!("{id}.jsonl.bak"));
        std::fs::write(&legacy_bak, b"legacy").unwrap();
        assert!(sessions_dir.join(format!("{id}.jsonl.bak.v1")).exists());

        harness.delete_session(&id).unwrap();
        assert!(harness.list_sessions().is_empty());
        assert!(wb.search_candidates("secret-needle-987654", 10).unwrap().is_empty());
        assert!(wb.indexed_session_ids().unwrap().is_empty());
        assert!(!sessions_dir.join(format!("{id}.jsonl.bak.v1")).exists());
        assert!(!legacy_bak.exists());

        // 即使重启前库里残留了孤立索引行且会话列表为空，启动回填也必须清理干净
        wb.index_session_message("orphan-session", 1, "ghost-content-xyz").unwrap();
        assert_eq!(wb.search_candidates("ghost-content-xyz", 10).unwrap().len(), 1);
        backfill_session_index(&harness, &wb);
        assert!(wb.search_candidates("ghost-content-xyz", 10).unwrap().is_empty());
        assert!(wb.indexed_session_ids().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
