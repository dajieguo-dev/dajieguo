//! 独立工作目录（方案 P02）：让一个任务在自己的目录和分支里干活，不碰原工作区。
//!
//! 做法是 Git 自己的 worktree：`git worktree add -b <新分支> <目录> <基线提交>`，目录放在数据目录的 `worktrees/` 下。
//! 默认从**已提交**的基线开始，原工作区里没提交的修改不会带过去（创建时会告诉用户有多少）。
//! 独立目录只隔离文件修改，仍然和原仓库共用 Git 对象和一部分配置；所以沙箱只多放开对象库、引用和这个工作树自己的
//! 管理目录，`hooks`、`config` 一直只读（见 `sandbox_grants`）。
//!
//! 安全边界：
//! - 只有这里建出来、登记在状态库里、目录里的所有权标记也对得上的目录，才会被合入或清理；
//! - 清理用 `git worktree remove`（不加 `--force`），并且先自己查一遍：未提交的改动、没跟踪的文件、被忽略的文件
//!   （构建产物之类）、活动终端、正在运行的对话、所有权不明——有一样就拒绝，什么都不删；
//! - 合入只合回创建时所在的分支，原工作目录有未提交的改动或已经换了分支就拒绝；冲突就撤销这次合并、原样停下；
//! - 从不自动 stash、强制移除、推送，也从不删分支（清理目录之后分支保留，用户随时能接着用）；
//! - 建目录时不运行仓库里的 git 钩子：仓库里的钩子可能来自别人，建目录不该顺带执行它们。
//!
//! 同一个仓库的管理操作在应用内串行；另一个进程里的 git 靠 git 自己的锁文件。全是阻塞调用，只能放在后台线程里跑。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;

use crate::git::{self, LOCAL_TIMEOUT, MAX_OUTPUT, exclusive, run, run_in};
use crate::paths::AppPaths;
use crate::workbench::{Workbench, WorktreeRecord, WorktreeState, canonical};

/// 建目录要检出整棵树，大仓库可能要好几分钟。
const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
/// 估算出来的检出体积之外，再留这么多空闲空间。
const HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
/// 所有权标记文件：放在 git 给这个工作树建的管理目录里（不在工作目录里，不会被提交）。
const MARKER_FILE: &str = "djg-owner";
const BRANCH_PREFIX: &str = "djg";
/// 文件变化列表最多列这么多个。
const MAX_DELTAS: usize = 500;

// ---- 同仓库串行 ---------------------------------------------------------------------------------

fn repo_lock(common: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    LOCKS.lock().entry(canonical(common)).or_default().clone()
}

// ---- 小工具 -------------------------------------------------------------------------------------

fn same_path(a: &Path, b: &Path) -> bool {
    canonical(a) == canonical(b)
}

/// 跑一条 git，返回去掉首尾空白的标准输出。
fn out(dir: &Path, args: &[&str]) -> Result<String, String> {
    run(dir, args).map(|text| text.trim().to_string())
}

/// 跑一条 git，只关心成功与否（退出码 0）；git 本身都跑不起来也算「不是」。
fn ok(dir: &Path, args: &[&str]) -> bool {
    run_in(dir, args, LOCAL_TIMEOUT, false).is_ok_and(|r| r.code == 0)
}

fn repo_id(common: &Path) -> String {
    // FNV-1a：只要稳定、够散，不需要密码学强度
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical(common).to_string_lossy().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 仓库名里只留字母、数字、`_`、`.`，别的换成 `-`；目录名要在各个系统上都安全。
fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s: String = s.trim_matches(|c| c == '-' || c == '.').chars().take(40).collect();
    if s.is_empty() { "repo".to_string() } else { s }
}

