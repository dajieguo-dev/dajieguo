//! 工作台状态库 `<数据目录>/workbench/state.sqlite3`。
//!
//! 会话（JSONL）、配置（config/ 分片）、定时任务（schedules.json）仍是各自数据的权威来源。
//! 这里只放需要跨进程原子操作、唯一领取和分页查询的东西：项目身份、运行记录、价目版本、
//! 模型请求账本和预算提醒。库里不存正文、令牌、认证头和完整 URL；唯一的例外是用户自己写或确认的内容：
//! 项目记忆，以及多模型比较的记录（用户选中的那条消息和各个模型的回答，删除会话时一起删）。
//!
//! 同一个库会被多个窗口、后台进程和命令行同时打开：写入一律走 `BEGIN IMMEDIATE`，
//! 靠 SQLite 的文件锁互斥；每个进程再用一把自己的咨询锁文件声明「我还活着」，
//! 别的进程据此判断留在库里的未结算请求是否属于已经退出的进程。

pub mod alerts;
mod comparison;
mod context;
pub mod maintenance;
pub mod memory;
pub mod models;
pub mod notify;
mod owner;
mod project;
pub mod runs;
mod search;
pub mod workspace;
mod worktree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};

use crate::paths::AppPaths;

pub use maintenance::{DatabaseIntegrity, DatabaseUsage, ReclaimReport, TableSpaceUsage};
pub(crate) use notify::insert_notification_tx;
pub use owner::Owner;
pub use project::{Project, canonical};
pub use worktree::{WorktreeRecord, WorktreeState};

/// 当前库结构的版本。只增不减：新版本只追加迁移，老程序遇到更新的库只读不写。
const SCHEMA_VERSION: i64 = 16;

const SCHEMA_V1: &str = "
CREATE TABLE projects (
    project_id        TEXT PRIMARY KEY,
    path              TEXT NOT NULL UNIQUE,
    fs_dev            INTEGER,
    fs_ino            INTEGER,
    name              TEXT NOT NULL,
    created_at        INTEGER NOT NULL,
    last_seen_at      INTEGER NOT NULL,
    parent_project_id TEXT
);
CREATE INDEX projects_fs ON projects(fs_dev, fs_ino);

CREATE TABLE runs (
    run_id          TEXT PRIMARY KEY,
    project_id      TEXT,
    session_id      TEXT NOT NULL,
    root_session_id TEXT NOT NULL,
    origin          TEXT NOT NULL,
    task_id         TEXT,
    scheduled_for   INTEGER,
    retry_of        TEXT,
    started_at      INTEGER NOT NULL,
    finished_at     INTEGER,
    status          TEXT,
    failure         TEXT,
    summary         TEXT
);
CREATE INDEX runs_started ON runs(started_at DESC);
CREATE INDEX runs_task ON runs(task_id, started_at DESC);
CREATE INDEX runs_project ON runs(project_id, started_at DESC);
CREATE INDEX runs_root ON runs(root_session_id);

CREATE TABLE price_versions (
    price_id       INTEGER PRIMARY KEY,
    provider_id    TEXT NOT NULL,
    model_id       TEXT NOT NULL,
    currency       TEXT NOT NULL,
    input          INTEGER NOT NULL,
    cache_read     INTEGER NOT NULL,
    cache_write    INTEGER NOT NULL,
    output         INTEGER NOT NULL,
    images_as_input INTEGER NOT NULL DEFAULT 0,
    effective_from INTEGER NOT NULL,
    confirmed_on   TEXT,
    source         TEXT NOT NULL DEFAULT 'user',
    UNIQUE (provider_id, model_id, currency, input, cache_read, cache_write, output, images_as_input)
);

