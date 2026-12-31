//! 进程级工作区写入跟踪：按规范化文件路径记录最近写入者，并在写工具执行前
//! 把当前磁盘哈希与该会话上次读/写基准比较，发现跨会话覆盖风险。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::tool::normalize_path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceConflictPolicy {
    /// 记录警告事件与证据，不阻断写入。
    #[default]
    Warn,
    /// 拒绝本次写入并返回明确冲突错误。
    Error,
    /// 要求会话位于隔离工作区（worktree）；共享目录上的冲突写入直接拒绝并提示改用隔离工作区。
    Isolate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceConflictRecord {
    pub path: PathBuf,
    pub workspace: PathBuf,
    pub session_id: String,
    pub other_session_id: String,
    pub policy: WorkspaceConflictPolicy,
    pub blocked: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
}

#[derive(Clone, Debug)]
struct WriterStamp {
    session_id: String,
    hash: String,
}

#[derive(Default)]
struct TrackerState {
    default_policy: WorkspaceConflictPolicy,
    policies: HashMap<String, WorkspaceConflictPolicy>,
    last_writer: HashMap<PathBuf, WriterStamp>,
    isolated_roots: Vec<PathBuf>,
    order: VecDeque<(String, Uuid)>,
    conflicts: HashMap<(String, Uuid), Vec<WorkspaceConflictRecord>>,
}

pub struct WorkspaceWriteTracker {
    state: Mutex<TrackerState>,
}

static GLOBAL: LazyLock<WorkspaceWriteTracker> =
    LazyLock::new(|| WorkspaceWriteTracker { state: Mutex::new(TrackerState::default()) });

pub struct WorkspaceWriteDecision {
    pub allowed: bool,
    pub policy: WorkspaceConflictPolicy,
    pub conflicts: Vec<WorkspaceConflictRecord>,
}

impl Default for WorkspaceWriteTracker {
    fn default() -> Self {
        Self {
            state: Mutex::new(TrackerState {
                default_policy: WorkspaceConflictPolicy::Warn,
                ..TrackerState::default()
            }),
        }
    }
}

