use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// 最后一个持有者离开作用域时释放写锁。允许同进程的回合与元数据更新共享锁。
pub type WriterGuard = Arc<dyn Send + Sync>;

use parking_lot::Mutex;

use crate::event::SessionEvent;
use crate::session::SessionMeta;

/// 某个会话的写锁此刻在谁手里（不占用它）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterState {
    Free,
    /// 本进程里有人持有。
    HeldHere,
    /// 别的进程（另一个窗口、命令行）持有。
    HeldElsewhere,
}

/// 会话持久化。实现需要线程安全；写入量很小，所以接口是同步的。
pub trait SessionStore: Send + Sync {
    fn durable(&self) -> bool {
        true
    }

    /// 查看写锁状态，不占用。默认没有跨进程的锁，永远是空闲。
    fn writer_state(&self, _id: &str) -> WriterState {
        WriterState::Free
    }

    /// 写入前争取独占权。只读加载、搜索和分支不占用写锁。
    fn claim(&self, _id: &str) -> io::Result<WriterGuard> {
        Ok(Arc::new(()))
    }
    fn create(&self, meta: &SessionMeta) -> io::Result<()>;
    fn append(&self, id: &str, event: &SessionEvent) -> io::Result<()>;
    /// 批量追加事件，返回 `(已成功落盘的事件条数, 最终结果)`。部分成功时返回前 `n` 条已写与 Err，
    /// 供调用方推进 `saved_events` 并记录错误；实现方应尽量合并 fsync。
    fn append_batch(&self, id: &str, events: &[SessionEvent]) -> (usize, io::Result<()>) {
        for (i, event) in events.iter().enumerate() {
            if let Err(e) = self.append(id, event) {
                return (i, Err(e));
            }
        }
        (events.len(), Ok(()))
    }
    fn save_meta(&self, meta: &SessionMeta) -> io::Result<()>;
    /// 只读元数据，不读取事件日志正文。默认走 `scan` 以保留损坏检测；能读 `.meta.json` 的实现可覆盖。
    fn meta(&self, id: &str) -> io::Result<Option<SessionMeta>> {
        self.scan(id, &mut |_| {})
    }
    fn load(&self, id: &str) -> io::Result<Option<(SessionMeta, Vec<SessionEvent>)>>;
    /// 按物理顺序逐条读取。损坏日志里的压缩切点可能有歧义，调用者应检查 storage_needs_repair。
    fn scan(&self, id: &str, visit: &mut dyn FnMut(SessionEvent)) -> io::Result<Option<SessionMeta>> {
        let Some((meta, events)) = self.load(id)? else { return Ok(None) };
        events.into_iter().for_each(visit);
        Ok(Some(meta))
    }
    /// 仅检查用户和模型的消息，允许日志存储跳过工具记录，首个命中即可停止。
    fn any_message(&self, id: &str, matches: &dyn Fn(&SessionEvent) -> bool) -> io::Result<bool> {
        Ok(self.first_matching_event(id, matches)?.is_some())
    }
    /// 返回首个命中的用户或模型事件，用于搜索结果定位。
    fn first_matching_event(
        &self,
        id: &str,
        matches: &dyn Fn(&SessionEvent) -> bool,
    ) -> io::Result<Option<SessionEvent>> {
        let mut found = None;
        self.scan(id, &mut |event| {
            if found.is_none() && matches(&event) {
                found = Some(event);
            }
        })?;
        Ok(found)
    }
    fn list(&self) -> io::Result<Vec<SessionMeta>>;
    fn delete(&self, id: &str) -> io::Result<()>;
    /// 强制删除：不要求先拿到正常写锁或快照一致，尽力清除所有关联文件与状态。
    fn force_delete(&self, id: &str) -> io::Result<()> {
        self.delete(id)
    }
    /// 自动修复：以内存中的健康元数据与事件原子重建存储文件（可先备份原日志），重置损坏与快照冲突状态。
    fn repair(&self, meta: &SessionMeta, events: &[SessionEvent]) -> io::Result<()> {
        self.delete(&meta.id)?;
        self.create(meta)?;
        for event in events {
            self.append(&meta.id, event)?;
        }
        self.save_meta(meta)
    }
    /// 存放被截断的工具输出等附属文件。
    fn artifact_dir(&self, id: &str) -> PathBuf;
    /// 清理本进程为该会话缓存的磁盘快照（如会话从内存回收或未载入会话轻量写完元数据后调用），
    /// 避免外部进程后续修改该会话时误触发陈旧快照冲突。
    fn clear_snapshot(&self, _id: &str) {}
}

/// 会话消息搜索索引后端（用于加速跨会话全文检索）。返回候选 `(session_id, seq, body)`，
/// 调用方再用完整的大小写折叠规则与可见范围复核，因此实现只需保证预筛不漏命中且带上正文。
pub trait MessageSearch: Send + Sync {
    fn search_candidates(&self, query_lower: &str, limit: usize) -> Result<Vec<(String, u64, String)>, String>;

    /// 删除指定会话的全部全文检索索引记录。
    fn remove_session(&self, _session_id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// 内存实现：测试与一次性任务用。
#[derive(Default)]
pub struct MemoryStore {
    data: Mutex<HashMap<String, (SessionMeta, Vec<SessionEvent>)>>,
}

impl SessionStore for MemoryStore {
    fn durable(&self) -> bool {
        false
    }

    fn create(&self, meta: &SessionMeta) -> io::Result<()> {
        self.data.lock().insert(meta.id.clone(), (meta.clone(), Vec::new()));
        Ok(())
    }

    fn append(&self, id: &str, event: &SessionEvent) -> io::Result<()> {
        match self.data.lock().get_mut(id) {
            Some((_, events)) => {
                events.push(event.clone());
                Ok(())
            }
            None => Err(io::Error::new(io::ErrorKind::NotFound, format!("session not found: {id}"))),
        }
    }

    fn append_batch(&self, id: &str, batch: &[SessionEvent]) -> (usize, io::Result<()>) {
        match self.data.lock().get_mut(id) {
            Some((_, events)) => {
                events.extend_from_slice(batch);
                (batch.len(), Ok(()))
            }
            None => (0, Err(io::Error::new(io::ErrorKind::NotFound, format!("session not found: {id}")))),
        }
    }

    fn meta(&self, id: &str) -> io::Result<Option<SessionMeta>> {
        Ok(self.data.lock().get(id).map(|(m, _)| m.clone()))
    }

    fn save_meta(&self, meta: &SessionMeta) -> io::Result<()> {
        if let Some((m, _)) = self.data.lock().get_mut(&meta.id) {
            *m = meta.clone();
        }
        Ok(())
    }

    fn load(&self, id: &str) -> io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
        Ok(self.data.lock().get(id).cloned())
    }

    fn list(&self) -> io::Result<Vec<SessionMeta>> {
        Ok(self.data.lock().values().map(|(m, _)| m.clone()).collect())
    }

    fn delete(&self, id: &str) -> io::Result<()> {
        self.data.lock().remove(id);
        Ok(())
    }

    fn artifact_dir(&self, id: &str) -> PathBuf {
        std::env::temp_dir().join("djg-artifacts").join(id)
    }
}