CREATE TABLE model_requests (
    request_id         TEXT PRIMARY KEY,
    owner              TEXT NOT NULL,
    state              TEXT NOT NULL,
    purpose            TEXT NOT NULL,
    attempt            INTEGER NOT NULL DEFAULT 1,
    provider_id        TEXT NOT NULL,
    model_id           TEXT NOT NULL,
    recipient          TEXT NOT NULL,
    project_id         TEXT,
    session_id         TEXT,
    root_session_id    TEXT,
    run_id             TEXT,
    task_id            TEXT,
    group_id           TEXT,
    origin             TEXT NOT NULL DEFAULT 'manual',
    started_at         INTEGER NOT NULL,
    settled_at         INTEGER,
    price_id           INTEGER REFERENCES price_versions(price_id),
    currency           TEXT,
    has_images         INTEGER NOT NULL DEFAULT 0,
    reserved           INTEGER,
    amount             INTEGER,
    input_tokens       INTEGER,
    cache_read_tokens  INTEGER,
    cache_write_tokens INTEGER,
    output_tokens      INTEGER,
    reasoning_tokens   INTEGER,
    cache_reported     INTEGER,
    complete           INTEGER NOT NULL DEFAULT 0,
    anomaly            TEXT
);
CREATE INDEX requests_started ON model_requests(started_at DESC, request_id);
CREATE INDEX requests_project ON model_requests(project_id, started_at DESC);
CREATE INDEX requests_run ON model_requests(run_id);
CREATE INDEX requests_root ON model_requests(root_session_id);
CREATE INDEX requests_task ON model_requests(task_id, started_at DESC);
CREATE INDEX requests_group ON model_requests(group_id, started_at DESC);
CREATE INDEX requests_open ON model_requests(state) WHERE state IN ('reserved', 'dispatched', 'uncertain');

CREATE TABLE budget_alerts (
    budget_id TEXT NOT NULL,
    window    TEXT NOT NULL,
    threshold INTEGER NOT NULL,
    at        INTEGER NOT NULL,
    PRIMARY KEY (budget_id, window, threshold)
);
";

/// 项目换了位置之后，会话里记着的旧路径仍然指向原来的项目。
const SCHEMA_V2: &str = "
CREATE TABLE project_aliases (
    path       TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id)
);
CREATE INDEX project_aliases_project ON project_aliases(project_id);
";

/// 站内提醒与受控重试的唯一约束。
const SCHEMA_V3: &str = "
CREATE TABLE notifications (
    notification_id TEXT PRIMARY KEY,
    dedupe_key      TEXT NOT NULL UNIQUE,
    kind            TEXT NOT NULL,
    reason_code     TEXT,
    run_id          TEXT,
    session_id      TEXT,
    project_id      TEXT,
    target_seq      INTEGER,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,
    read_at         INTEGER
);
CREATE INDEX notifications_created ON notifications(created_at DESC);
CREATE INDEX notifications_session ON notifications(session_id);

CREATE TABLE retry_actions (
    original_run TEXT NOT NULL,
    action_id    TEXT NOT NULL,
    session_id   TEXT,
    new_run      TEXT,
    created_at   INTEGER NOT NULL,
    PRIMARY KEY (original_run, action_id)
);
";

/// 项目级模型偏好：只记服务商、模型、思考强度、上下文上限和保存时确认过的接收方指纹，不存密钥。
const SCHEMA_V4: &str = "
CREATE TABLE project_models (
    project_id       TEXT PRIMARY KEY REFERENCES projects(project_id),
    provider_id      TEXT NOT NULL,
    model_id         TEXT NOT NULL,
    reasoning_effort TEXT,
    context_limit    INTEGER,
    recipient        TEXT NOT NULL,
    updated_at       INTEGER NOT NULL
);
";

/// 项目上下文：固定的文件区段（只记路径、行范围、摘要和有效期，不存正文）与排除规则。
/// 行号 0 表示没有指定（整个文件）。
const SCHEMA_V5: &str = "
CREATE TABLE context_pins (
    pin_id     TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(project_id),
    path       TEXT NOT NULL,
    start_line INTEGER NOT NULL DEFAULT 0,
    end_line   INTEGER NOT NULL DEFAULT 0,
    digest     TEXT NOT NULL,
    pinned_at  INTEGER NOT NULL,
    expires_at INTEGER,
    UNIQUE (project_id, path, start_line, end_line)
);
CREATE INDEX context_pins_project ON context_pins(project_id, pinned_at);

CREATE TABLE context_exclusions (
    exclusion_id TEXT PRIMARY KEY,
    project_id   TEXT NOT NULL REFERENCES projects(project_id),
    kind         TEXT NOT NULL,
    pattern      TEXT NOT NULL,
    created_at   INTEGER NOT NULL,
    UNIQUE (project_id, kind, pattern)
);
CREATE INDEX context_exclusions_project ON context_exclusions(project_id, created_at);
";

