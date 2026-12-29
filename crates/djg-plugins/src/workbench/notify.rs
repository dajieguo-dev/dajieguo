//! 站内提醒与受控重试的认领。
//!
//! 提醒按「去重键」只收一次：同一次运行同一个原因，不管调度器重启几次、界面刷新几次都只有一条。
//! 提醒只记状态与跳转位置，不保存正文、命令输出，也不保存任何可执行的授权：
//! 审批只在原来的审批卡片上生效。

use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::{Workbench, now_ms};

/// 站内提醒最多留这么多条，更早的自动清掉。
const KEEP: i64 = 500;

/// 提醒的种类：等你审批、运行失败、预算、存储故障、检查组汇总。
pub const KINDS: [&str; 5] = ["approval", "failure", "budget", "storage", "summary"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    pub id: String,
    pub dedupe_key: String,
    /// `approval / failure / budget / storage / summary`
    pub kind: String,
    pub reason_code: Option<String>,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
    pub project_id: Option<String>,
    /// 点开后定位到会话里的哪一条事件。
    pub target_seq: Option<i64>,
    pub title: String,
    pub body: String,
    pub created_at: i64,
    pub read_at: Option<i64>,
}

impl Notification {
    pub fn new(dedupe_key: impl Into<String>, kind: &str, title: impl Into<String>) -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            dedupe_key: dedupe_key.into(),
            kind: kind.to_owned(),
            reason_code: None,
            run_id: None,
            session_id: None,
            project_id: None,
            target_seq: None,
            title: title.into(),
            body: String::new(),
            created_at: now_ms(),
            read_at: None,
        }
    }

    pub fn unread(&self) -> bool {
        self.read_at.is_none()
    }

    /// 用户静音了这一类：照样记下来（日后查得到），但一开始就是已读，不计入未读数，也不会弹系统通知。
    pub fn silenced_by(mut self, muted: &[String]) -> Self {
        if muted.contains(&self.kind) {
            self.read_at = Some(self.created_at);
        }
        self
    }

    /// 审批提醒对应的交互编号：点开提醒时据此判断那个审批还在不在等。
    pub fn interaction_id(&self) -> Option<&str> {
        self.dedupe_key.strip_prefix("approval:")
    }
}

const COLUMNS: &str = "notification_id, dedupe_key, kind, reason_code, run_id, session_id, project_id, target_seq, \
                       title, body, created_at, read_at";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Notification> {
    Ok(Notification {
        id: row.get(0)?,
        dedupe_key: row.get(1)?,
        kind: row.get(2)?,
        reason_code: row.get(3)?,
        run_id: row.get(4)?,
        session_id: row.get(5)?,
        project_id: row.get(6)?,
        target_seq: row.get(7)?,
        title: row.get(8)?,
        body: row.get(9)?,
        created_at: row.get(10)?,
        read_at: row.get(11)?,
    })
}

/// 对一次失败运行的受控重试认领的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryClaim {
    /// 这个操作编号还没用过，可以去发起新的运行。
    Fresh,
    /// 同一个操作编号已经发起过了（重复点击）：返回当时那一次。
    Existing { session_id: Option<String>, new_run: Option<String> },
}

impl Workbench {
    /// 记一条提醒。同一个去重键已经有了就什么也不做，返回 `false`。
    pub fn notify(&self, note: &Notification) -> Result<bool, String> {
        self.write(|tx| insert_notification_tx(tx, note))
    }
}

/// 在调用方已开启的写事务内记一条提醒，确保与预算告警等表原子提交。
pub(crate) fn insert_notification_tx(tx: &rusqlite::Transaction<'_>, note: &Notification) -> Result<bool, String> {
    let changed = tx
        .execute(
            &format!("INSERT OR IGNORE INTO notifications ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)"),
            params![
                note.id,
                note.dedupe_key,
                note.kind,
                note.reason_code,
                note.run_id,
                note.session_id,
                note.project_id,
                note.target_seq,
                note.title,
                note.body,
                note.created_at,
                note.read_at,
            ],
        )
        .map_err(super::db)?;
    if changed > 0 {
        tx.execute(
            "DELETE FROM notifications WHERE notification_id IN \
             (SELECT notification_id FROM notifications ORDER BY created_at DESC, notification_id DESC \
              LIMIT -1 OFFSET ?1)",
            [KEEP],
        )
        .map_err(super::db)?;
    }
    Ok(changed > 0)
}