impl WorkspaceWriteTracker {
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    pub fn default_policy(&self) -> WorkspaceConflictPolicy {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).default_policy
    }

    pub fn set_default_policy(&self, policy: WorkspaceConflictPolicy) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).default_policy = policy;
    }

    pub fn set_policy(&self, session_id: &str, policy: WorkspaceConflictPolicy) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).policies.insert(session_id.to_owned(), policy);
    }

    pub fn clear_policy(&self, session_id: &str) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).policies.remove(session_id);
    }

    pub fn policy_for(&self, session_id: &str) -> WorkspaceConflictPolicy {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.policies.get(session_id).copied().unwrap_or(state.default_policy)
    }

    /// 登记某个目录为已隔离的 worktree 根目录：其中会话之间的路径天然分开，不判跨会话冲突。
    pub fn register_isolated_root(&self, root: &Path) {
        let key = canonical_key(root);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.isolated_roots.contains(&key) {
            state.isolated_roots.push(key);
        }
    }

    /// 成功写入后更新最近写入者与内容摘要。
    pub fn record_write(&self, session_id: &str, path: &Path, workspace: &Path, content: &[u8]) {
        let hash = crate::sha256_hex(content);
        self.record_write_hash(session_id, path, workspace, hash);
    }

    pub fn record_write_hash(&self, session_id: &str, path: &Path, _workspace: &Path, hash: String) {
        let key = canonical_key(path);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.last_writer.insert(key, WriterStamp { session_id: session_id.to_owned(), hash });
    }

    pub fn conflicts_for_run(&self, session_id: &str, run_id: Uuid) -> Vec<WorkspaceConflictRecord> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conflicts
            .get(&(session_id.to_owned(), run_id))
            .cloned()
            .unwrap_or_default()
    }

    /// 写前检查。`observed` 为该会话通过读取/上次写入记录到的内容摘要（`FileObserver` 中的基准）。
    pub fn check_writes(
        &self,
        workspace: &Path,
        session_id: &str,
        run_id: Option<Uuid>,
        policy: WorkspaceConflictPolicy,
        entries: &[(PathBuf, Option<[u8; 32]>)],
    ) -> WorkspaceWriteDecision {
        let mut conflicts = Vec::new();
        let isolated = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let ws = canonical_key(workspace);
            state.isolated_roots.iter().any(|root| ws.starts_with(root))
        };
        if isolated {
            return WorkspaceWriteDecision { allowed: true, policy, conflicts };
        }
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for (path, observed) in entries {
                let key = canonical_key(path);
                let Ok(bytes) = std::fs::read(path) else { continue };
                let current_hash = <[u8; 32]>::from(sha2::Sha256::digest(&bytes));
                let diverged = match observed {
                    Some(base) => *base != current_hash,
                    None => true,
                };
                if !diverged {
                    continue;
                }
                let Some(writer) = state.last_writer.get(&key) else { continue };
                if writer.session_id == session_id {
                    continue;
                }
                let blocked = match policy {
                    WorkspaceConflictPolicy::Warn => false,
                    WorkspaceConflictPolicy::Error => true,
                    WorkspaceConflictPolicy::Isolate => true,
                };
                let message = if policy == WorkspaceConflictPolicy::Isolate {
                    ::djg_l10n::t!(
                        "工作区文件 {} 与另一会话（{}）的写入发生交叉修改；请为该会话使用独立 git worktree 后在新工作区路径上运行（Isolate 策略已阻止覆盖共享目录）",
                        path.display(),
                        writer.session_id
                    )
                } else {
                    ::djg_l10n::t!(
                        "工作区文件 {} 自本会话上次读取/写入后已被会话 {} 修改（最近写入摘要 {}，跨会话写入冲突策略 {}）",
                        path.display(),
                        writer.session_id,
                        &writer.hash[..writer.hash.len().min(12)],
                        format!("{:?}", policy)
                    )
                };
                conflicts.push(WorkspaceConflictRecord {
                    path: path.clone(),
                    workspace: workspace.to_path_buf(),
                    session_id: session_id.to_owned(),
                    other_session_id: writer.session_id.clone(),
                    policy,
                    blocked,
                    message,
                    run_id,
                });
            }
        }
        let allowed = !conflicts.iter().any(|c| c.blocked);
        if !conflicts.is_empty()
            && let Some(run_id) = run_id
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let key = (session_id.to_owned(), run_id);
            if !state.conflicts.contains_key(&key) {
                while state.order.len() >= 512 {
                    if let Some(old) = state.order.pop_front() {
                        state.conflicts.remove(&old);
                    }
                }
                state.order.push_back(key.clone());
            }
            let list = state.conflicts.entry(key).or_default();
            for item in &conflicts {
                if list.len() >= 256 {
                    break;
                }
                if !list
                    .iter()
                    .any(|existing| existing.path == item.path && existing.other_session_id == item.other_session_id)
                {
                    list.push(item.clone());
                }
            }
        }
        WorkspaceWriteDecision { allowed, policy, conflicts }
    }

    pub fn record_and_check_hash(
        &self,
        workspace: &Path,
        session_id: &str,
        run_id: Option<Uuid>,
        policy: WorkspaceConflictPolicy,
        path: &Path,
        observed: Option<[u8; 32]>,
    ) -> WorkspaceWriteDecision {
        self.check_writes(workspace, session_id, run_id, policy, &[(path.to_path_buf(), observed)])
    }

    #[doc(hidden)]
    pub fn clear_last_writer_for_test(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).last_writer.clear();
    }
}

fn canonical_key(path: &Path) -> PathBuf {
    normalize_path(&path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

use sha2::Digest;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 两会话交错读写检测冲突且互不相同的文件不冲突() {
        let dir = std::env::temp_dir().join(format!("djg-ws-guard-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"base").unwrap();
        std::fs::write(&b, b"base").unwrap();
        let tracker = WorkspaceWriteTracker::default();
        let ws = dir.clone();
        tracker.record_write("s1", &a, &ws, b"v1");
        let s2_base = <[u8; 32]>::from(sha2::Sha256::digest(b"v1"));
        // s1 又改了 a，s2 用旧基准写 a 触发冲突；写 b 不触发。
        std::fs::write(&a, b"v2").unwrap();
        tracker.record_write("s1", &a, &ws, b"v2");
        let warn = tracker.check_writes(
            &ws,
            "s2",
            None,
            WorkspaceConflictPolicy::Warn,
            &[(a.clone(), Some(s2_base)), (b.clone(), Some(s2_base))],
        );
        assert!(warn.allowed);
        assert_eq!(warn.conflicts.len(), 1);
        assert_eq!(warn.conflicts[0].path, a);
        let err = tracker.check_writes(&ws, "s2", None, WorkspaceConflictPolicy::Error, &[(a.clone(), Some(s2_base))]);
        assert!(!err.allowed && err.conflicts[0].blocked);
        let unchanged = tracker.check_writes(
            &ws,
            "s1",
            None,
            WorkspaceConflictPolicy::Error,
            &[(a.clone(), Some(<[u8; 32]>::from(sha2::Sha256::digest(b"v2"))))],
        );
        assert!(unchanged.allowed);
        std::fs::remove_dir_all(dir).ok();
    }
}