/// 项目记忆（方案 P03）：用户确认过的事实、约定和决定，改过的旧版本，以及模型提出、还在等用户确认的草稿。
/// 记忆是用户自己写或确认过的文字，删除记忆会连它的历史版本一起删掉。
const SCHEMA_V6: &str = "
CREATE TABLE project_memories (
    memory_id      TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(project_id),
    kind           TEXT NOT NULL,
    text           TEXT NOT NULL,
    revision       INTEGER NOT NULL DEFAULT 1,
    enabled        INTEGER NOT NULL DEFAULT 1,
    source_session TEXT,
    source_event   INTEGER,
    created_at     INTEGER NOT NULL,
    updated_at     INTEGER NOT NULL,
    expires_at     INTEGER
);
CREATE INDEX project_memories_project ON project_memories(project_id, created_at);

CREATE TABLE memory_revisions (
    memory_id  TEXT NOT NULL REFERENCES project_memories(memory_id),
    revision   INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    text       TEXT NOT NULL,
    changed_at INTEGER NOT NULL,
    PRIMARY KEY (memory_id, revision)
);

CREATE TABLE memory_drafts (
    draft_id       TEXT PRIMARY KEY,
    project_id     TEXT NOT NULL REFERENCES projects(project_id),
    kind           TEXT NOT NULL,
    text           TEXT NOT NULL,
    source_session TEXT,
    source_event   INTEGER,
    created_at     INTEGER NOT NULL
);
CREATE INDEX memory_drafts_project ON memory_drafts(project_id, created_at);
";

/// 多模型比较（方案 P08）：每次比较的记录（固定下来的输入摘要、每一路候选的回答与用量），
/// 以及请求账本里每一笔请求属于哪次比较。记录里有模型对用户内容的回答，删除会话时一起删。
const SCHEMA_V7: &str = "
ALTER TABLE model_requests ADD COLUMN comparison_id TEXT;
CREATE INDEX requests_comparison ON model_requests(comparison_id) WHERE comparison_id IS NOT NULL;

CREATE TABLE comparisons (
    comparison_id TEXT PRIMARY KEY,
    session_id    TEXT NOT NULL,
    question_seq  INTEGER NOT NULL,
    created_at    INTEGER NOT NULL,
    body          TEXT NOT NULL
);
CREATE INDEX comparisons_session ON comparisons(session_id, created_at DESC);
";

const SCHEMA_V8: &str = "
CREATE TABLE worktrees (
    worktree_id  TEXT PRIMARY KEY,
    project_id   TEXT NOT NULL,
    repo_id      TEXT NOT NULL,
    repo_root    TEXT NOT NULL,
    common_dir   TEXT NOT NULL,
    admin_dir    TEXT NOT NULL,
    base_oid     TEXT NOT NULL,
    base_branch  TEXT,
    branch       TEXT NOT NULL,
    path         TEXT NOT NULL UNIQUE,
    subdir       TEXT NOT NULL DEFAULT '',
    session_id   TEXT,
    run_id       TEXT,
    owner_marker TEXT NOT NULL,
    state        TEXT NOT NULL DEFAULT 'active',
    merged_oid   TEXT,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    origin_dir   TEXT NOT NULL DEFAULT ''
);
CREATE INDEX worktrees_project ON worktrees(project_id, created_at DESC);
CREATE INDEX worktrees_session ON worktrees(session_id) WHERE session_id IS NOT NULL;
";

const SCHEMA_V9: &str = "
ALTER TABLE model_requests ADD COLUMN ttft_ms INTEGER;
ALTER TABLE model_requests ADD COLUMN gen_ms INTEGER;
ALTER TABLE model_requests ADD COLUMN duration_ms INTEGER;
";

const SCHEMA_V10: &str = "
CREATE VIRTUAL TABLE session_fts USING fts5(
    session_id UNINDEXED,
    seq UNINDEXED,
    body
);
";

const SCHEMA_V11: &str = "
ALTER TABLE project_aliases ADD COLUMN fs_dev INTEGER;
ALTER TABLE project_aliases ADD COLUMN fs_ino INTEGER;
ALTER TABLE project_memories ADD COLUMN preferred INTEGER NOT NULL DEFAULT 0;
CREATE TABLE global_preferences (
    memory_id TEXT PRIMARY KEY,
    text TEXT NOT NULL UNIQUE,
    position INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);