impl Workbench {
    /// 最近的提醒，新的在前。`kind` 为空表示全部；`unread_only` 只看未读。
    pub fn notifications(
        &self,
        kind: Option<&str>,
        unread_only: bool,
        limit: usize,
    ) -> Result<Vec<Notification>, String> {
        self.read(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM notifications WHERE (?1 IS NULL OR kind = ?1) \
                 AND (?2 = 0 OR read_at IS NULL) ORDER BY created_at DESC, notification_id DESC LIMIT ?3"
            ))?;
            stmt.query_map(params![kind, i64::from(unread_only), limit as i64], read_row)?.collect()
        })
    }

    /// 一次只读连接锁内同时取「总未读数、汇总未读数、最新未读列表」，避免每次事件连拿三次锁跑三遍 SQL。
    pub fn notes_snapshot(&self, limit: usize) -> Result<(u32, u32, Vec<Notification>), String> {
        self.read(|conn| {
            let total =
                conn.query_row("SELECT COUNT(*) FROM notifications WHERE read_at IS NULL", [], |r| r.get::<_, u32>(0))?;
            let summaries = conn.query_row(
                "SELECT COUNT(*) FROM notifications WHERE read_at IS NULL AND kind = 'summary'",
                [],
                |r| r.get::<_, u32>(0),
            )?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM notifications WHERE (?1 IS NULL OR kind = ?1) \
                 AND (?2 = 0 OR read_at IS NULL) ORDER BY created_at DESC, notification_id DESC LIMIT ?3"
            ))?;
            let unread: Vec<Notification> = stmt
                .query_map(params![Option::<&str>::None, 1i64, limit as i64], read_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((total, summaries, unread))
        })
    }

    pub fn unread_notifications(&self) -> Result<u32, String> {
        self.read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM notifications WHERE read_at IS NULL", [], |r| r.get::<_, u32>(0))
        })
    }

    /// 某一种提醒的未读数。
    pub fn unread_notifications_of(&self, kind: &str) -> Result<u32, String> {
        self.read(|conn| {
            conn.query_row("SELECT COUNT(*) FROM notifications WHERE read_at IS NULL AND kind = ?1", [kind], |r| {
                r.get::<_, u32>(0)
            })
        })
    }

    /// 按去重键标为已读。事情已经处理了（例如审批被批准或拒绝），提醒就不用再催。返回改了几条。
    pub fn mark_notification_read_by_key(&self, dedupe_key: &str) -> Result<usize, String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE notifications SET read_at = ?2 WHERE dedupe_key = ?1 AND read_at IS NULL",
                params![dedupe_key, now_ms()],
            )
            .map_err(super::db)
        })
    }

    /// 打开了某个会话：它名下这几种提醒（等你审批、失败、存储）已经看到了，标为已读。
    pub fn mark_session_notifications_read(&self, session_id: &str, kinds: &[&str]) -> Result<usize, String> {
        self.write(|tx| {
            let now = now_ms();
            let mut changed = 0;
            for kind in kinds {
                changed += tx
                    .execute(
                        "UPDATE notifications SET read_at = ?3 WHERE session_id = ?1 AND kind = ?2 AND read_at IS NULL",
                        params![session_id, kind, now],
                    )
                    .map_err(super::db)?;
            }
            Ok(changed)
        })
    }

    pub fn delete_notification(&self, id: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("DELETE FROM notifications WHERE notification_id = ?1", [id]).map_err(super::db)?;
            Ok(())
        })
    }

    /// 清掉已读的提醒，返回清了几条。未读的留着。
    pub fn clear_read_notifications(&self) -> Result<usize, String> {
        self.write(|tx| tx.execute("DELETE FROM notifications WHERE read_at IS NOT NULL", []).map_err(super::db))
    }

    pub fn mark_notifications_read(&self, ids: &[String]) -> Result<(), String> {
        self.write(|tx| {
            let now = now_ms();
            for id in ids {
                tx.execute(
                    "UPDATE notifications SET read_at = ?2 WHERE notification_id = ?1 AND read_at IS NULL",
                    params![id, now],
                )
                .map_err(super::db)?;
            }
            Ok(())
        })
    }

    pub fn mark_all_notifications_read(&self) -> Result<(), String> {
        self.write(|tx| {
            tx.execute("UPDATE notifications SET read_at = ?1 WHERE read_at IS NULL", [now_ms()]).map_err(super::db)?;
            Ok(())
        })
    }

    /// 来源（会话）删除以后，对应的提醒一起清掉。
    pub fn purge_notifications_of_session(&self, session_id: &str) -> Result<usize, String> {
        self.write(|tx| tx.execute("DELETE FROM notifications WHERE session_id = ?1", [session_id]).map_err(super::db))
    }

    /// 为「重试这次失败的运行」认领操作编号。同一个 `(原运行, 操作编号)` 只会成功认领一次，
    /// 重复点击拿到的是第一次发起的那一次运行。
    pub fn claim_retry(&self, original_run: &str, action_id: &str) -> Result<RetryClaim, String> {
        self.write(|tx| {
            let existing: Option<(Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT session_id, new_run FROM retry_actions WHERE original_run = ?1 AND action_id = ?2",
                    params![original_run, action_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(super::db)?;
            if let Some((session_id, new_run)) = existing {
                return Ok(RetryClaim::Existing { session_id, new_run });
            }
            tx.execute(
                "INSERT INTO retry_actions (original_run, action_id, created_at) VALUES (?1, ?2, ?3)",
                params![original_run, action_id, now_ms()],
            )
            .map_err(super::db)?;
            Ok(RetryClaim::Fresh)
        })
    }

    /// 重试真的发起了：记下新运行，后面重复的点击就指向它。
    pub fn finish_retry(
        &self,
        original_run: &str,
        action_id: &str,
        new_run: Option<&str>,
        session_id: &str,
    ) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE retry_actions SET new_run = ?3, session_id = ?4 WHERE original_run = ?1 AND action_id = ?2",
                params![original_run, action_id, new_run, session_id],
            )
            .map_err(super::db)?;
            Ok(())
        })
    }

    /// 认领了却没能发起（预算用尽、目录没了…）：放掉这个操作编号，用户修好条件后可以再点。
    pub fn release_retry(&self, original_run: &str, action_id: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM retry_actions WHERE original_run = ?1 AND action_id = ?2 AND session_id IS NULL",
                params![original_run, action_id],
            )
            .map_err(super::db)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 同一个去重键只收一条提醒() {
        let wb = Workbench::in_memory();
        let mut note = Notification::new("fail:run1:auth", "failure", "web failed");
        note.session_id = Some("s1".into());
        assert!(wb.notify(&note).unwrap());
        let again = Notification::new("fail:run1:auth", "failure", "web failed again");
        assert!(!wb.notify(&again).unwrap(), "same run and reason is one notification");
        assert!(wb.notify(&Notification::new("fail:run1:budget", "failure", "other reason")).unwrap());
        assert_eq!(wb.notifications(None, false, 10).unwrap().len(), 2);
        assert_eq!(wb.unread_notifications().unwrap(), 2);
    }

    #[test]
    fn 已读与筛选与来源删除() {
        let wb = Workbench::in_memory();
        let mut a = Notification::new("a", "failure", "a");
        a.session_id = Some("s1".into());
        let b = Notification::new("b", "summary", "b");
        wb.notify(&a).unwrap();
        wb.notify(&b).unwrap();
        wb.mark_notifications_read(&[a.id.clone()]).unwrap();
        assert_eq!(wb.unread_notifications().unwrap(), 1);
        assert_eq!(wb.notifications(Some("summary"), false, 10).unwrap().len(), 1);
        assert_eq!(wb.notifications(None, true, 10).unwrap()[0].dedupe_key, "b");
        assert_eq!(wb.purge_notifications_of_session("s1").unwrap(), 1);
        assert_eq!(wb.notifications(None, false, 10).unwrap().len(), 1);
        wb.mark_all_notifications_read().unwrap();
        assert_eq!(wb.unread_notifications().unwrap(), 0);
    }

    #[test]
    fn 审批处理后按去重键标已读而打开会话只标看得到的几种() {
        let wb = Workbench::in_memory();
        let mut approval = Notification::new("approval:i1", "approval", "waiting");
        approval.session_id = Some("s1".into());
        let mut failure = Notification::new("failure:r1:auth", "failure", "failed");
        failure.session_id = Some("s1".into());
        let mut budget = Notification::new("budget:day:80", "budget", "80%");
        budget.session_id = Some("s1".into());
        for note in [&approval, &failure, &budget] {
            wb.notify(note).unwrap();
        }
        assert_eq!(approval.interaction_id(), Some("i1"));
        assert_eq!(failure.interaction_id(), None);
        assert_eq!(wb.unread_notifications_of("approval").unwrap(), 1);

        // 审批被处理了：对应的提醒不再催，重复处理没有副作用
        assert_eq!(wb.mark_notification_read_by_key("approval:i1").unwrap(), 1);
        assert_eq!(wb.mark_notification_read_by_key("approval:i1").unwrap(), 0);
        assert_eq!(wb.unread_notifications_of("approval").unwrap(), 0);

        // 打开会话只标它名下指定的几种，预算提醒还要自己看
        assert_eq!(wb.mark_session_notifications_read("s1", &["approval", "failure", "storage"]).unwrap(), 1);
        assert_eq!(wb.unread_notifications().unwrap(), 1);
        assert_eq!(wb.unread_notifications_of("budget").unwrap(), 1);
        assert_eq!(wb.mark_session_notifications_read("other", &["budget"]).unwrap(), 0);
    }

    #[test]
    fn 静音的种类照样记下但一开始就是已读() {
        let wb = Workbench::in_memory();
        let muted = vec!["summary".to_owned()];
        wb.notify(&Notification::new("s1", "summary", "group done").silenced_by(&muted)).unwrap();
        wb.notify(&Notification::new("f1", "failure", "failed").silenced_by(&muted)).unwrap();
        assert_eq!(wb.notifications(None, false, 10).unwrap().len(), 2, "muted notes are still kept");
        assert_eq!(wb.unread_notifications().unwrap(), 1, "only the failure counts as unread");
        assert_eq!(wb.unread_notifications_of("summary").unwrap(), 0);
        assert!(wb.notifications(Some("summary"), false, 10).unwrap()[0].read_at.is_some());
    }

    #[test]
    fn 可以删掉单条也可以清掉已读的() {
        let wb = Workbench::in_memory();
        let a = Notification::new("a", "failure", "a");
        let b = Notification::new("b", "failure", "b");
        let c = Notification::new("c", "summary", "c");
        for note in [&a, &b, &c] {
            wb.notify(note).unwrap();
        }
        wb.delete_notification(&a.id).unwrap();
        assert_eq!(wb.notifications(None, false, 10).unwrap().len(), 2);
        wb.mark_notifications_read(std::slice::from_ref(&b.id)).unwrap();
        assert_eq!(wb.clear_read_notifications().unwrap(), 1);
        let left = wb.notifications(None, false, 10).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].dedupe_key, "c");
    }

    #[test]
    fn 提醒数量有上限且留下最新的() {
        let wb = Workbench::in_memory();
        for i in 0..(KEEP + 20) {
            let mut n = Notification::new(format!("k{i}"), "failure", format!("t{i}"));
            n.created_at = i;
            wb.notify(&n).unwrap();
        }
        let all = wb.notifications(None, false, 1000).unwrap();
        assert_eq!(all.len() as i64, KEEP);
        assert_eq!(all[0].title, format!("t{}", KEEP + 19));
    }

    #[test]
    fn 重试编号只认领一次且重复点击指向同一次运行() {
        let wb = Workbench::in_memory();
        assert_eq!(wb.claim_retry("run1", "click1").unwrap(), RetryClaim::Fresh);
        wb.finish_retry("run1", "click1", Some("run2"), "s2").unwrap();
        assert_eq!(
            wb.claim_retry("run1", "click1").unwrap(),
            RetryClaim::Existing { session_id: Some("s2".into()), new_run: Some("run2".into()) }
        );
        // 另一次点击（新的操作编号）是另一次重试
        assert_eq!(wb.claim_retry("run1", "click2").unwrap(), RetryClaim::Fresh);
        // 没发起成功的认领可以放掉再来
        wb.release_retry("run1", "click2").unwrap();
        assert_eq!(wb.claim_retry("run1", "click2").unwrap(), RetryClaim::Fresh);
        // 已经发起的不能被放掉
        wb.release_retry("run1", "click1").unwrap();
        assert!(matches!(wb.claim_retry("run1", "click1").unwrap(), RetryClaim::Existing { .. }));
    }
}
