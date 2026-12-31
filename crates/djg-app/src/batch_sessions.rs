//! 批量会话管理的纯状态逻辑（选择集合、结果计数汇总）与批量附件清理执行辅助。

use std::collections::{BTreeSet, HashSet};

use djg_plugins::storage::{self, CleanupPlan, Kind, SessionUsage};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchSelection {
    ids: BTreeSet<String>,
}

impl BatchSelection {
    pub fn toggle(&mut self, id: &str) -> bool {
        if self.ids.remove(id) {
            false
        } else {
            self.ids.insert(id.to_owned());
            true
        }
    }

    #[cfg(test)]
    pub fn set(&mut self, id: &str, selected: bool) {
        if selected {
            self.ids.insert(id.to_owned());
        } else {
            self.ids.remove(id);
        }
    }

    pub fn select_all<'a>(&mut self, all: impl IntoIterator<Item = &'a str>) {
        self.ids.extend(all.into_iter().map(str::to_owned));
    }

    pub fn clear(&mut self) {
        self.ids.clear();
    }

    #[cfg(test)]
    pub fn retain(&mut self, keep: &HashSet<String>) {
        self.ids.retain(|id| keep.contains(id));
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn to_vec(&self) -> Vec<String> {
        self.ids.iter().cloned().collect()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchCleanupSummary {
    pub session_count: usize,
    pub candidate_files: usize,
    pub reclaimable_bytes: u64,
    /// 会话里受保护、不会被普通附件清理删掉的 `recovered-*` 恢复文件数。
    pub protected_recovered_files: usize,
}

pub fn summarize_attachment_cleanup(usages: &[SessionUsage], plans: &[CleanupPlan]) -> BatchCleanupSummary {
    let candidate_files = plans.iter().map(|p| p.candidate_files().count()).sum();
    let reclaimable_bytes = plans.iter().flat_map(|p| p.candidate_files()).map(|c| c.size).sum();
    let protected_recovered_files = usages.iter().map(|u| u.recovered_count).sum();
    BatchCleanupSummary { session_count: usages.len(), candidate_files, reclaimable_bytes, protected_recovered_files }
}

pub fn attachment_plans_for(usages: &[SessionUsage]) -> Vec<CleanupPlan> {
    const KINDS: [Kind; 3] = [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints];
    usages.iter().map(|u| storage::session_attachments(u.clone(), &KINDS)).collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchOutcome {
    pub ok: usize,
    pub failed: usize,
    pub first_error: Option<String>,
}

pub fn summarize_results(results: Vec<Result<(), String>>) -> BatchOutcome {
    let mut out = BatchOutcome::default();
    for r in results {
        match r {
            Ok(()) => out.ok += 1,
            Err(e) => {
                out.failed += 1;
                if out.first_error.is_none() {
                    out.first_error = Some(e);
                }
            }
        }
    }
    out
}

#[derive(Default)]
pub struct CleanupRunTotals {
    pub freed_bytes: u64,
    pub deleted_files: usize,
    pub skipped_files: usize,
    pub failed_files: usize,
    pub kept_recovered_files: usize,
    pub failed_plans: usize,
}

/// 在后台线程逐个执行附件清理计划（后端精确复核候选、保护 recovered-* 与 protected 会话）。
pub fn execute_attachment_plans(
    core: &djg_plugins::App,
    plans: Vec<CleanupPlan>,
    protected: &HashSet<String>,
) -> CleanupRunTotals {
    let mut totals = CleanupRunTotals::default();
    for plan in plans {
        match storage::run_manual(core, plan, protected) {
            Ok(status) => {
                if let Some(run) = status.last_run {
                    totals.freed_bytes += run.freed;
                    totals.deleted_files += run.deleted_files;
                    totals.skipped_files += run.skipped_files;
                    totals.failed_files += run.failed_files;
                    totals.kept_recovered_files += run.kept_recovered_files;
                }
            }
            Err(e) => {
                totals.failed_plans += 1;
                log::warn!("批量清理会话附件失败：{e}");
            }
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::{BatchSelection, summarize_attachment_cleanup, summarize_results};
    use djg_plugins::storage::{self, Kind, SessionUsage};
    use std::collections::HashSet;

    #[test]
    fn 选择集合增删全选清空() {
        let mut sel = BatchSelection::default();
        assert!(sel.toggle("a"));
        assert!(sel.toggle("b"));
        assert!(!sel.toggle("a"));
        assert!(sel.contains("b") && !sel.contains("a"));
        assert_eq!(sel.len(), 1);

        sel.select_all(["a", "b", "c"]);
        assert_eq!(sel.len(), 3);
        sel.set("b", false);
        assert_eq!(sel.to_vec(), vec!["a".to_owned(), "c".to_owned()]);

        let keep = HashSet::from(["c".to_owned()]);
        sel.retain(&keep);
        assert_eq!(sel.to_vec(), vec!["c".to_owned()]);
        sel.clear();
        assert!(sel.is_empty());
    }

    #[test]
    fn 批量结果计数汇总() {
        let out = summarize_results(vec![Ok(()), Err("失败A".into()), Ok(()), Err("失败B".into())]);
        assert_eq!(out.ok, 2);
        assert_eq!(out.failed, 2);
        assert_eq!(out.first_error.as_deref(), Some("失败A"));
    }

    #[test]
    fn 附件清理汇总只算候选与受保护恢复文件() {
        // 没有 sessions_dir 时 session_attachments 不列候选，只验证统计函数对字段的汇总
        let mut u1 = SessionUsage { id: "u1".into(), recovered_count: 2, ..Default::default() };
        u1.never_auto_clean = false;
        let u2 = SessionUsage { id: "u2".into(), recovered_count: 1, ..Default::default() };
        let p1 = storage::session_attachments(u1.clone(), &[Kind::Outputs]);
        let p2 = storage::session_attachments(u2.clone(), &[Kind::Outputs]);
        let summary = summarize_attachment_cleanup(&[u1, u2], &[p1, p2]);
        assert_eq!(summary.session_count, 2);
        assert_eq!(summary.protected_recovered_files, 3);
        assert_eq!(summary.candidate_files, 0);
        assert_eq!(summary.reclaimable_bytes, 0);
    }
}