";

// V12：V10 的 FTS5 表从未写入过数据。改用带 (session_id, seq) 主键的普通表做正文索引：
// 主键索引让单行 upsert、按会话删除、增量回填的 MAX(seq) 查询都是 O(log N)，不需要维护外部内容触发器。
const SCHEMA_V12: &str = "
DROP TABLE session_fts;
CREATE TABLE session_fts (
    session_id TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    body       TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;
CREATE TABLE context_rules_rev (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL);
INSERT INTO context_rules_rev (id, rev) VALUES (1, 1);
";

const SCHEMA_V13: &str = "
ALTER TABLE model_requests ADD COLUMN cache_miss_reason TEXT;
";

const SCHEMA_V14: &str = "
CREATE TABLE workspaces (
    project_id TEXT PRIMARY KEY REFERENCES projects(project_id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    folders TEXT NOT NULL,
    revision INTEGER NOT NULL
);
";

const SCHEMA_V15: &str = "
ALTER TABLE workspaces ADD COLUMN independent INTEGER NOT NULL DEFAULT 0 CHECK (independent IN (0, 1));
";

// 独立记录请求是否已派发、是否收到明确失败。旧行保留未知状态。
const SCHEMA_V16: &str = "
ALTER TABLE model_requests ADD COLUMN dispatch_state TEXT CHECK (dispatch_state IN ('pending', 'sent', 'failed'));
";

const MIGRATIONS: [&str; 16] = [
    SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7, SCHEMA_V8, SCHEMA_V9, SCHEMA_V10,
    SCHEMA_V11, SCHEMA_V12, SCHEMA_V13, SCHEMA_V14, SCHEMA_V15, SCHEMA_V16,
];

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 把数据库错误翻成用户看得懂的一句话；繁忙与锁冲突单独说明。
pub fn db(e: rusqlite::Error) -> String {
    use rusqlite::ErrorCode;
    if let rusqlite::Error::SqliteFailure(err, _) = &e {
        match err.code {
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => {
                return ::djg_l10n::t!("本地数据库正被另一个进程占用，请稍后重试。").to_owned();
            }
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => {
                return ::djg_l10n::t!("本地数据库已损坏，请到「存储」里查看处理办法。").to_owned();
            }
            ErrorCode::DiskFull => return ::djg_l10n::t!("磁盘已满，无法写入本地数据库。").to_owned(),
            _ => {}
        }
    }
    ::djg_l10n::t!("本地数据库出错：{e}"; e: e)
}

fn open_reader(path: &Path) -> Option<Connection> {
    let conn =
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA foreign_keys = ON;");
    Some(conn)
}

pub struct Workbench {
    path: Option<PathBuf>,
    conn: Mutex<Result<Connection, String>>,
    /// WAL 模式下独立的只读连接，避免查询与写入事务互相阻塞。
    read_conn: Mutex<Option<Connection>>,
    owner: Owner,
    rules_cache: Mutex<HashMap<std::path::PathBuf, (u64, String, djg_core::ContextRules)>>,
}

impl Workbench {
    /// 打开（必要时创建并迁移）数据目录里的状态库。打不开也会返回一个对象：
    /// 之后的每次读写都报同一个原因，调用方据此暂停受金额限制的请求，而不是悄悄不记账。
    pub fn open(paths: &AppPaths) -> Arc<Self> {
        let path = paths.workbench_db();
        let conn = (|| -> Result<Connection, String> {
            create_private_dir(&paths.workbench_dir()).map_err(|e| ::djg_l10n::t!("无法创建工作台目录：{e}"; e: e))?;
            let mut conn = Connection::open_with_flags(
                &path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(db)?;
            configure(&conn).map_err(db)?;
            migrate(&mut conn, Some(&path))?;
            restrict_permissions(&path);
            Ok(conn)
        })();
        let reader = if conn.is_ok() { open_reader(&path) } else { None };
        if let Err(e) = &conn {
            log::error!("工作台状态库不可用：{e}");
        }
        Arc::new(Self {
            owner: Owner::acquire(&paths.workbench_dir().join("owners")),
            path: Some(path),
            conn: Mutex::new(conn),
            read_conn: Mutex::new(reader),
            rules_cache: Mutex::new(HashMap::new()),
        })
    }

    /// 内存里的库，只给单元测试用。
    pub fn in_memory() -> Arc<Self> {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        configure(&conn).expect("configure in-memory sqlite");
        migrate(&mut conn, None).expect("migrate in-memory sqlite");
        Arc::new(Self {
            path: None,
            conn: Mutex::new(Ok(conn)),
            read_conn: Mutex::new(None),
            owner: Owner::detached(),
            rules_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 本进程在账本里的身份。
    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    /// 库是否可用；不可用时给出原因。
    pub fn status(&self) -> Result<(), String> {
        self.conn.lock().as_ref().map(|_| ()).map_err(Clone::clone)
    }

    /// 上下文规则专用版本号（只随固定项/排除规则变化，不受账本等无关表写入影响）。
    pub fn context_rules_revision(&self) -> Result<u64, String> {
        self.read(|conn| conn.query_row("SELECT rev FROM context_rules_rev WHERE id = 1", [], |r| r.get::<_, i64>(0)))
            .map(|v| v.max(0) as u64)
    }

    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, String> {
        if let Some(reader) = self.read_conn.lock().as_ref() {
            return f(reader).map_err(db);
        }
        let guard = self.conn.lock();
        let conn = guard.as_ref().map_err(Clone::clone)?;
        f(conn).map_err(db)
    }

    /// 在一个 `BEGIN IMMEDIATE` 事务里执行；返回 `Err` 就整体回滚。
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T, String>) -> Result<T, String> {
        self.write_tx(f)
    }

    /// 同 `write`，但闭包可以用自己的错误类型（预算拒绝这类业务错误也要回滚事务）。
    pub fn write_tx<T, E: From<String>>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T, E>) -> Result<T, E> {
        let mut guard = self.conn.lock();
        let conn = guard.as_mut().map_err(|e| E::from(e.clone()))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|e| E::from(db(e)))?;
        let value = f(&tx)?;
        tx.commit().map_err(|e| E::from(db(e)))?;
        Ok(value)
    }

    /// 把损坏的库挪到一边并新建空库。损坏的文件原样保留，方便用户或支持人员核对账目。
    pub fn quarantine_corrupt(&self) -> Result<PathBuf, String> {
        let path = self.path.clone().ok_or_else(|| ::djg_l10n::t!("内存库不需要修复。").to_owned())?;
        let mut guard = self.conn.lock();
        if guard.is_ok() {
            return Err(::djg_l10n::t!("数据库工作正常，无需修复。").into());
        }
        let _lock = lock_migrate(&path);
        *self.read_conn.lock() = None;
        let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(6).collect();
        let moved =
            path.with_extension(format!("sqlite3.corrupt-{}-{suffix}", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
        std::fs::rename(&path, &moved).map_err(|e| ::djg_l10n::t!("无法移动损坏的数据库：{e}"; e: e))?;
        for suffix in ["-wal", "-shm"] {
            let mut side = path.clone().into_os_string();
            side.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(side));
        }
        let mut conn = Connection::open(&path).map_err(db)?;
        configure(&conn).map_err(db)?;
        // 已持有 _lock，调用 migrate_unlocked 避免同进程二次加同一文件锁自锁 5 秒。
        migrate_unlocked(&mut conn, Some(&path))?;
        restrict_permissions(&path);
        *self.read_conn.lock() = open_reader(&path);
        *guard = Ok(conn);
        Ok(moved)
    }

    /// 已经退出的进程留下的未结算请求：没发出去的释放，已经发出的标为待核对。
    /// 返回处理了多少条。
    pub fn recover_dead_owners(&self) -> Result<usize, String> {
        let owners: Vec<String> = self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT owner FROM model_requests WHERE state IN ('reserved', 'dispatched') AND owner <> ?1",
            )?;
            stmt.query_map([self.owner.nonce()], |row| row.get(0))?.collect()
        })?;
        let dead: Vec<String> = owners.into_iter().filter(|o| !self.owner.is_alive(o)).collect();
        if dead.is_empty() {
            return Ok(0);
        }
        let now = now_ms();
        self.write(|tx| {
            let mut count = 0;
            for owner in &dead {
                count += tx
                    .execute(
                        "UPDATE model_requests SET state='released', settled_at=?2, anomaly='never_dispatched' \
                         WHERE owner=?1 AND state='reserved'",
                        rusqlite::params![owner, now],
                    )
                    .map_err(db)?;
                count += tx
                    .execute(
                        "UPDATE model_requests SET state='uncertain', settled_at=?2, anomaly='owner_exited' \
                         WHERE owner=?1 AND state='dispatched'",
                        rusqlite::params![owner, now],
                    )
                    .map_err(db)?;
            }
            Ok(count)
        })
    }
}

fn configure(conn: &Connection) -> rusqlite::Result<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    // journal_mode 会返回一行结果，用 query_row 读掉；拿到的不是 wal（网络盘等）就保持库的默认方式。
    let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0));
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "trusted_schema", "OFF")?;
    // 删除过的内容不留在空闲页里。
    conn.pragma_update(None, "secure_delete", "ON")?;
    Ok(())
}