fn private_dirs(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn free_bytes(dir: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let mut probe = dir;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` 是纯 C 结构体，全零是合法的初始值；`path` 是以 NUL 结尾的有效路径，
    // 调用只往我们给的 `stat` 里写，不保留任何指针。
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: 同上。
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// 其他系统暂时不查剩余空间（建目录失败时 git 自己会报磁盘满）。
#[cfg(not(unix))]
fn free_bytes(_dir: &Path) -> Option<u64> {
    None
}

/// 剩余空间够不够检出这棵树：估算值再放宽两成、加上一点余量。任何一个数不知道就当够。
fn enough_space(free: Option<u64>, need: Option<u64>) -> bool {
    match (free, need) {
        (Some(free), Some(need)) => free >= need.saturating_add(need / 5).saturating_add(HEADROOM_BYTES),
        _ => true,
    }
}

fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

// ---- 探测与预检 ---------------------------------------------------------------------------------

/// 一个文件夹在 Git 仓库里的位置。
struct Located {
    toplevel: PathBuf,
    common_dir: PathBuf,
}

fn locate(dir: &Path) -> Result<Located, String> {
    let r = run_in(dir, &["rev-parse", "--show-toplevel", "--git-common-dir"], LOCAL_TIMEOUT, false)?;
    if r.code != 0 {
        let text = format!("{}{}", r.stderr, r.stdout);
        return Err(if text.contains("not a git repository") {
            ::djg_l10n::t!("这个文件夹不在 Git 仓库里，建不了独立工作目录。").to_string()
        } else if text.contains("must be run in a work tree") {
            ::djg_l10n::t!("这是个裸仓库，没有工作目录，建不了独立工作目录。").to_string()
        } else {
            git::failure(&r)
        });
    }
    let mut lines = r.stdout.lines();
    let (Some(top), Some(common)) = (lines.next(), lines.next()) else {
        return Err(::djg_l10n::t!("读不出这个仓库的位置。").to_string());
    };
    // `--git-common-dir` 在仓库根里会写成相对路径（`.git`），按运行的目录解析
    let common = if Path::new(common).is_absolute() { PathBuf::from(common) } else { dir.join(common) };
    Ok(Located { toplevel: PathBuf::from(top), common_dir: canonical(&common) })
}

/// 一次便宜的探测：给输入框上的「独立工作目录」开关决定要不要出现。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Probe {
    pub toplevel: PathBuf,
    pub branch: Option<String>,
    pub has_commits: bool,
}

/// 文件夹在不在（有工作目录的）Git 仓库里；不在、git 跑不起来都是 `None`。
pub fn probe(dir: &Path) -> Option<Probe> {
    let located = locate(dir).ok()?;
    let branch = out(dir, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|b| !b.is_empty());
    Some(Probe { toplevel: located.toplevel, branch, has_commits: ok(dir, &["rev-parse", "--verify", "-q", "HEAD"]) })
}

/// 原工作目录里还没提交的改动数：(已跟踪文件的改动, 没跟踪的新文件)。它们不会带进独立目录，输入框上要先告诉用户。
pub fn pending_changes(dir: &Path) -> Option<(usize, usize)> {
    counts(dir).ok().map(|(modified, untracked, _)| (modified, untracked))
}

/// 已经存在的工作树（`git worktree list`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Linked {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub locked: bool,
    pub prunable: bool,
}

fn list_worktrees(dir: &Path) -> Result<Vec<Linked>, String> {
    let text = run(dir, &["worktree", "list", "--porcelain"])?;
    let mut list: Vec<Linked> = Vec::new();
    let mut current: Option<Linked> = None;
    for line in text.lines() {
        if line.is_empty() {
            list.extend(current.take());
            continue;
        }
        let (key, value) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                list.extend(current.take());
                current = Some(Linked {
                    path: PathBuf::from(value),
                    head: String::new(),
                    branch: None,
                    locked: false,
                    prunable: false,
                });
            }
            "HEAD" => {
                if let Some(c) = &mut current {
                    c.head = value.to_string();
                }
            }
            "branch" => {
                if let Some(c) = &mut current {
                    c.branch = value.strip_prefix("refs/heads/").map(str::to_string);
                }
            }
            "locked" => {
                if let Some(c) = &mut current {
                    c.locked = true;
                }
            }
            "prunable" => {
                if let Some(c) = &mut current {
                    c.prunable = true;
                }
            }
            _ => {}
        }
    }
    list.extend(current);
    Ok(list)
}

/// 工作区里的改动数：(已跟踪文件的改动, 没跟踪的新文件, 冲突)。只数、不列名，也不管被忽略的。
fn counts(dir: &Path) -> Result<(usize, usize, usize), String> {
    let text = run(dir, &["status", "--porcelain=v1", "-z", "--untracked-files=normal"])?;
    let (mut modified, mut untracked, mut conflicted) = (0, 0, 0);
    let mut tokens = text.split('\0').filter(|t| !t.is_empty());
    while let Some(token) = tokens.next() {
        let xy = token.get(..2).unwrap_or("");
        match xy {
            "??" => untracked += 1,
            "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => conflicted += 1,
            _ => modified += 1,
        }
        // 重命名、复制后面跟着原路径
        if xy.contains('R') || xy.contains('C') {
            tokens.next();
        }
    }
    Ok((modified, untracked, conflicted))
}

/// 总字节数：`git ls-tree -r -l HEAD` 的第四列加起来。输出被截断（巨型仓库）就不估了。
fn tracked_bytes(dir: &Path) -> Option<u64> {
    let r = run_in(dir, &["ls-tree", "--full-tree", "-r", "-l", "-z", "HEAD"], LOCAL_TIMEOUT, false).ok()?;
    if r.code != 0 || r.stdout.len() + 64 * 1024 >= MAX_OUTPUT {
        return None;
    }
    let mut total: u64 = 0;
    for entry in r.stdout.split('\0').filter(|e| !e.is_empty()) {
        // `<mode> <type> <oid> <size>\t<path>`；子模块的大小是 `-`
        let Some((meta, _)) = entry.split_once('\t') else { continue };
        if let Some(size) = meta.split_whitespace().nth(3).and_then(|s| s.parse::<u64>().ok()) {
            total = total.saturating_add(size);
        }
    }
    Some(total)
}

/// 建独立目录之前对仓库的检查结果。
#[derive(Clone, Debug)]
pub struct Preflight {
    pub repo_root: PathBuf,
    /// 项目文件夹在仓库里的相对位置（项目就是仓库根时为空）。
    pub subdir: PathBuf,
    pub common_dir: PathBuf,
    /// 基线：现在 HEAD 指向的提交。
    pub head_oid: String,
    pub head_branch: Option<String>,
    /// 原工作区里还没提交的修改和没跟踪的新文件各有多少：它们不会带进独立目录。
    pub modified: usize,
    pub untracked: usize,
    /// 仓库里已经有的其他工作树（不含主工作树）。
    pub others: Vec<Linked>,
    pub need_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
}

/// 检查仓库、基线提交、未提交改动、磁盘空间和已有的工作树。`root` 是独立目录要建在哪里。
/// 不合格（不是仓库、还没有提交、空间不够）返回要告诉用户的话。
pub fn inspect(dir: &Path, root: &Path) -> Result<Preflight, String> {
    let located = locate(dir)?;
    let head_oid = out(dir, &["rev-parse", "--verify", "-q", "HEAD^{commit}"]).unwrap_or_default();
    if head_oid.is_empty() {
        return Err(::djg_l10n::t!("这个仓库还没有任何提交，没有可以作为起点的基线。先提交一次再试。").to_string());
    }
    let head_branch = out(dir, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|b| !b.is_empty());
    let (modified, untracked, _) = counts(dir)?;
    let repo_root = canonical(&located.toplevel);
    let subdir = canonical(dir).strip_prefix(&repo_root).map(Path::to_path_buf).unwrap_or_default();
    let others = list_worktrees(dir)?
        .into_iter()
        .filter(|w| !same_path(&w.path, &located.toplevel) && !same_path(&w.path, &repo_root))
        .collect();
    let need_bytes = tracked_bytes(dir);
    let free = free_bytes(root);
    if !enough_space(free, need_bytes) {
        let (free, need) = (free.unwrap_or(0), need_bytes.unwrap_or(0));
        return Err(::djg_l10n::t!(
            "磁盘剩余空间不够：独立目录大约要 {need} MB，现在只剩 {free} MB。";
            need: mib(need), free: mib(free)
        ));
    }
    Ok(Preflight {
        repo_root,
        subdir,
        common_dir: located.common_dir,
        head_oid,
        head_branch,
        modified,
        untracked,
        others,
        need_bytes,
        free_bytes: free,
    })
}

// ---- 创建 ---------------------------------------------------------------------------------------

/// 建好的独立目录，以及没带进去的东西各有多少。
#[derive(Clone, Debug)]
pub struct Created {
    pub record: WorktreeRecord,
    pub modified: usize,
    pub untracked: usize,
}

fn branch_exists(dir: &Path, branch: &str) -> bool {
    ok(dir, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

/// 建了一半出了岔子：把这次自己建出来的东西撤掉。分支还停在基线上、没人动过才删。
fn rollback(repo_root: &Path, path: &Path, branch: &str, base_oid: &str) {
    // 先记下管理目录在哪：目录删掉之后就读不到了
    let admin = std::fs::read_to_string(path.join(".git"))
        .ok()
        .and_then(|link| link.trim().strip_prefix("gitdir:").map(|p| PathBuf::from(p.trim())));
    let _ = run_in(repo_root, &["worktree", "remove", "--force", &path.to_string_lossy()], LOCAL_TIMEOUT, false);
    if path.exists() {
        let _ = std::fs::remove_dir_all(path);
    }
    if let Some(admin) = admin
        && admin.is_dir()
        && std::fs::read_to_string(admin.join("gitdir"))
            .is_ok_and(|g| same_path(Path::new(g.trim()), &path.join(".git")))
    {
        let _ = std::fs::remove_dir_all(&admin);
    }
    if out(repo_root, &["rev-parse", "--verify", "-q", &format!("refs/heads/{branch}")])
        .is_ok_and(|tip| tip == base_oid)
    {
        let _ = run_in(repo_root, &["branch", "-D", branch], LOCAL_TIMEOUT, false);
    }
}

/// 为 `dir`（原工作目录）所在的仓库建一个独立工作目录：专用分支、专用目录，记进状态库，登记成原项目的别名。
pub fn create(wb: &Workbench, paths: &AppPaths, dir: &Path) -> Result<Created, String> {
    let root = paths.worktrees_dir();
    let lock = repo_lock(&locate(dir)?.common_dir);
    let _guard = lock.lock();
    // 拿到锁之后再查：等锁的时候别人可能已经提交了新的基线
    let pre = inspect(dir, &root)?;
    let project = wb.project_for(dir)?;
    let repo = repo_id(&pre.common_dir);
    let repo_name = pre.repo_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    private_dirs(&root).map_err(|e| ::djg_l10n::t!("无法创建 {dir}：{e}"; dir: root.display(), e: e))?;
    // 不运行钩子：建目录时 git 会跑 post-checkout，而钩子可能是别人放进仓库的
    let no_hooks = root.join(".no-hooks");
    private_dirs(&no_hooks).map_err(|e| ::djg_l10n::t!("无法创建 {dir}：{e}"; dir: no_hooks.display(), e: e))?;
    let hooks_off = format!("core.hooksPath={}", no_hooks.display());

    let mut chosen = None;
    for _ in 0..8 {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let suffix: String = uuid::Uuid::new_v4().simple().to_string().chars().take(4).collect();
        let candidate_branch = format!("{BRANCH_PREFIX}/{stamp}-{suffix}");
        let candidate_path =
            root.join(format!("{}-{}", slug(&repo_name), &repo[..8])).join(format!("{stamp}-{suffix}"));
        if !branch_exists(&pre.repo_root, &candidate_branch) && !candidate_path.exists() {
            chosen = Some((candidate_branch, candidate_path));
            break;
        }
    }
    let Some((branch, path)) = chosen else {
        return Err(::djg_l10n::t!("无法为独立工作目录分配唯一分支名，请稍后重试。").to_string());
    };
    if let Some(parent) = path.parent() {
        private_dirs(parent).map_err(|e| ::djg_l10n::t!("无法创建 {dir}：{e}"; dir: parent.display(), e: e))?;
    }
    let path_text = path.to_string_lossy().into_owned();
    let added = run_in(
        &pre.repo_root,
        &["-c", &hooks_off, "worktree", "add", "-b", &branch, &path_text, &pre.head_oid],
        CREATE_TIMEOUT,
        false,
    );
    match added {
        Ok(r) if r.code == 0 => {}
        Ok(r) => {
            rollback(&pre.repo_root, &path, &branch, &pre.head_oid);
            return Err(git::failure(&r));
        }
        Err(e) => {
            rollback(&pre.repo_root, &path, &branch, &pre.head_oid);
            return Err(e);
        }
    }
    let fail = |reason: String| {
        rollback(&pre.repo_root, &path, &branch, &pre.head_oid);
        reason
    };

    let path = canonical(&path);
    let admin = match out(&path, &["rev-parse", "--absolute-git-dir"]) {
        Ok(admin) => canonical(Path::new(&admin)),
        Err(e) => return Err(fail(e)),
    };
    if !admin.starts_with(pre.common_dir.join("worktrees")) {
        return Err(fail(::djg_l10n::t!("git 建出来的工作树不在预期的位置，已撤销。").to_string()));
    }
    if out(&path, &["rev-parse", "HEAD"]).is_ok_and(|head| head != pre.head_oid) {
        return Err(fail(::djg_l10n::t!("新目录里的提交和基线对不上，已撤销。").to_string()));
    }
    let marker = uuid::Uuid::new_v4().simple().to_string();
    if let Err(e) = std::fs::write(admin.join(MARKER_FILE), &marker) {
        return Err(fail(::djg_l10n::t!("无法写入所有权标记：{e}"; e: e)));
    }
    // 项目在子目录里时，会话从独立目录里的同一个子目录开始；基线里没有这个目录就从仓库根开始
    let subdir = if pre.subdir.as_os_str().is_empty() || path.join(&pre.subdir).is_dir() {
        pre.subdir.clone()
    } else {
        PathBuf::new()
    };
    let now = chrono::Utc::now().timestamp_millis();
    let record = WorktreeRecord {
        id: uuid::Uuid::now_v7().to_string(),
        project_id: project.clone(),
        repo_id: repo,
        repo_root: pre.repo_root.clone(),
        common_dir: pre.common_dir.clone(),
        admin_dir: admin,
        base_oid: pre.head_oid.clone(),
        base_branch: pre.head_branch.clone(),
        branch: branch.clone(),
        path,
        subdir,
        session_id: None,
        run_id: None,
        owner_marker: marker,
        state: WorktreeState::Active,
        merged_oid: None,
        created_at: now,
        updated_at: now,
        origin_dir: dir.to_path_buf(),
    };
    if let Err(e) = wb.worktree_insert(&record) {
        return Err(fail(e));
    }
    if let Err(e) = wb.alias_project(&record.workspace(), &project) {
        log::warn!("独立目录没能登记成原项目的别名：{e}");
    }
    Ok(Created { record, modified: pre.modified, untracked: pre.untracked })
}

// ---- 状态 ---------------------------------------------------------------------------------------

/// 原工作目录（合入的目标）现在的样子。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    pub exists: bool,
    pub branch: Option<String>,
    pub modified: usize,
    pub conflicted: usize,
    /// 正在合并、变基、拣选中途。
    pub busy: bool,
}

/// 一个独立目录现在的样子。读不出来的项保持默认（按「不满足」处理，宁可拒绝）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// 目录还在。
    pub exists: bool,
    /// git 还认它是一个工作树。
    pub registered: bool,
    pub locked: bool,
    /// 目录的所有权标记和状态库里的对得上。
    pub owner_ok: bool,
    pub branch_exists: bool,
    /// 里面现在所在的分支（用户可能切走了）。
    pub head_branch: Option<String>,
    /// 分支比基线多的提交数。
    pub ahead: u32,
    /// 已跟踪文件里还没提交的改动、没跟踪的新文件、冲突。
    pub modified: usize,
    pub untracked: usize,
    pub conflicted: usize,
    /// 被 `.gitignore` 忽略的路径（构建产物之类）。
    pub ignored: Vec<PathBuf>,
    /// 正在合并、变基、拣选中途。
    pub busy: bool,
    /// 分支上的提交都已经在原分支里。
    pub merged: bool,
    pub origin: Origin,
}

fn operation_in_progress(dir: &Path) -> bool {
    ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"].iter().any(|name| {
        out(dir, &["rev-parse", "--git-path", name]).is_ok_and(|p| {
            let p = Path::new(&p);
            (if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }).exists()
        })
    }) || ["rebase-merge", "rebase-apply"].iter().any(|name| {
        out(dir, &["rev-parse", "--git-path", name]).is_ok_and(|p| {
            let p = Path::new(&p);
            (if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }).exists()
        })
    })
}

fn origin_state(rec: &WorktreeRecord) -> Origin {
    let dir = &rec.repo_root;
    if !dir.is_dir() {
        return Origin::default();
    }
    let (modified, _, conflicted) = counts(dir).unwrap_or((usize::MAX, 0, 0));
    Origin {
        exists: true,
        branch: out(dir, &["symbolic-ref", "-q", "--short", "HEAD"]).ok().filter(|b| !b.is_empty()),
        modified,
        conflicted,
        busy: operation_in_progress(dir),
    }
}

pub fn marker_ok(rec: &WorktreeRecord) -> bool {
    std::fs::read_to_string(rec.admin_dir.join(MARKER_FILE)).is_ok_and(|m| m.trim() == rec.owner_marker)
}

/// 查一个独立目录现在的样子。要跑好几条 git，放在后台线程里。
pub fn report(rec: &WorktreeRecord) -> Report {
    let mut report = Report { exists: rec.path.is_dir(), owner_ok: marker_ok(rec), ..Report::default() };
    // 原工作目录没了，就从公共目录里问
    let anchor = if rec.repo_root.is_dir() { rec.repo_root.clone() } else { rec.common_dir.clone() };
    if let Ok(list) = list_worktrees(&anchor)
        && let Some(found) = list.iter().find(|w| same_path(&w.path, &rec.path))
    {
        report.registered = true;
        report.locked = found.locked;
    }
    report.branch_exists = branch_exists(&anchor, &rec.branch);
    if report.branch_exists {
        let range = format!("{}..{}", rec.base_oid, rec.branch);
        report.ahead = out(&anchor, &["rev-list", "--count", &range]).ok().and_then(|n| n.parse().ok()).unwrap_or(0);
        if let Some(base) = &rec.base_branch {
            report.merged = ok(&anchor, &["merge-base", "--is-ancestor", &rec.branch, base]);
        }
    }
    if report.exists
        && let Ok(Some(status)) = git::status(&rec.path)
    {
        report.head_branch = status.branch.clone();
        report.modified = status.changes.iter().filter(|c| !c.untracked() && !c.conflicted()).count();
        report.untracked = status.changes.iter().filter(|c| c.untracked()).count();
        report.conflicted = status.conflicts().count();
        report.busy = operation_in_progress(&rec.path);
        report.ignored = status.ignored;
    }
    report.origin = origin_state(rec);
    report
}

/// 一个文件相对基线的变化。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDelta {
    pub path: String,
    /// `M` 修改、`A` 新增、`D` 删除、`T` 类型变化、`?` 还没跟踪的新文件。
    pub status: char,
    /// 新增、删除的行数；二进制文件和没跟踪的文件没有。
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

/// 独立目录相对基线改了哪些文件（已提交的、暂存的、没暂存的都算，再加上没跟踪的新文件）。
/// 最多列 `MAX_DELTAS` 个，第二项说有没有被截掉。
pub fn changes(rec: &WorktreeRecord) -> Result<(Vec<FileDelta>, bool), String> {
    let dir = &rec.path;
    let kinds = run(dir, &["diff", "--no-renames", "--name-status", "-z", &rec.base_oid])?;
    let sizes_text = run(dir, &["diff", "--no-renames", "--numstat", "-z", &rec.base_oid])?;
    let mut sizes: HashMap<&str, (Option<u32>, Option<u32>)> = HashMap::new();
    for entry in sizes_text.split('\0').filter(|e| !e.is_empty()) {
        let mut parts = entry.splitn(3, '\t');
        if let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next()) {
            sizes.insert(path, (added.parse().ok(), removed.parse().ok()));
        }
    }
    let mut deltas = Vec::new();
    let mut tokens = kinds.split('\0').filter(|t| !t.is_empty());
    while let (Some(code), Some(path)) = (tokens.next(), tokens.next()) {
        let (added, removed) = sizes.get(path).copied().unwrap_or((None, None));
        deltas.push(FileDelta { path: path.to_string(), status: code.chars().next().unwrap_or('M'), added, removed });
    }
    let others = run(dir, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path in others.split('\0').filter(|p| !p.is_empty()) {
        deltas.push(FileDelta { path: path.to_string(), status: '?', added: None, removed: None });
    }
    deltas.sort_by(|a, b| a.path.cmp(&b.path));
    let truncated = deltas.len() > MAX_DELTAS;
    deltas.truncate(MAX_DELTAS);
    Ok((deltas, truncated))
}

// ---- 能不能合入、能不能清理 ---------------------------------------------------------------------

fn names(paths: &[PathBuf], base: &Path) -> String {
    let shown: Vec<String> =
        paths.iter().take(3).map(|p| p.strip_prefix(base).unwrap_or(p).to_string_lossy().into_owned()).collect();
    let more = paths.len().saturating_sub(shown.len());
    let joined = shown.join(::djg_l10n::t!("、"));
    if more > 0 { ::djg_l10n::t!("{}…（共 {} 个）", joined, paths.len()) } else { joined }
}

/// 这个独立目录现在不能合入的原因；空就是可以。
pub fn merge_blockers(rec: &WorktreeRecord, report: &Report) -> Vec<String> {
    let mut why = Vec::new();
    match rec.state {
        WorktreeState::Merged => {
            why.push(::djg_l10n::t!("已经合入过了。").to_string());
            return why;
        }
        WorktreeState::Removed => {
            why.push(::djg_l10n::t!("这个独立目录已经清理过了。").to_string());
            return why;
        }
        WorktreeState::Active => {}
    }
    if !report.owner_ok {
        why.push(::djg_l10n::t!("无法确认这个目录是大结果建的（所有权标记对不上），不会替你合入。").to_string());
    }
    if !report.exists || !report.registered {
        why.push(::djg_l10n::t!("独立目录已经不在，或者 git 不再认它是工作树了。").to_string());
    }
    if !report.branch_exists {
        why.push(::djg_l10n::t!("分支 {branch} 已经不在了。"; branch: &rec.branch));
    }
    let Some(base) = &rec.base_branch else {
        why.push(
            ::djg_l10n::t!("创建时原工作目录是游离 HEAD（不在任何分支上），没有可以合回去的分支。请自己用 git 处理分支 {branch}。"; branch: &rec.branch),
        );
        return why;
    };
    if report.conflicted > 0 || report.busy {
        why.push(::djg_l10n::t!("独立目录里还有没解决的冲突，或者有合并、变基没做完。").to_string());
    }
    if report.modified > 0 {
        why.push(
            ::djg_l10n::t!("独立目录里还有 {n} 个文件的改动没提交，合入只会带走已提交的内容。先提交，或者放弃它们。"; n: report.modified),
        );
    }
    if report.ahead == 0 && report.branch_exists {
        why.push(::djg_l10n::t!("分支上还没有新的提交，没有东西可以合入。").to_string());
    }
    if !report.origin.exists {
        why.push(::djg_l10n::t!("原工作目录已经不在了：{dir}"; dir: rec.repo_root.display()));
    } else {
        if report.origin.branch.as_ref() != Some(base) {
            let now = report.origin.branch.clone().unwrap_or_else(|| ::djg_l10n::t!("（游离 HEAD）").to_string());
            why.push(
                ::djg_l10n::t!("原工作目录现在在 {now}，创建时在 {base}。先在原工作目录切回 {base} 再合入。"; now: now, base: base),
            );
        }
        if report.origin.modified > 0 || report.origin.conflicted > 0 {
            why.push(
                ::djg_l10n::t!("原工作目录里有 {n} 个文件的改动没提交，合入前先处理它们。"; n: report.origin.modified.max(report.origin.conflicted)),
            );
        }
        if report.origin.busy {
            why.push(::djg_l10n::t!("原工作目录里有合并、变基或拣选没做完，先处理它。").to_string());
        }
    }
    why
}

/// 这个独立目录现在不能清理的原因；空就是可以。`in_use` 是界面查出来的使用情况（活动终端、正在运行的对话）。
pub fn removal_blockers(rec: &WorktreeRecord, report: &Report, in_use: &[String]) -> Vec<String> {
    let mut why = Vec::new();
    if rec.state == WorktreeState::Removed {
        why.push(::djg_l10n::t!("这个独立目录已经清理过了。").to_string());
        return why;
    }
    if !report.exists {
        return why;
    }
    if !report.owner_ok {
        why.push(
            ::djg_l10n::t!("无法确认这个目录是大结果建的（所有权标记对不上），不会自动删除。请自己确认后手动处理：{dir}"; dir: rec.path.display()),
        );
        return why;
    }
    if !report.registered {
        why.push(::djg_l10n::t!("git 不再认这个目录是工作树了，不会自动删除。请自己确认后手动处理。").to_string());
        return why;
    }
    if report.locked {
        why.push(::djg_l10n::t!("这个工作树被 git worktree lock 锁住了，不会自动删除。").to_string());
    }
    why.extend(in_use.iter().cloned());
    if report.conflicted > 0 || report.busy {
        why.push(::djg_l10n::t!("里面还有没解决的冲突，或者有合并、变基没做完。").to_string());
    }
    if report.modified > 0 {
        why.push(::djg_l10n::t!("有 {n} 个文件的改动还没提交。"; n: report.modified));
    }
    if report.untracked > 0 {
        why.push(::djg_l10n::t!("有 {n} 个没跟踪的新文件。"; n: report.untracked));
    }
    if !report.ignored.is_empty() {
        why.push(
            ::djg_l10n::t!("有被忽略的文件（构建产物之类）：{list}。它们不会被自动删除，要清理请自己确认后手动删除这个目录。"; list: names(&report.ignored, &rec.path)),
        );
    }
    why
}

// ---- 合入 ---------------------------------------------------------------------------------------

/// 把独立目录的分支合回创建时所在的分支（在原工作目录里做，`--no-ff`）。返回合入后的提交。
/// 有冲突就撤销这次合并、原样停下，错误里列出冲突的文件。不推送，不删分支、不清理目录。
pub fn merge(wb: &Workbench, id: &str) -> Result<String, String> {
    let initial = wb.worktree(id)?.ok_or_else(|| ::djg_l10n::t!("没有找到这个独立目录的记录。").to_string())?;
    let lock = repo_lock(&initial.common_dir);
    let _guard = lock.lock();
    // 拿到仓库锁后重读数据库，消除并发 merge/remove 的 TOCTOU 竞态。
    let rec = wb.worktree(id)?.ok_or_else(|| ::djg_l10n::t!("没有找到这个独立目录的记录。").to_string())?;
    let report = report(&rec);
    let blockers = merge_blockers(&rec, &report);
    if !blockers.is_empty() {
        return Err(blockers.join("\n"));
    }
    let dir = &rec.repo_root;
    // 整个合并、冲突检测与 merge --abort 均在 exclusive 内执行，防止与 Git 面板并发竞争 index.lock。
    let merged = exclusive(|| -> Result<String, String> {
        let before = out(dir, &["rev-parse", "HEAD"])?;
        let result = run_in(dir, &["merge", "--no-ff", "--no-edit", &rec.branch], LOCAL_TIMEOUT, false)?;
        if result.code != 0 {
            let conflicts = out(dir, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            // 合并真的开始了（留下了 MERGE_HEAD）才需要撤销；一开始就被拒绝的什么都没动
            let started = ok(dir, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]);
            let aborted = started && ok(dir, &["merge", "--abort"]);
            let unchanged = out(dir, &["rev-parse", "HEAD"]).is_ok_and(|head| head == before);
            let mut text = if conflicts.is_empty() {
                ::djg_l10n::t!("合入没有成功：{detail}"; detail: git::failure(&result))
            } else {
                let files: Vec<&str> = conflicts.lines().take(8).collect();
                ::djg_l10n::t!("合入时有冲突，已经停下：{files}。"; files: files.join(::djg_l10n::t!("、")))
            };
            let outcome = if unchanged && (aborted || !started) {
                ::djg_l10n::t!(
                    "这次合并没有改动原工作目录和分支。请在独立目录里先解决冲突（比如先把原分支合进来）再试。"
                )
            } else {
                ::djg_l10n::t!("没能自动撤销这次合并，请到原工作目录里用 git merge --abort 处理。")
            };
            text.push('\n');
            text.push_str(outcome);
            return Err(text);
        }
        out(dir, &["rev-parse", "HEAD"])
    })?;
    wb.worktree_set_state(&rec.id, WorktreeState::Merged, Some(&merged))?;
    Ok(merged)
}

// ---- 清理 ---------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// 目录已经删掉，分支保留。
    Removed,
    /// 目录早就不在了（用户自己删的），只是把记录标成已清理。
    AlreadyGone,
}

/// 清理独立目录：所有检查都过了才用 `git worktree remove` 删（不加 `--force`），分支保留。
pub fn remove(wb: &Workbench, paths: &AppPaths, id: &str, in_use: &[String]) -> Result<Removal, String> {
    let initial = wb.worktree(id)?.ok_or_else(|| ::djg_l10n::t!("没有找到这个独立目录的记录。").to_string())?;
    let lock = repo_lock(&initial.common_dir);
    let _guard = lock.lock();
    // 拿到仓库锁后重读数据库，避免并发 merge/remove 读到过期状态。
    let rec = wb.worktree(id)?.ok_or_else(|| ::djg_l10n::t!("没有找到这个独立目录的记录。").to_string())?;
    // 只清理大结果自己的目录：路径必须在数据目录的 worktrees/ 下面，符号链接指到别处的不算
    let managed = canonical(&paths.worktrees_dir());
    if !canonical(&rec.path).starts_with(&managed) || canonical(&rec.path) == managed {
        return Err(::djg_l10n::t!("这个目录不在大结果管理的位置，不会自动删除：{dir}"; dir: rec.path.display()));
    }
    let report = report(&rec);
    let blockers = removal_blockers(&rec, &report, in_use);
    if !blockers.is_empty() {
        return Err(blockers.join("\n"));
    }
    if !report.exists {
        wb.worktree_set_state(&rec.id, WorktreeState::Removed, None)?;
        return Ok(Removal::AlreadyGone);
    }
    let anchor = if rec.repo_root.is_dir() { rec.repo_root.clone() } else { rec.common_dir.clone() };
    run(&anchor, &["worktree", "remove", &rec.path.to_string_lossy()])?;
    if rec.path.exists() {
        return Err(::djg_l10n::t!("git 没能删干净这个目录：{dir}"; dir: rec.path.display()));
    }
    wb.worktree_set_state(&rec.id, WorktreeState::Removed, None)?;
    Ok(Removal::Removed)
}

// ---- 沙箱 ---------------------------------------------------------------------------------------

/// 在独立目录里跑命令时，沙箱要多放开、多保护的路径。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grants {
    pub writable: Vec<PathBuf>,
    pub protected: Vec<PathBuf>,
}

/// 独立目录里的 git 要写原仓库的对象库、引用和自己的管理目录；`hooks`、`config` 照旧只读，
/// 目录里的 `.git` 文件（指向管理目录）也不许改。凭据来自状态库里的登记和现场的 `.git` 文件、所有权标记，
/// 三者对不上就一样都不放开：目录里随手放一个指向别处的 `.git` 文件，换不到任何写权限。
pub fn sandbox_grants(rec: &WorktreeRecord) -> Option<Grants> {
    if rec.state == WorktreeState::Removed || !marker_ok(rec) {
        return None;
    }
    let link = std::fs::read_to_string(rec.path.join(".git")).ok()?;
    let target = PathBuf::from(link.trim().strip_prefix("gitdir:")?.trim());
    let target = if target.is_absolute() { target } else { rec.path.join(target) };
    let (admin, common) = (canonical(&rec.admin_dir), canonical(&rec.common_dir));
    if canonical(&target) != admin || !admin.starts_with(common.join("worktrees")) {
        return None;
    }
    // 反过来也要对上：管理目录里记着的 `.git` 文件，就是这个目录里的那一个
    let back = std::fs::read_to_string(admin.join("gitdir")).ok()?;
    if !same_path(Path::new(back.trim()), &rec.path.join(".git")) {
        return None;
    }
    Some(Grants {
        writable: vec![admin.clone(), common.join("objects"), common.join("refs"), common.join("logs")],
        protected: vec![
            common.join("hooks"),
            common.join("config"),
            admin.join("config.worktree"),
            rec.path.join(".git"),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个临时的仓库（`app/`）、数据目录（`data/`）和内存里的状态库；用完整个目录一起删掉。
    struct World {
        dir: PathBuf,
        repo: PathBuf,
        paths: AppPaths,
        wb: Arc<Workbench>,
    }

    impl Drop for World {
        fn drop(&mut self) {
            // 先让 git 忘掉工作树再删目录：目录里的 `.git` 文件指回仓库，删的顺序无所谓，但别留垃圾
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        run(dir, args).unwrap_or_else(|e| panic!("git {args:?} in {}: {e}", dir.display())).trim().to_string()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    fn commit_all(dir: &Path, message: &str) {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", message]);
    }

    /// 没有 git 的机器上跳过（返回 `None`）。
    fn world(tag: &str) -> Option<World> {
        world_in(&canonical(&std::env::temp_dir()), tag)
    }

    fn world_in(base: &Path, tag: &str) -> Option<World> {
        if !git::available() {
            return None;
        }
        let dir = base.join(format!("djg-wt-{tag}-{}", uuid::Uuid::new_v4()));
        let repo = dir.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        // `core.autocrlf` 一定要关：Windows 上的 Git 默认会把检出的文件换成 CRLF，测试里写什么就该读到什么
        for (key, value) in [
            ("user.name", "tester"),
            ("user.email", "tester@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            git(&repo, &["config", key, value]);
        }
        write(&repo.join("a.txt"), "one\n");
        write(&repo.join("src/lib.rs"), "fn main() {}\n");
        write(&repo.join(".gitignore"), "target/\n*.log\n");
        commit_all(&repo, "init");
        Some(World { paths: AppPaths::at(dir.join("data")), wb: Workbench::in_memory(), dir, repo })
    }

    fn made(w: &World) -> Created {
        create(&w.wb, &w.paths, &w.repo).unwrap()
    }

    #[test]
    fn 探测_仓库里有分支和提交_普通文件夹不是仓库() {
        let Some(w) = world("probe") else { return };
        let probe = probe(&w.repo).unwrap();
        assert_eq!((probe.branch.as_deref(), probe.has_commits), (Some("main"), true));
        assert_eq!(canonical(&probe.toplevel), canonical(&w.repo));
        // 子目录也认得出来
        assert!(super::probe(&w.repo.join("src")).is_some());
        let plain = w.dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(super::probe(&plain), None);
        // 还没有提交的新仓库：是仓库，但没有基线
        let empty = w.dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        git(&empty, &["init", "-q", "-b", "main"]);
        let probe = super::probe(&empty).unwrap();
        assert!(!probe.has_commits);
    }

    #[test]
    fn 预检_数出没提交的修改和没跟踪的文件_列出已有的工作树() {
        let Some(w) = world("inspect") else { return };
        write(&w.repo.join("a.txt"), "changed\n");
        write(&w.repo.join("new.txt"), "x\n");
        write(&w.repo.join("scratch.log"), "ignored\n");
        let other = w.dir.join("other-wt");
        git(&w.repo, &["worktree", "add", "-q", "-b", "side", &other.to_string_lossy()]);
        let pre = inspect(&w.repo, &w.paths.worktrees_dir()).unwrap();
        assert_eq!((pre.modified, pre.untracked), (1, 1), "被忽略的不算");
        assert_eq!(pre.head_branch.as_deref(), Some("main"));
        assert_eq!(pre.head_oid, git(&w.repo, &["rev-parse", "HEAD"]));
        assert_eq!(pre.repo_root, canonical(&w.repo));
        assert_eq!(pre.subdir, PathBuf::new());
        assert_eq!(pre.others.len(), 1);
        assert_eq!(pre.others[0].branch.as_deref(), Some("side"));
        assert!(pre.need_bytes.is_some_and(|n| n > 0));
    }

    #[test]
    fn 数改动_冲突不算修改_改名只数一个_没跟踪的单独数() {
        let Some(w) = world("counts") else { return };
        assert_eq!(counts(&w.repo).unwrap(), (0, 0, 0));

        // 暂存的改名：`-z` 的输出里原路径是单独的一项，不能把它再数成一个修改
        git(&w.repo, &["mv", "a.txt", "renamed.txt"]);
        assert_eq!(counts(&w.repo).unwrap(), (1, 0, 0));
        git(&w.repo, &["reset", "-q", "--hard"]);
        assert_eq!(counts(&w.repo).unwrap(), (0, 0, 0));

        // 两边都改了同一个文件的合并：留下冲突，不算修改
        git(&w.repo, &["switch", "-q", "-c", "side"]);
        write(&w.repo.join("a.txt"), "side\n");
        commit_all(&w.repo, "side");
        git(&w.repo, &["switch", "-q", "main"]);
        write(&w.repo.join("a.txt"), "main\n");
        commit_all(&w.repo, "main");
        assert!(run(&w.repo, &["merge", "-q", "side"]).is_err(), "the merge stops on the conflict");
        assert_eq!(counts(&w.repo).unwrap(), (0, 0, 1));

        // 冲突、普通修改、没跟踪的新文件、被忽略的文件同时在：各数各的
        write(&w.repo.join("src/lib.rs"), "fn edited() {}\n");
        write(&w.repo.join("fresh.txt"), "x\n");
        write(&w.repo.join("scratch.log"), "ignored\n");
        assert_eq!(counts(&w.repo).unwrap(), (1, 1, 1));
    }

    #[cfg(unix)]
    #[test]
    fn 预检_剩余空间不够就拒绝() {
        let Some(w) = world("no-space") else { return };
        // 这两个文件系统上没有一个字节可用：devfs（macOS）和 procfs（Linux）
        let full = Path::new(if cfg!(target_os = "macos") { "/dev/djg-no-space" } else { "/proc/djg-no-space" });
        assert_eq!(free_bytes(full), Some(0));
        assert!(inspect(&w.repo, full).is_err(), "不能往没有空间的地方建");
        assert!(inspect(&w.repo, &w.paths.worktrees_dir()).is_ok(), "换个有空间的地方就可以");
    }

    #[test]
    fn 预检_没有提交的仓库和不在仓库里的文件夹都拒绝() {
        let Some(w) = world("inspect-bad") else { return };
        let empty = w.dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        git(&empty, &["init", "-q", "-b", "main"]);
        assert!(inspect(&empty, &w.paths.worktrees_dir()).is_err());
        let plain = w.dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(inspect(&plain, &w.paths.worktrees_dir()).is_err());
        assert!(create(&w.wb, &w.paths, &empty).is_err());
        assert!(create(&w.wb, &w.paths, &plain).is_err());
        assert!(w.wb.worktrees().unwrap().is_empty(), "拒绝了就什么也不登记");
        assert!(!w.paths.worktrees_dir().exists(), "拒绝了就什么目录也不建");
    }

    #[test]
    fn 空间不够就拒绝_有一个数不知道就放行() {
        let gib = 1024 * 1024 * 1024;
        assert!(enough_space(Some(10 * gib), Some(gib)));
        assert!(!enough_space(Some(gib), Some(gib)), "估算值之外还要留余量");
        assert!(!enough_space(Some(gib + gib / 5), Some(gib)), "加两成也还不够留余量");
        assert!(enough_space(Some(gib + gib / 5 + HEADROOM_BYTES), Some(gib)));
        assert!(enough_space(None, Some(gib)));
        assert!(enough_space(Some(0), None));
        assert!(!enough_space(Some(0), Some(1)), "一个字节也不够");
        assert!(!enough_space(Some(10), Some(u64::MAX)), "不能因为溢出而放行");
    }

    #[cfg(unix)]
    #[test]
    fn 能读出剩余空间() {
        let free = free_bytes(&std::env::temp_dir().join("not-created-yet/deeper")).unwrap();
        assert!(free > 0, "不存在的目录就问最近的祖先");
    }

    #[test]
    fn 建独立目录_基线分支目录标记都对_原工作区一点没动() {
        let Some(w) = world("create") else { return };
        write(&w.repo.join("a.txt"), "dirty in original\n");
        write(&w.repo.join("untracked.txt"), "x\n");
        let head_before = git(&w.repo, &["rev-parse", "HEAD"]);
        let status_before = git(&w.repo, &["status", "--porcelain"]);

        let created = made(&w);
        let rec = &created.record;
        assert_eq!((created.modified, created.untracked), (1, 1), "没提交的修改没有带进去，要告诉用户有多少");
        assert_eq!(rec.base_oid, head_before);
        assert_eq!(rec.base_branch.as_deref(), Some("main"));
        assert!(rec.branch.starts_with("djg/"), "{}", rec.branch);
        assert!(rec.path.starts_with(canonical(&w.paths.worktrees_dir())), "{}", rec.path.display());
        assert!(rec.path.is_dir());
        assert_eq!(rec.state, WorktreeState::Active);
        assert_eq!(rec.repo_root, canonical(&w.repo));
        assert_eq!(rec.common_dir, canonical(&w.repo.join(".git")));
        assert!(rec.admin_dir.starts_with(rec.common_dir.join("worktrees")));
        assert_eq!(rec.workspace(), rec.path);

        // 独立目录里是基线的样子：原工作区里没提交的东西都没有
        assert_eq!(read(&rec.path.join("a.txt")), "one\n");
        assert!(!rec.path.join("untracked.txt").exists());
        assert_eq!(git(&rec.path, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(git(&rec.path, &["symbolic-ref", "--short", "HEAD"]), rec.branch);
        assert_eq!(git(&rec.path, &["status", "--porcelain"]), "");

        // 所有权标记、登记、项目别名
        assert_eq!(read(&rec.admin_dir.join(MARKER_FILE)), rec.owner_marker);
        assert!(marker_ok(rec));
        assert_eq!(w.wb.worktree(&rec.id).unwrap().as_ref(), Some(rec));
        let project = w.wb.project_for(&w.repo).unwrap();
        assert_eq!(rec.project_id, project);
        assert_eq!(w.wb.project_for(&rec.workspace()).unwrap(), project, "独立目录归入原项目");

        // 原工作区一点没动
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(git(&w.repo, &["status", "--porcelain"]), status_before);
        assert_eq!(read(&w.repo.join("a.txt")), "dirty in original\n");
        assert!(git(&w.repo, &["branch", "--list", &rec.branch]).contains(&rec.branch));
    }

    #[test]
    fn 两个独立目录改同一个文件互不覆盖() {
        let Some(w) = world("isolated") else { return };
        let (first, second) = (made(&w).record, made(&w).record);
        assert_ne!(first.path, second.path);
        assert_ne!(first.branch, second.branch);
        assert_ne!(first.id, second.id);
        write(&first.path.join("a.txt"), "from first\n");
        write(&second.path.join("a.txt"), "from second\n");
        assert_eq!(read(&first.path.join("a.txt")), "from first\n");
        assert_eq!(read(&second.path.join("a.txt")), "from second\n");
        assert_eq!(read(&w.repo.join("a.txt")), "one\n", "原工作区也不受影响");
        commit_all(&first.path, "first");
        commit_all(&second.path, "second");
        assert_ne!(git(&first.path, &["rev-parse", "HEAD"]), git(&second.path, &["rev-parse", "HEAD"]));
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), first.base_oid, "原分支没有被它们推着走");
    }

    #[test]
    fn 项目在子目录里时会话从独立目录里的同一个子目录开始() {
        let Some(w) = world("subdir") else { return };
        let created = create(&w.wb, &w.paths, &w.repo.join("src")).unwrap();
        assert_eq!(created.record.subdir, PathBuf::from("src"));
        assert_eq!(created.record.workspace(), created.record.path.join("src"));
        assert!(created.record.workspace().join("lib.rs").is_file());
        assert_eq!(created.record.repo_root, canonical(&w.repo), "合入的目标是仓库顶层");
        // 基线里没有的子目录（只在原工作区里新建）：退回仓库根
        std::fs::create_dir_all(w.repo.join("scratch")).unwrap();
        let created = create(&w.wb, &w.paths, &w.repo.join("scratch")).unwrap();
        assert_eq!(created.record.subdir, PathBuf::new());
    }

    #[cfg(unix)]
    #[test]
    fn 建目录不运行仓库里的钩子() {
        use std::os::unix::fs::PermissionsExt;
        let Some(w) = world("hooks") else { return };
        let hook = w.repo.join(".git/hooks/post-checkout");
        let witness = w.dir.join("hook-ran");
        write(&hook, &format!("#!/bin/sh\ntouch '{}'\n", witness.display()));
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        // 确认钩子本身是会跑的：用 git 自己建一个工作树
        git(&w.repo, &["worktree", "add", "-q", "-b", "probe", &w.dir.join("probe-wt").to_string_lossy()]);
        assert!(witness.exists(), "钩子本来是会运行的");
        std::fs::remove_file(&witness).unwrap();
        made(&w);
        assert!(!witness.exists(), "大结果建目录时不运行钩子");
    }

    #[test]
    fn 同时建两个也不会互相打架() {
        let Some(w) = world("parallel") else { return };
        let (wb, paths, repo) = (w.wb.clone(), w.paths.clone(), w.repo.clone());
        let handles: Vec<_> = (0..3)
            .map(|_| {
                let (wb, paths, repo) = (wb.clone(), paths.clone(), repo.clone());
                std::thread::spawn(move || create(&wb, &paths, &repo))
            })
            .collect();
        let records: Vec<WorktreeRecord> = handles.into_iter().map(|h| h.join().unwrap().unwrap().record).collect();
        let mut branches: Vec<&String> = records.iter().map(|r| &r.branch).collect();
        branches.sort();
        branches.dedup();
        assert_eq!(branches.len(), 3);
        let mut paths: Vec<&PathBuf> = records.iter().map(|r| &r.path).collect();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 3);
        assert_eq!(w.wb.worktrees().unwrap().len(), 3);
        assert_eq!(list_worktrees(&w.repo).unwrap().len(), 4, "主工作树加三个");
    }

    #[test]
    fn 建到一半撤销_分支还在基线上就删_有提交就留() {
        let Some(w) = world("rollback") else { return };
        let base = git(&w.repo, &["rev-parse", "HEAD"]);
        let path = w.dir.join("half");
        git(&w.repo, &["worktree", "add", "-q", "-b", "djg/half", &path.to_string_lossy(), &base]);
        rollback(&w.repo, &path, "djg/half", &base);
        assert!(!path.exists());
        assert_eq!(git(&w.repo, &["branch", "--list", "djg/half"]), "", "没人动过的分支一起撤掉");
        assert!(list_worktrees(&w.repo).unwrap().iter().all(|l| !same_path(&l.path, &path)), "git 里也不留登记");

        let path = w.dir.join("used");
        git(&w.repo, &["worktree", "add", "-q", "-b", "djg/used", &path.to_string_lossy(), &base]);
        write(&path.join("work.txt"), "x\n");
        commit_all(&path, "work");
        rollback(&w.repo, &path, "djg/used", &base);
        assert!(!path.exists());
        assert!(git(&w.repo, &["branch", "--list", "djg/used"]).contains("djg/used"), "有提交的分支不删");
    }

    #[test]
    fn 状态报告_干净_改动_没跟踪_被忽略_冲突() {
        let Some(w) = world("report") else { return };
        let rec = made(&w).record;
        let clean = report(&rec);
        assert!(clean.exists && clean.registered && clean.owner_ok && clean.branch_exists);
        assert_eq!((clean.ahead, clean.modified, clean.untracked, clean.conflicted), (0, 0, 0, 0));
        assert!(clean.ignored.is_empty());
        assert_eq!(clean.head_branch.as_deref(), Some(rec.branch.as_str()));
        assert!(clean.origin.exists);
        assert_eq!(clean.origin.branch.as_deref(), Some("main"));
        assert_eq!(clean.origin.modified, 0);

        write(&rec.path.join("a.txt"), "edited\n");
        write(&rec.path.join("fresh.txt"), "x\n");
        write(&rec.path.join("target/out.bin"), "build\n");
        write(&w.repo.join("a.txt"), "origin edit\n");
        let busy = report(&rec);
        assert_eq!((busy.modified, busy.untracked), (1, 1));
        assert_eq!(busy.ignored.len(), 1);
        assert!(busy.ignored[0].ends_with("target"));
        assert_eq!(busy.origin.modified, 1);

        commit_all(&rec.path, "work");
        write(&rec.path.join("target/out.bin"), "build\n");
        let committed = report(&rec);
        assert_eq!((committed.ahead, committed.modified, committed.untracked), (1, 0, 0));
        assert!(!committed.merged, "分支上有原分支里没有的提交");
    }

    #[test]
    fn 改了哪些文件_相对基线_已提交暂存没暂存和新文件都算() {
        let Some(w) = world("changes") else { return };
        let rec = made(&w).record;
        write(&rec.path.join("a.txt"), "one\ntwo\n");
        commit_all(&rec.path, "committed");
        write(&rec.path.join("src/lib.rs"), "fn changed() {}\n");
        git(&rec.path, &["add", "src/lib.rs"]);
        write(&rec.path.join("b.txt"), "b\n");
        git(&rec.path, &["add", "b.txt"]);
        write(&rec.path.join("b.txt"), "b\nmore\n");
        std::fs::remove_file(rec.path.join(".gitignore")).unwrap();
        write(&rec.path.join("notes/new.md"), "# new\n");
        let (deltas, truncated) = changes(&rec).unwrap();
        assert!(!truncated);
        let row =
            |path: &str| deltas.iter().find(|d| d.path == path).unwrap_or_else(|| panic!("{path} not in {deltas:?}"));
        assert_eq!((row("a.txt").status, row("a.txt").added, row("a.txt").removed), ('M', Some(1), Some(0)));
        assert_eq!(row("src/lib.rs").status, 'M');
        assert_eq!((row("b.txt").status, row("b.txt").added), ('A', Some(2)));
        assert_eq!(row(".gitignore").status, 'D');
        assert_eq!((row("notes/new.md").status, row("notes/new.md").added), ('?', None));
        assert_eq!(deltas.len(), 5);
        // 按路径排序，稳定
        let paths: Vec<&str> = deltas.iter().map(|d| d.path.as_str()).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn 改动太多只列前面一部分_并说明被截掉了() {
        let Some(w) = world("many") else { return };
        let rec = made(&w).record;
        for n in 0..MAX_DELTAS + 5 {
            write(&rec.path.join(format!("bulk/f{n:04}.txt")), "x\n");
        }
        let (deltas, truncated) = changes(&rec).unwrap();
        assert!(truncated);
        assert_eq!(deltas.len(), MAX_DELTAS);
        // 先排序再截断：留下的是路径最靠前的那些
        assert_eq!(deltas[0].path, "bulk/f0000.txt");
        assert_eq!(deltas.last().unwrap().path, format!("bulk/f{:04}.txt", MAX_DELTAS - 1));
    }

    #[test]
    fn 合入_把分支合回原分支并记下合入后的提交() {
        let Some(w) = world("merge") else { return };
        let rec = made(&w).record;
        write(&rec.path.join("feature.txt"), "feature\n");
        commit_all(&rec.path, "feature");
        let before = git(&w.repo, &["rev-parse", "HEAD"]);
        let merged = merge(&w.wb, &rec.id).unwrap();
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), merged);
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD^1"]), before, "第一父提交是原来的分支");
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD^2"]), git(&rec.path, &["rev-parse", "HEAD"]));
        assert_eq!(read(&w.repo.join("feature.txt")), "feature\n");
        let stored = w.wb.worktree(&rec.id).unwrap().unwrap();
        assert_eq!((stored.state, stored.merged_oid.as_deref()), (WorktreeState::Merged, Some(merged.as_str())));
        // 合入不清理：目录和分支都还在；也不推送（这个仓库根本没有远程）
        assert!(rec.path.is_dir());
        assert!(git(&w.repo, &["branch", "--list", &rec.branch]).contains(&rec.branch));
        assert!(report(&stored).merged);
        // 再合一次：已经合入过了
        assert!(merge(&w.wb, &rec.id).is_err());
    }

    #[test]
    fn 合入遇到冲突_撤销这次合并_原样停下() {
        let Some(w) = world("conflict") else { return };
        let rec = made(&w).record;
        write(&rec.path.join("a.txt"), "from worktree\n");
        commit_all(&rec.path, "wt");
        write(&w.repo.join("a.txt"), "from origin\n");
        commit_all(&w.repo, "origin");
        let origin_head = git(&w.repo, &["rev-parse", "HEAD"]);
        let err = merge(&w.wb, &rec.id).unwrap_err();
        assert!(err.contains("a.txt"), "要列出冲突的文件：{err}");
        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), origin_head, "原分支没有动");
        assert_eq!(git(&w.repo, &["status", "--porcelain"]), "", "原工作区回到干净");
        assert!(!ok(&w.repo, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]), "没有留下合并到一半的状态");
        assert_eq!(read(&w.repo.join("a.txt")), "from origin\n");
        let stored = w.wb.worktree(&rec.id).unwrap().unwrap();
        assert_eq!((stored.state, stored.merged_oid), (WorktreeState::Active, None), "冲突了就还是进行中");
        assert_eq!(read(&rec.path.join("a.txt")), "from worktree\n", "独立目录里的东西也没动");
    }

    #[test]
    fn 合入被拒的各种情形_什么都不改() {
        let Some(w) = world("merge-refused") else { return };
        let rec = made(&w).record;
        // 没有新提交
        assert!(!merge_blockers(&rec, &report(&rec)).is_empty());
        assert!(merge(&w.wb, &rec.id).is_err());
        write(&rec.path.join("f.txt"), "f\n");
        commit_all(&rec.path, "f");
        assert!(merge_blockers(&rec, &report(&rec)).is_empty(), "现在可以合了");

        // 独立目录里还有没提交的改动
        write(&rec.path.join("f.txt"), "edited\n");
        assert!(merge(&w.wb, &rec.id).is_err());
        git(&rec.path, &["checkout", "-q", "--", "f.txt"]);

        // 原工作目录有没提交的改动
        write(&w.repo.join("a.txt"), "dirty\n");
        assert!(merge(&w.wb, &rec.id).is_err());
        git(&w.repo, &["checkout", "-q", "--", "a.txt"]);

        // 原工作目录换了分支
        git(&w.repo, &["switch", "-q", "-c", "elsewhere"]);
        assert!(merge(&w.wb, &rec.id).is_err());
        git(&w.repo, &["switch", "-q", "main"]);

        // 所有权标记对不上
        std::fs::write(rec.admin_dir.join(MARKER_FILE), "someone else").unwrap();
        assert!(merge(&w.wb, &rec.id).is_err());
        std::fs::write(rec.admin_dir.join(MARKER_FILE), &rec.owner_marker).unwrap();

        assert_eq!(git(&w.repo, &["rev-parse", "HEAD"]), rec.base_oid, "原分支一直没动");
        assert!(!w.repo.join("f.txt").exists());
        assert_eq!(w.wb.worktree(&rec.id).unwrap().unwrap().state, WorktreeState::Active);
        // 都处理完了才合得进去
        merge(&w.wb, &rec.id).unwrap();
    }

    #[test]
    fn 创建时是游离_head_就没有可以合回去的分支() {
        let Some(w) = world("detached") else { return };
        git(&w.repo, &["checkout", "-q", "--detach"]);
        let rec = made(&w).record;
        assert_eq!(rec.base_branch, None);
        write(&rec.path.join("f.txt"), "f\n");
        commit_all(&rec.path, "f");
        assert!(merge(&w.wb, &rec.id).is_err());
        assert!(rec.path.is_dir());
    }

    #[test]
    fn 清理_干净的目录删掉_分支保留_记录标成已清理() {
        let Some(w) = world("remove") else { return };
        let rec = made(&w).record;
        write(&rec.path.join("f.txt"), "f\n");
        commit_all(&rec.path, "f");
        assert!(removal_blockers(&rec, &report(&rec), &[]).is_empty());
        assert_eq!(remove(&w.wb, &w.paths, &rec.id, &[]).unwrap(), Removal::Removed);
        assert!(!rec.path.exists());
        assert!(git(&w.repo, &["branch", "--list", &rec.branch]).contains(&rec.branch), "分支保留，随时能接着用");
        assert_eq!(git(&w.repo, &["log", "-1", "--format=%s", &rec.branch]), "f");
        assert_eq!(w.wb.worktree(&rec.id).unwrap().unwrap().state, WorktreeState::Removed);
        assert!(w.wb.worktrees().unwrap().is_empty());
        // 再清理一次：已经清理过了
        assert!(remove(&w.wb, &w.paths, &rec.id, &[]).is_err());
        assert!(!list_worktrees(&w.repo).unwrap().iter().any(|l| same_path(&l.path, &rec.path)));
    }

    #[test]
    fn 清理被拒_未提交_没跟踪_被忽略_活动终端_冲突_所有权不明_锁定() {
        let Some(w) = world("remove-refused") else { return };
        let rec = made(&w).record;
        let refused = |why: &str| {
            assert!(remove(&w.wb, &w.paths, &rec.id, &[]).is_err(), "{why}");
            assert!(rec.path.is_dir(), "{why}：目录必须原样留着");
            assert_eq!(w.wb.worktree(&rec.id).unwrap().unwrap().state, WorktreeState::Active, "{why}");
        };

        write(&rec.path.join("a.txt"), "edited\n");
        refused("未提交的改动");
        git(&rec.path, &["checkout", "-q", "--", "a.txt"]);

        write(&rec.path.join("note.txt"), "x\n");
        refused("没跟踪的文件");
        std::fs::remove_file(rec.path.join("note.txt")).unwrap();

        write(&rec.path.join("target/out.bin"), "build\n");
        refused("被忽略的文件");
        assert_eq!(read(&rec.path.join("target/out.bin")), "build\n", "被忽略的文件也没有被动");
        std::fs::remove_dir_all(rec.path.join("target")).unwrap();

        // 界面查出来还有终端停在里面、对话还在跑
        let in_use = vec!["terminal".to_string()];
        assert!(remove(&w.wb, &w.paths, &rec.id, &in_use).is_err());
        assert!(rec.path.is_dir());

        // 所有权不明
        std::fs::write(rec.admin_dir.join(MARKER_FILE), "someone else").unwrap();
        refused("标记对不上");
        std::fs::remove_file(rec.admin_dir.join(MARKER_FILE)).unwrap();
        refused("没有标记");
        std::fs::write(rec.admin_dir.join(MARKER_FILE), &rec.owner_marker).unwrap();

        // 被 git worktree lock 锁住
        git(&w.repo, &["worktree", "lock", &rec.path.to_string_lossy()]);
        refused("被锁住");
        git(&w.repo, &["worktree", "unlock", &rec.path.to_string_lossy()]);

        // 都没问题了才删
        assert_eq!(remove(&w.wb, &w.paths, &rec.id, &[]).unwrap(), Removal::Removed);
        assert!(!rec.path.exists());
    }

    #[test]
    fn 清理只认大结果自己的位置() {
        let Some(w) = world("remove-managed") else { return };
        // 用户自己用 git 建的工作树，哪怕有人把它登记进状态库、标记也对，也不在管理的位置
        let outside = w.dir.join("mine");
        git(&w.repo, &["worktree", "add", "-q", "-b", "mine", &outside.to_string_lossy()]);
        let admin = PathBuf::from(git(&outside, &["rev-parse", "--absolute-git-dir"]));
        std::fs::write(admin.join(MARKER_FILE), "marker").unwrap();
        let now = 1;
        let rec = WorktreeRecord {
            id: "fake".into(),
            project_id: w.wb.project_for(&w.repo).unwrap(),
            repo_id: repo_id(&w.repo.join(".git")),
            repo_root: canonical(&w.repo),
            common_dir: canonical(&w.repo.join(".git")),
            admin_dir: canonical(&admin),
            base_oid: git(&w.repo, &["rev-parse", "HEAD"]),
            base_branch: Some("main".into()),
            branch: "mine".into(),
            path: canonical(&outside),
            subdir: PathBuf::new(),
            session_id: None,
            run_id: None,
            owner_marker: "marker".into(),
            state: WorktreeState::Active,
            merged_oid: None,
            created_at: now,
            updated_at: now,
            origin_dir: w.repo.clone(),
        };
        w.wb.worktree_insert(&rec).unwrap();
        assert!(remove(&w.wb, &w.paths, "fake", &[]).is_err());
        assert!(outside.is_dir(), "管理位置之外的目录不会被删");
    }

    /// 前面所有的检查都看不出问题、只有 git 自己不肯删的目录：带着已检出子模块的工作树。
    /// 清理不能为了删掉它去加 `--force`。（路径写法在 Windows 上没法在本机验证，只在类 Unix 上跑。）
    #[cfg(unix)]
    #[test]
    fn 清理时_git_自己不肯删的目录也不强删() {
        let Some(w) = world("remove-submodule") else { return };
        let lib = w.dir.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        git(&lib, &["init", "-q", "-b", "main"]);
        for (key, value) in [("user.name", "tester"), ("user.email", "tester@example.com"), ("commit.gpgsign", "false")]
        {
            git(&lib, &["config", key, value]);
        }
        write(&lib.join("lib.txt"), "lib\n");
        commit_all(&lib, "lib");
        // 本地路径的子模块要放开 file 协议（新版 git 默认不让）
        let lib_url = lib.to_string_lossy().into_owned();
        git(&w.repo, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &lib_url, "vendor/lib"]);
        commit_all(&w.repo, "add submodule");
        let rec = made(&w).record;
        git(&rec.path, &["-c", "protocol.file.allow=always", "submodule", "update", "--init", "-q"]);
        assert!(rec.path.join("vendor/lib/lib.txt").exists());

        assert!(removal_blockers(&rec, &report(&rec), &[]).is_empty(), "子模块是干净的，我们的检查看不出问题");
        assert!(remove(&w.wb, &w.paths, &rec.id, &[]).is_err(), "git 不肯删，我们也不强删");
        assert!(rec.path.join("vendor/lib/lib.txt").exists(), "什么都没删");
        assert_eq!(w.wb.worktree(&rec.id).unwrap().unwrap().state, WorktreeState::Active);
    }

    #[test]
    fn 用户自己删了目录_清理时只把记录标成已清理() {
        let Some(w) = world("gone") else { return };
        let (gone, kept) = (made(&w).record, made(&w).record);
        std::fs::remove_dir_all(&gone.path).unwrap();
        // 目录已经不在：只改记录，不碰 git，别的目录的记录不受影响
        assert_eq!(remove(&w.wb, &w.paths, &gone.id, &[]).unwrap(), Removal::AlreadyGone);
        assert_eq!(w.wb.worktree(&gone.id).unwrap().unwrap().state, WorktreeState::Removed);
        assert_eq!(w.wb.worktree(&kept.id).unwrap().unwrap().state, WorktreeState::Active);
        assert!(kept.path.is_dir());
    }

    #[test]
    fn 沙箱授权_三方对得上才放开_hooks和config始终只读() {
        let Some(w) = world("grants") else { return };
        let rec = made(&w).record;
        let grants = sandbox_grants(&rec).unwrap();
        let common = &rec.common_dir;
        for path in [&rec.admin_dir, &common.join("objects"), &common.join("refs"), &common.join("logs")] {
            assert!(grants.writable.contains(path), "{} 应当可写", path.display());
        }
        for path in
            [common.join("hooks"), common.join("config"), rec.admin_dir.join("config.worktree"), rec.path.join(".git")]
        {
            assert!(grants.protected.contains(&path), "{} 应当只读", path.display());
        }
        assert!(!grants.writable.contains(common), "整个公共目录不能放开");
        assert!(!grants.writable.iter().any(|p| p.ends_with("hooks") || p.ends_with("config")));
        assert!(
            !grants.writable.iter().any(|p| p.ends_with("HEAD") || p.ends_with("index")),
            "主工作树的 HEAD 和索引不放开"
        );

        // `.git` 文件被改成指向别处：一样都不放开
        let link = rec.path.join(".git");
        let original = read(&link);
        std::fs::write(&link, "gitdir: /tmp/elsewhere\n").unwrap();
        assert_eq!(sandbox_grants(&rec), None);
        std::fs::write(&link, &original).unwrap();
        assert!(sandbox_grants(&rec).is_some());
        // 所有权标记对不上
        std::fs::write(rec.admin_dir.join(MARKER_FILE), "other").unwrap();
        assert_eq!(sandbox_grants(&rec), None);
        std::fs::write(rec.admin_dir.join(MARKER_FILE), &rec.owner_marker).unwrap();
        // 管理目录不在公共目录的 worktrees/ 下面（登记被篡改）
        let mut forged = rec.clone();
        forged.admin_dir = w.dir.clone();
        assert_eq!(sandbox_grants(&forged), None);
        // 登记、`.git` 文件、回链、标记彼此都对得上，但管理目录不在公共目录的 worktrees/ 下面：也不放开
        let (fake_admin, fake_path) = (w.dir.join("fake-admin"), w.dir.join("fake-wt"));
        write(&fake_path.join(".git"), &format!("gitdir: {}\n", fake_admin.display()));
        write(&fake_admin.join("gitdir"), &format!("{}\n", fake_path.join(".git").display()));
        write(&fake_admin.join(MARKER_FILE), "fake");
        let mut fake = rec.clone();
        (fake.path, fake.admin_dir, fake.owner_marker) = (fake_path, fake_admin, "fake".into());
        assert_eq!(sandbox_grants(&fake), None, "管理目录要在公共目录的 worktrees/ 下面");
        // 已经清理的不再授权
        let mut removed = rec.clone();
        removed.state = WorktreeState::Removed;
        assert_eq!(sandbox_grants(&removed), None);
        // 普通目录里随手放一个 `.git` 文件，也换不到权限
        let mut planted = rec.clone();
        planted.path = w.dir.join("planted");
        write(&planted.path.join(".git"), &format!("gitdir: {}\n", rec.admin_dir.display()));
        assert_eq!(sandbox_grants(&planted), None, "管理目录里的标记指的是登记的那个目录，路径对不上也不行");
    }

    /// 沙箱的写权限：临时目录整个可写，所以这个测试要把仓库建在 `target/` 下面，才看得出授权有没有起作用。
    #[cfg(target_os = "macos")]
    #[test]
    fn 沙箱里_独立目录的_git_能提交_但改不了_hooks_config_和_git_文件() {
        use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
        let base = canonical(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        let Some(w) = world_in(&base, "sandbox") else { return };
        let sandbox = crate::sandbox::SeatbeltSandbox::detect(w.dir.join("data"));
        if !sandbox.available() {
            return;
        }
        let rec = made(&w).record;
        let sh = |command: &str, grants: bool| -> (bool, String) {
            let mut policy = SandboxPolicy {
                mode: djg_core::SandboxMode::WorkspaceWrite,
                workspace: rec.path.clone(),
                extra_writable: vec![],
                extra_protected: vec![],
                network: false,
            };
            if grants {
                let grants = sandbox_grants(&rec).unwrap();
                policy.extra_writable = grants.writable;
                policy.extra_protected = grants.protected;
            }
            let spec = CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), command.into()],
                cwd: rec.path.clone(),
                env: vec![
                    ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin".into()),
                    ("HOME".into(), std::env::var("HOME").unwrap_or_default()),
                ],
            };
            let wrapped = sandbox.wrap(spec, &policy);
            let output = std::process::Command::new(&wrapped.program)
                .args(&wrapped.args)
                .envs(wrapped.env.iter().cloned())
                .current_dir(&wrapped.cwd)
                .output()
                .unwrap();
            let text =
                format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            (output.status.success(), text)
        };
        let common = rec.common_dir.display().to_string();

        // 没有授权：对象库在工作区之外，提交不了（这正是要多放开的原因）
        let (done, text) = sh("echo hi > f.txt && git add f.txt && git commit -q -m nogrant", false);
        assert!(!done, "没有授权时不该提交成功：{text}");
        assert_eq!(git(&rec.path, &["rev-parse", "HEAD"]), rec.base_oid);

        // 有授权：能提交，提交落在独立目录的分支上，原分支不动
        let (done, text) = sh("git add f.txt && git commit -q -m sandboxed && git log -1 --format=%s", true);
        assert!(done, "有授权时应当能提交：{text}");
        assert_eq!(git(&rec.path, &["log", "-1", "--format=%s"]), "sandboxed");
        assert_eq!(git(&w.repo, &["rev-parse", "main"]), rec.base_oid, "原分支没有被动");

        // 公共仓库的 hooks、config、主工作树的 HEAD，以及指向管理目录的 .git 文件：一律改不了
        let (done, text) = sh(&format!("echo '#!/bin/sh' > '{common}/hooks/pre-commit'"), true);
        assert!(!done && !rec.common_dir.join("hooks/pre-commit").exists(), "hooks 要保持只读：{text}");
        let config_before = read(&rec.common_dir.join("config"));
        let (done, text) = sh("git config core.hooksPath /tmp/evil", true);
        assert!(!done, "config 要保持只读：{text}");
        assert_eq!(read(&rec.common_dir.join("config")), config_before);
        let (done, _) = sh(&format!("echo evil >> '{common}/config'"), true);
        assert!(!done);
        assert_eq!(read(&rec.common_dir.join("config")), config_before);
        let head_before = read(&rec.common_dir.join("HEAD"));
        let (done, _) = sh(&format!("echo 'ref: refs/heads/evil' > '{common}/HEAD'"), true);
        assert!(!done);
        assert_eq!(read(&rec.common_dir.join("HEAD")), head_before);
        let link_before = read(&rec.path.join(".git"));
        let (done, _) = sh("echo 'gitdir: /tmp/elsewhere' > .git", true);
        assert!(!done);
        assert_eq!(read(&rec.path.join(".git")), link_before);
        // 这个工作树自己的配置（管理目录本身是可写的，这一个文件除外）
        let worktree_config = rec.admin_dir.join("config.worktree");
        let (done, _) = sh(&format!("echo '[core]' > '{}'", worktree_config.display()), true);
        assert!(!done && !worktree_config.exists(), "config.worktree 要保持只读");
        // 工作区里的普通文件照常能写
        let (done, text) = sh("echo ok > plain.txt", true);
        assert!(done, "{text}");
    }

    #[test]
    fn 名字和标识() {
        assert_eq!(slug("My App"), "My-App");
        assert_eq!(slug("大结果"), "repo", "全是非 ASCII 就用兜底名");
        assert_eq!(slug("..hidden"), "hidden");
        assert_eq!(slug("a/b\\c:d"), "a-b-c-d");
        assert_eq!(slug(&"x".repeat(100)).len(), 40);
        let a = repo_id(Path::new("/work/app/.git"));
        assert_eq!(a.len(), 16);
        assert_eq!(a, repo_id(Path::new("/work/app/.git")), "同一个仓库每次都一样");
        assert_ne!(a, repo_id(Path::new("/work/other/.git")));
    }

    #[test]
    fn 合入和清理的阻拦原因_纯函数() {
        let rec = WorktreeRecord {
            id: "w".into(),
            project_id: "p".into(),
            repo_id: "r".into(),
            repo_root: PathBuf::from("/repo"),
            common_dir: PathBuf::from("/repo/.git"),
            admin_dir: PathBuf::from("/repo/.git/worktrees/w"),
            base_oid: "a".repeat(40),
            base_branch: Some("main".into()),
            branch: "djg/x".into(),
            path: PathBuf::from("/data/worktrees/app/x"),
            subdir: PathBuf::new(),
            session_id: None,
            run_id: None,
            owner_marker: "m".into(),
            state: WorktreeState::Active,
            merged_oid: None,
            created_at: 0,
            updated_at: 0,
            origin_dir: PathBuf::from("/repo"),
        };
        let good = Report {
            exists: true,
            registered: true,
            owner_ok: true,
            branch_exists: true,
            ahead: 2,
            origin: Origin { exists: true, branch: Some("main".into()), ..Origin::default() },
            ..Report::default()
        };
        assert!(merge_blockers(&rec, &good).is_empty());
        assert!(removal_blockers(&rec, &good, &[]).is_empty());
        // 逐项：每一项单独出现都要拦住
        let merge_cases: Vec<(&str, Report)> = vec![
            ("所有权", Report { owner_ok: false, ..good.clone() }),
            ("目录不在", Report { exists: false, ..good.clone() }),
            ("git 不认", Report { registered: false, ..good.clone() }),
            ("分支没了", Report { branch_exists: false, ..good.clone() }),
            ("没有新提交", Report { ahead: 0, ..good.clone() }),
            ("有未提交", Report { modified: 1, ..good.clone() }),
            ("有冲突", Report { conflicted: 1, ..good.clone() }),
            ("没做完的合并", Report { busy: true, ..good.clone() }),
            ("原目录不在", Report { origin: Origin::default(), ..good.clone() }),
            (
                "原目录换了分支",
                Report { origin: Origin { branch: Some("x".into()), ..good.origin.clone() }, ..good.clone() },
            ),
            ("原目录游离", Report { origin: Origin { branch: None, ..good.origin.clone() }, ..good.clone() }),
            ("原目录有改动", Report { origin: Origin { modified: 2, ..good.origin.clone() }, ..good.clone() }),
            ("原目录有冲突", Report { origin: Origin { conflicted: 1, ..good.origin.clone() }, ..good.clone() }),
            ("原目录忙", Report { origin: Origin { busy: true, ..good.origin.clone() }, ..good.clone() }),
        ];
        for (why, report) in &merge_cases {
            assert!(!merge_blockers(&rec, report).is_empty(), "合入应当被拦住：{why}");
        }
        // 原工作目录不在了：只说这一件事；它的分支、改动都是填不出来的默认值，拿去比只会多出一条莫名其妙的原因
        let gone = Report { origin: Origin::default(), ..good.clone() };
        assert_eq!(
            merge_blockers(&rec, &gone),
            [::djg_l10n::t!("原工作目录已经不在了：{dir}"; dir: rec.repo_root.display())]
        );
        let mut merged = rec.clone();
        merged.state = WorktreeState::Merged;
        assert!(!merge_blockers(&merged, &good).is_empty(), "合入过的不再合");
        let mut detached = rec.clone();
        detached.base_branch = None;
        assert!(!merge_blockers(&detached, &good).is_empty());

        let remove_cases: Vec<(&str, Report, Vec<String>)> = vec![
            ("所有权", Report { owner_ok: false, ..good.clone() }, vec![]),
            ("git 不认", Report { registered: false, ..good.clone() }, vec![]),
            ("锁住", Report { locked: true, ..good.clone() }, vec![]),
            ("未提交", Report { modified: 1, ..good.clone() }, vec![]),
            ("没跟踪", Report { untracked: 1, ..good.clone() }, vec![]),
            ("被忽略", Report { ignored: vec![PathBuf::from("/data/worktrees/app/x/target")], ..good.clone() }, vec![]),
            ("冲突", Report { conflicted: 1, ..good.clone() }, vec![]),
            ("没做完的合并", Report { busy: true, ..good.clone() }, vec![]),
            ("终端", good.clone(), vec!["terminal".to_string()]),
        ];
        for (why, report, in_use) in &remove_cases {
            assert!(!removal_blockers(&rec, report, in_use).is_empty(), "清理应当被拦住：{why}");
        }
        // 目录已经不在：没什么可拦的（只是标记）
        assert!(removal_blockers(&rec, &Report { exists: false, ..Report::default() }, &[]).is_empty());
        let mut removed = rec.clone();
        removed.state = WorktreeState::Removed;
        assert!(!removal_blockers(&removed, &good, &[]).is_empty());
        // 合入之后清理不需要先合入：未合入的分支删了目录也还在
        assert!(removal_blockers(&rec, &Report { ahead: 5, merged: false, ..good.clone() }, &[]).is_empty());
    }
}
