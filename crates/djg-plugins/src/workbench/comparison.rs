//! 多模型比较（方案 P08）的记录在工作台状态库里的存取。
//!
//! 一次比较一行：几个用来查找和删除的列，加上整份记录的 JSON（固定下来的输入摘要、每一路候选的回答与用量）。
//! 记录是这次比较唯一的一份：回答不会写进原会话。删除会话时连它的比较记录一起删。

use djg_core::comparison::{ComparisonState, ComparisonStore};
use rusqlite::{OptionalExtension, params};

use super::{Workbench, db};

fn decode(body: &str) -> Result<ComparisonState, String> {
    serde_json::from_str(body).map_err(|e| ::djg_l10n::t!("比较记录读不出来：{e}"; e: e))
}

impl ComparisonStore for Workbench {
    fn save(&self, state: &ComparisonState) -> Result<(), String> {
        let body = serde_json::to_string(state).map_err(|e| e.to_string())?;
        self.write(|tx| {
            tx.execute(
                "INSERT INTO comparisons (comparison_id, session_id, question_seq, created_at, body) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(comparison_id) DO UPDATE SET body = excluded.body",
                params![
                    state.id,
                    state.session,
                    i64::try_from(state.question_seq).unwrap_or(i64::MAX),
                    state.created_at,
                    body
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn load(&self, id: &str) -> Result<Option<ComparisonState>, String> {
        let body: Option<String> = self.read(|conn| {
            conn.query_row("SELECT body FROM comparisons WHERE comparison_id = ?1", [id], |row| row.get(0)).optional()
        })?;
        body.map(|body| decode(&body)).transpose()
    }

    fn list(&self, session: &str, limit: usize) -> Result<Vec<ComparisonState>, String> {
        let bodies: Vec<String> = self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT body FROM comparisons WHERE session_id = ?1 ORDER BY created_at DESC, comparison_id DESC LIMIT ?2",
            )?;
            stmt.query_map(params![session, i64::try_from(limit).unwrap_or(i64::MAX)], |row| row.get(0))?.collect()
        })?;
        // 一条读不出来（比如更新版本写的）不连累别的
        Ok(bodies
            .iter()
            .filter_map(|body| decode(body).inspect_err(|e| log::warn!("跳过一条比较记录：{e}")).ok())
            .collect())
    }

    fn delete_session(&self, session: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("DELETE FROM comparisons WHERE session_id = ?1", [session]).map_err(db)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use djg_core::comparison::{Scope, TargetState, TargetStatus};
    use djg_core::{ModelRef, ReasoningEffort};

    use super::*;

    fn state(id: &str, session: &str, created_at: i64) -> ComparisonState {
        ComparisonState {
            id: id.into(),
            session: session.into(),
            question_seq: 4,
            question: "q".into(),
            scope: Scope::Recent,
            images: false,
            criteria: "short".into(),
            digest: "abc".into(),
            messages: 3,
            tokens: 120,
            attachments: Vec::new(),
            omitted_images: 0,
            local_only: false,
            effort: ReasoningEffort::Low,
            created_at,
            finished_at: None,
            notices: vec!["note".into()],
            targets: vec![TargetState {
                model: ModelRef::new("p", "m"),
                recipient: "r".into(),
                local: false,
                request_id: "req-1".into(),
                status: TargetStatus::Done,
                text: "answer".into(),
                truncated: false,
                failure: None,
                failure_kind: None,
                finish: Some(djg_core::FinishReason::Stop),
                usage: None,
                started_at: Some(1),
                first_ms: Some(10),
                elapsed_ms: Some(20),
            }],
        }
    }

    #[test]
    fn 比较记录存进去再读出来一字不差() {
        let wb = Workbench::in_memory();
        let saved = state("c1", "s1", 100);
        wb.save(&saved).unwrap();
        assert_eq!(wb.load("c1").unwrap(), Some(saved));
        assert_eq!(wb.load("missing").unwrap(), None);
    }

    #[test]
    fn 再存一次是更新_不会多出一条() {
        let wb = Workbench::in_memory();
        let mut saved = state("c1", "s1", 100);
        wb.save(&saved).unwrap();
        saved.targets[0].text = "longer answer".into();
        saved.finished_at = Some(200);
        wb.save(&saved).unwrap();
        let listed = wb.list("s1", 10).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].targets[0].text, "longer answer");
        assert_eq!(listed[0].finished_at, Some(200));
    }

    #[test]
    fn 按会话列出_新的在前_互不相通() {
        let wb = Workbench::in_memory();
        wb.save(&state("old", "s1", 100)).unwrap();
        wb.save(&state("new", "s1", 300)).unwrap();
        wb.save(&state("mid", "s1", 200)).unwrap();
        wb.save(&state("other", "s2", 400)).unwrap();
        let ids: Vec<String> = wb.list("s1", 10).unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["new", "mid", "old"]);
        let ids: Vec<String> = wb.list("s1", 2).unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["new", "mid"], "the limit keeps the newest");
        assert_eq!(wb.list("s2", 10).unwrap().len(), 1);
        assert!(wb.list("nobody", 10).unwrap().is_empty());
    }

    #[test]
    fn 删会话只删它自己的比较记录() {
        let wb = Workbench::in_memory();
        wb.save(&state("a", "s1", 100)).unwrap();
        wb.save(&state("b", "s2", 100)).unwrap();
        wb.delete_session("s1").unwrap();
        assert_eq!(wb.load("a").unwrap(), None);
        assert!(wb.load("b").unwrap().is_some());
    }

    #[test]
    fn 读不出来的那条被跳过_不连累别的() {
        let wb = Workbench::in_memory();
        wb.save(&state("good", "s1", 100)).unwrap();
        wb.write(|tx| {
            tx.execute(
                "INSERT INTO comparisons (comparison_id, session_id, question_seq, created_at, body) \
                 VALUES ('bad', 's1', 1, 200, '{not json')",
                [],
            )
            .map_err(db)?;
            Ok(())
        })
        .unwrap();
        let ids: Vec<String> = wb.list("s1", 10).unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, ["good"]);
        assert!(wb.load("bad").is_err(), "asking for the broken one directly says so");
    }
}