/// 逐版本迁移。每一步都在独占事务里先重读版本号，两个进程同时升级时只有一个会真正执行。
/// 升级已有的库之前用 SQLite 的备份接口留一份一致的副本。
fn migrate(conn: &mut Connection, path: Option<&Path>) -> Result<(), String> {
    // 跨进程迁移锁：防止多进程同时升级向同一个 .bak 文件并发执行 SQLite backup 失败。
    let _migrate_lock = path.and_then(lock_migrate);
    migrate_unlocked(conn, path)
}

fn migrate_unlocked(conn: &mut Connection, path: Option<&Path>) -> Result<(), String> {
    let mut backed_up = false;
    // 这次一开始读到的版本号是 0，说明库是刚建出来的、里面什么都没有，不值得留备份
    let mut fresh_db = None;
    loop {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0)).map_err(db)?;
        if version > SCHEMA_VERSION {
            return Err(::djg_l10n::t!("本地数据库来自更新版本的大结果，请先升级软件。").into());
        }
        let Some(step) = MIGRATIONS.get(version as usize) else { return Ok(()) };
        let fresh = *fresh_db.get_or_insert(version == 0);
        if version > 0
            && !fresh
            && !backed_up
            && let Some(path) = path
        {
            tx.commit().map_err(db)?;
            let target = path.with_extension(format!("sqlite3.v{version}.bak"));
            if !target.exists() {
                let tmp = path.with_extension(format!("sqlite3.v{version}.{}.bak.tmp", std::process::id()));
                let backup_res = conn.backup(rusqlite::MAIN_DB, &tmp, None::<fn(rusqlite::backup::Progress)>);
                if let Err(e) = backup_res {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(db(e));
                }
                restrict_permissions(&tmp);
                if let Err(e) = std::fs::rename(&tmp, &target) {
                    let _ = std::fs::remove_file(&tmp);
                    if !target.exists() {
                        return Err(e.to_string());
                    }
                }
            }
            backed_up = true;
            continue;
        }
        tx.execute_batch(step).map_err(db)?;
        tx.pragma_update(None, "user_version", version + 1).map_err(db)?;
        tx.commit().map_err(db)?;
    }
}

fn lock_migrate(path: &Path) -> Option<std::fs::File> {
    let lock_path = path.with_extension("sqlite3.migrate.lock");
    let file = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(lock_path).ok()?;
    crate::atomic::lock_with_grace(&file, Duration::from_secs(5)).ok()?;
    Some(file)
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> (PathBuf, AppPaths) {
        let dir = std::env::temp_dir().join(format!("djg-wb-{tag}-{}", uuid::Uuid::new_v4()));
        (dir.clone(), AppPaths::at(dir))
    }

    #[test]
    fn 新库建好全部表并记下版本() {
        let (dir, paths) = temp_paths("schema");
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        let tables: Vec<String> = wb
            .read(|c| {
                c.prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .unwrap();
        for need in [
            "projects",
            "project_aliases",
            "runs",
            "price_versions",
            "model_requests",
            "budget_alerts",
            "notifications",
            "retry_actions",
            "project_models",
            "context_pins",
            "context_exclusions",
            "project_memories",
            "memory_revisions",
            "memory_drafts",
            "comparisons",
            "worktrees",
        ] {
            assert!(tables.iter().any(|t| t == need), "missing table {need}");
        }
        let version: i64 = wb.read(|c| c.pragma_query_value(None, "user_version", |r| r.get(0))).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        drop(wb);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 新建的库不留升级备份而有数据的老库升级前留一份() {
        let (dir, paths) = temp_paths("backup-fresh");
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        assert!(
            !paths.workbench_dir().join("state.sqlite3.v1.bak").exists(),
            "a database created just now has nothing worth backing up"
        );
        drop(wb);
        std::fs::remove_dir_all(dir).ok();

        let (dir, paths) = temp_paths("backup-old");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            conn.execute(
                "INSERT INTO projects (project_id, path, name, created_at, last_seen_at) VALUES ('p1', '/tmp/x', 'x', 1, 1)",
                [],
            )
            .unwrap();
        }
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        let version: i64 = wb.read(|c| c.pragma_query_value(None, "user_version", |r| r.get(0))).unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let backup = Connection::open(paths.workbench_dir().join("state.sqlite3.v1.bak")).unwrap();
        let kept: i64 = backup.query_row("SELECT count(*) FROM projects", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 1, "the backup must hold the data as it was before the upgrade");
        let backup_version: i64 = backup.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(backup_version, 1, "the backup must stay at the old schema version");
        drop(backup);
        drop(wb);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 第五版的库升级后多出项目记忆的表_老数据和备份都在() {
        let (dir, paths) = temp_paths("v5-to-v6");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            for step in [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5] {
                conn.execute_batch(step).unwrap();
            }
            conn.pragma_update(None, "user_version", 5).unwrap();
            conn.execute(
                "INSERT INTO projects (project_id, path, name, created_at, last_seen_at) VALUES ('p1', '/tmp/x', 'x', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                 VALUES ('e1', 'p1', 'path', 'secrets/', 1)",
                [],
            )
            .unwrap();
        }
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        let rules: i64 = wb.read(|c| c.query_row("SELECT count(*) FROM context_exclusions", [], |r| r.get(0))).unwrap();
        assert_eq!(rules, 1, "the data written before the upgrade is still there");
        wb.add_memory("p1", djg_core::MemoryKind::Fact, "written after the upgrade", None).unwrap();
        assert_eq!(wb.memories("p1").unwrap().len(), 1);

        let backup = Connection::open(paths.workbench_dir().join("state.sqlite3.v5.bak")).unwrap();
        let version: i64 = backup.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, 5, "the backup keeps the old schema");
        let tables: i64 = backup
            .query_row("SELECT count(*) FROM sqlite_master WHERE name = 'project_memories'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tables, 0);
        drop(backup);
        drop(wb);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 第六版的库升级后多出比较的表和请求归属_老数据和备份都在() {
        let (dir, paths) = temp_paths("v6-to-v7");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            for step in [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6] {
                conn.execute_batch(step).unwrap();
            }
            conn.pragma_update(None, "user_version", 6).unwrap();
            conn.execute(
                "INSERT INTO projects (project_id, path, name, created_at, last_seen_at) VALUES ('p1', '/tmp/x', 'x', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_memories (memory_id, project_id, kind, text, created_at, updated_at) \
                 VALUES ('m1', 'p1', 'fact', 'kept', 1, 1)",
                [],
            )
            .unwrap();
        }
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        let memories: i64 =
            wb.read(|c| c.query_row("SELECT count(*) FROM project_memories", [], |r| r.get(0))).unwrap();
        assert_eq!(memories, 1, "the data written before the upgrade is still there");
        let columns: Vec<String> = wb
            .read(|c| {
                c.prepare("SELECT name FROM pragma_table_info('model_requests')")?
                    .query_map([], |r| r.get(0))?
                    .collect()
            })
            .unwrap();
        assert!(columns.iter().any(|name| name == "comparison_id"), "{columns:?}");
        wb.write(|tx| {
            tx.execute("INSERT INTO comparisons VALUES ('c1', 's1', 1, 1, '{}')", []).map_err(db)?;
            Ok(())
        })
        .unwrap();

        let backup = Connection::open(paths.workbench_dir().join("state.sqlite3.v6.bak")).unwrap();
        let version: i64 = backup.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, 6, "the backup keeps the old schema");
        let tables: i64 = backup
            .query_row("SELECT count(*) FROM sqlite_master WHERE name = 'comparisons'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tables, 0);
        let old_columns: i64 = backup
            .query_row(
                "SELECT count(*) FROM pragma_table_info('model_requests') WHERE name = 'comparison_id'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_columns, 0);
        drop(backup);
        drop(wb);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 第七版的库升级后多出独立工作目录的表_老数据和备份都在() {
        let (dir, paths) = temp_paths("v7-to-v8");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            for step in [SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7] {
                conn.execute_batch(step).unwrap();
            }
            conn.pragma_update(None, "user_version", 7).unwrap();
            conn.execute(
                "INSERT INTO projects (project_id, path, name, created_at, last_seen_at) VALUES ('p1', '/tmp/x', 'x', 1, 1)",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO comparisons VALUES ('c1', 's1', 1, 1, '{}')", []).unwrap();
        }
        let wb = Workbench::open(&paths);
        wb.status().unwrap();
        let kept: i64 = wb.read(|c| c.query_row("SELECT count(*) FROM comparisons", [], |r| r.get(0))).unwrap();
        assert_eq!(kept, 1, "the data written before the upgrade is still there");
        assert!(wb.worktrees_all().unwrap().is_empty(), "no worktrees yet");
        let record = WorktreeRecord {
            id: "w1".into(),
            project_id: "p1".into(),
            repo_id: "r1".into(),
            repo_root: "/tmp/x".into(),
            common_dir: "/tmp/x/.git".into(),
            admin_dir: "/tmp/x/.git/worktrees/w1".into(),
            base_oid: "a".repeat(40),
            base_branch: Some("main".into()),
            branch: "djg/w1".into(),
            path: "/tmp/data/worktrees/w1".into(),
            subdir: PathBuf::new(),
            session_id: None,
            run_id: None,
            owner_marker: "marker".into(),
            state: WorktreeState::Active,
            merged_oid: None,
            created_at: 1,
            updated_at: 1,
            origin_dir: "/tmp/x".into(),
        };
        wb.worktree_insert(&record).unwrap();
        assert_eq!(wb.worktrees_all().unwrap(), [record], "a record round-trips through the new table");

        let backup = Connection::open(paths.workbench_dir().join("state.sqlite3.v7.bak")).unwrap();
        let version: i64 = backup.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(version, 7, "the backup keeps the old schema");
        let tables: i64 =
            backup.query_row("SELECT count(*) FROM sqlite_master WHERE name = 'worktrees'", [], |r| r.get(0)).unwrap();
        assert_eq!(tables, 0);
        drop(backup);
        drop(wb);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 更新版本的库只读不改() {
        let (dir, paths) = temp_paths("newer");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            conn.pragma_update(None, "user_version", SCHEMA_VERSION + 5).unwrap();
        }
        let wb = Workbench::open(&paths);
        assert!(wb.status().is_err());
        assert!(wb.write(|_| Ok(())).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 损坏的库保留原文件并可以新建() {
        let (dir, paths) = temp_paths("corrupt");
        std::fs::create_dir_all(paths.workbench_dir()).unwrap();
        std::fs::write(paths.workbench_db(), b"this is not a database at all, definitely not sqlite").unwrap();
        let wb = Workbench::open(&paths);
        assert!(wb.status().is_err());
        let moved = wb.quarantine_corrupt().unwrap();
        assert!(moved.exists(), "the corrupt file must be kept as is");
        wb.status().unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 两个进程式连接同时迁移只执行一次() {
        let (dir, paths) = temp_paths("race");
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let paths = paths.clone();
                std::thread::spawn(move || Workbench::open(&paths).status())
            })
            .collect();
        for h in handles {
            h.join().unwrap().unwrap();
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn 退出进程的未结算请求被恢复() {
        let (dir, paths) = temp_paths("recover");
        let wb = Workbench::open(&paths);
        wb.write(|tx| {
            for (id, state) in [("a", "reserved"), ("b", "dispatched"), ("c", "settled")] {
                tx.execute(
                    "INSERT INTO model_requests (request_id, owner, state, purpose, provider_id, model_id, recipient, started_at) \
                     VALUES (?1, 'dead-owner', ?2, 'chat', 'p', 'm', 'r', 1)",
                    rusqlite::params![id, state],
                )
                .map_err(db)?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(wb.recover_dead_owners().unwrap(), 2);
        let states: Vec<(String, String)> = wb
            .read(|c| {
                c.prepare("SELECT request_id, state FROM model_requests ORDER BY request_id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap();
        assert_eq!(
            states,
            vec![("a".into(), "released".into()), ("b".into(), "uncertain".into()), ("c".into(), "settled".into())]
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
