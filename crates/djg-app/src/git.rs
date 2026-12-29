//! 调系统的 `git`：读状态、历史、Diff，暂存、提交、切分支、拉取推送。
//!
//! 底层（找 git、跑命令、读状态）在插件层的 `djg_plugins::git`，独立工作目录也用它；这里是面板要的那些操作。
//! 全是阻塞调用，只能放在后台线程里跑。

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

pub use djg_plugins::git::{Change, Status, available, missing_hint, status};
use djg_plugins::git::{LOCAL_TIMEOUT, exclusive, failure, run, run_in, run_net};

/// 引用名（分支、提交、远程）不能以 `-` 开头，否则会被 git 当成选项。
fn check_ref(name: &str) -> Result<(), String> {
    if name.is_empty() || name.starts_with('-') {
        return Err(format!("invalid ref: {name}"));
    }
    Ok(())
}

// ---- 历史与分支 --------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub author: String,
    /// Unix 秒。
    pub time: i64,
    pub subject: String,
    /// 指向它的分支、标签（`HEAD -> main, origin/main` 这样的原文）。
    pub refs: String,
}

/// 最近的 `n` 次提交，新的在前。还没有提交就是空。
pub fn log(dir: &Path, n: usize) -> Result<Vec<Commit>, String> {
    let limit = format!("-n{n}");
    let r = run_in(dir, &["log", &limit, "-z", "--format=%H%x1f%h%x1f%an%x1f%ct%x1f%s%x1f%D"], LOCAL_TIMEOUT, false)?;
    if r.code != 0 {
        // 还没有任何提交
        return if r.stderr.contains("does not have any commits") { Ok(Vec::new()) } else { Err(failure(&r)) };
    }
    Ok(r.stdout
        .split('\0')
        .filter(|rec| !rec.trim().is_empty())
        .filter_map(|rec| {
            let f: Vec<&str> = rec.trim_start_matches('\n').split('\x1f').collect();
            (f.len() >= 5).then(|| Commit {
                hash: f[0].to_string(),
                short: f[1].to_string(),
                author: f[2].to_string(),
                time: f[3].parse().unwrap_or(0),
                subject: f[4].to_string(),
                refs: f.get(5).map(|s| s.to_string()).unwrap_or_default(),
            })
        })
        .collect())
}

#[derive(Clone, Debug, Default)]
pub struct Branches {
    pub local: Vec<String>,
    /// 远程分支，形如 `origin/main`（不含 `origin/HEAD`）。
    pub remote: Vec<String>,
}

pub fn branches(dir: &Path) -> Result<Branches, String> {
    let out = run(dir, &["for-each-ref", "--format=%(refname)", "refs/heads", "refs/remotes"])?;
    let mut b = Branches::default();
    for line in out.lines() {
        if let Some(name) = line.strip_prefix("refs/heads/") {
            b.local.push(name.to_string());
        } else if let Some(name) = line.strip_prefix("refs/remotes/")
            && !name.ends_with("/HEAD")
        {
            b.remote.push(name.to_string());
        }
    }
    Ok(b)
}

// ---- 改动 --------------------------------------------------------------------------------------

/// 暂存这些文件（含删除）。
pub fn stage(dir: &Path, paths: &[String]) -> Result<(), String> {
    let mut args = vec!["add", "-A", "--"];
    args.extend(paths.iter().map(String::as_str));
    exclusive(|| run(dir, &args)).map(|_| ())
}

/// 暂存区里的重命名：(原路径, 新路径)。
fn staged_renames(dir: &Path) -> Vec<(String, String)> {
    let Ok(names) = run(dir, &["diff", "--cached", "-M", "--name-status", "-z"]) else { return Vec::new() };
    let mut renames = Vec::new();
    let mut parts = names.split('\0');
    while let Some(code) = parts.next() {
        if code.is_empty() {
            break;
        }
        let first = parts.next().unwrap_or("");
        if code.starts_with('R') {
            let second = parts.next().unwrap_or("");
            renames.push((first.to_string(), second.to_string()));
        } else if code.starts_with('C') {
            parts.next();
        }
    }
    renames
}

/// 取消暂存。还没有提交时没有 HEAD 可以还原，改成把它们从暂存区拿掉。
/// 重命名要连原路径一起还原，不然会剩下一个被删掉的旧文件和一个没被跟踪的新文件。
pub fn unstage(dir: &Path, paths: &[String], has_commits: bool) -> Result<(), String> {
    let mut all: Vec<String> = paths.to_vec();
    if has_commits {
        for (from, to) in staged_renames(dir) {
            if paths.contains(&to) && !all.contains(&from) {
                all.push(from);
            }
        }
    }
    let mut args = if has_commits {
        vec!["restore", "--staged", "--"]
    } else {
        vec!["rm", "--cached", "-r", "--ignore-unmatch", "-q", "--"]
    };
    args.extend(all.iter().map(String::as_str));
    exclusive(|| run(dir, &args)).map(|_| ())
}

/// 放弃工作区里对已跟踪文件的修改（还原成暂存区里的样子）。
pub fn restore(dir: &Path, paths: &[String]) -> Result<(), String> {
    let mut args = vec!["restore", "--"];
    args.extend(paths.iter().map(String::as_str));
    exclusive(|| run(dir, &args)).map(|_| ())
}

/// 提交暂存区。`message` 为空时沿用现成的说明：修改上一次提交时是它原来的，合并时是 git 拟好的那句。
pub fn commit(dir: &Path, message: Option<&str>, amend: bool) -> Result<String, String> {
    let mut args = vec!["commit"];
    if amend {
        args.push("--amend");
    }
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(message) => args.extend(["-m", message]),
        None => args.push("--no-edit"),
    }
    exclusive(|| run(dir, &args))
}

pub fn switch(dir: &Path, branch: &str, track_remote: bool) -> Result<(), String> {
    check_ref(branch)?;
    let mut args = vec!["switch"];
    if track_remote {
        args.push("--track");
    }
    args.push(branch);
    exclusive(|| run(dir, &args)).map(|_| ())
}

pub fn create_branch(dir: &Path, name: &str) -> Result<(), String> {
    check_ref(name)?;
    exclusive(|| run(dir, &["switch", "-c", name])).map(|_| ())
}

pub fn init(dir: &Path) -> Result<(), String> {
    exclusive(|| run(dir, &["init"])).map(|_| ())
}

pub fn fetch(dir: &Path) -> Result<String, String> {
    run_net(dir, &["fetch", "--prune"])
}

pub fn pull(dir: &Path) -> Result<String, String> {
    // 本地和远程各有新提交时，没配置过 `pull.rebase` / `pull.ff` 的 git 会直接拒绝并要用户先选；
    // 这里没有终端可以问，就按传统的做法合并。配置过的照它的来。
    let configured = run_in(dir, &["config", "--get-regexp", r"^pull\.(rebase|ff)$"], LOCAL_TIMEOUT, false)
        .is_ok_and(|r| !r.stdout.trim().is_empty());
    let mut args = vec!["pull", "--no-edit"];
    if !configured {
        args.push("--no-rebase");
    }
    exclusive(|| run_net(dir, &args))
}

/// 推送；当前分支还没有上游时顺手建立（推到 origin 或唯一的那个远程）。
pub fn push(dir: &Path, branch: Option<&str>, has_upstream: bool) -> Result<String, String> {
    if has_upstream {
        return run_net(dir, &["push"]);
    }
    let branch = branch.ok_or(::djg_l10n::t!("游离 HEAD 上不能直接推送，请先切到一个分支"))?;
    check_ref(branch)?;
    let remotes = run(dir, &["remote"])?;
    let mut names = remotes.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = names.next().ok_or(::djg_l10n::t!("这个仓库还没有远程仓库，请先在终端里用 git remote add 添加"))?;
    let remote = if remotes.lines().any(|l| l.trim() == "origin") { "origin" } else { first };
    check_ref(remote)?;
    run_net(dir, &["push", "-u", remote, branch])
}

// ---- Diff --------------------------------------------------------------------------------------

/// 一个文件或一组改动的增减行数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineStat {
    pub added: usize,
    pub deleted: usize,
}

impl LineStat {
    pub fn is_empty(self) -> bool {
        self.added == 0 && self.deleted == 0
    }

    pub fn add(&mut self, other: Self) {
        self.added = self.added.saturating_add(other.added);
        self.deleted = self.deleted.saturating_add(other.deleted);
    }
}

/// 暂存区与工作区各自的文件增减行数（键是相对仓库根的路径）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffStats {
    pub staged: HashMap<String, LineStat>,
    pub unstaged: HashMap<String, LineStat>,
}

/// 统计暂存区、工作区改动以及未跟踪新文件的增减行数。
pub fn diff_stats(dir: &Path, untracked: &[String]) -> DiffStats {
    const MAX_UNTRACKED_COUNT: usize = 300;
    const MAX_UNTRACKED_BYTES: u64 = 2 * 1024 * 1024;

    let staged =
        run(dir, &["diff", "--cached", "--numstat", "-z", "-M"]).map(|out| parse_numstat(&out)).unwrap_or_default();
    let mut unstaged = run(dir, &["diff", "--numstat", "-z"]).map(|out| parse_numstat(&out)).unwrap_or_default();
    for rel in untracked.iter().take(MAX_UNTRACKED_COUNT) {
        if let Some(lines) = count_text_lines(&dir.join(rel), MAX_UNTRACKED_BYTES) {
            unstaged.insert(rel.clone(), LineStat { added: lines, deleted: 0 });
        }
    }
    DiffStats { staged, unstaged }
}

/// 解析 `git diff --numstat -z` 的输出。
/// 普通条目：`<add>\t<del>\t<path>\0`
/// 重命名/复制：`<add>\t<del>\t\0<old_path>\0<new_path>\0`
fn parse_numstat(out: &str) -> HashMap<String, LineStat> {
    let mut map = HashMap::new();
    let mut parts = out.split('\0');
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        let mut fields = part.splitn(3, '\t');
        let (Some(add), Some(del), Some(rest)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let path = if rest.is_empty() {
            // 重命名/复制：先跳过旧路径，取新路径
            let _old = parts.next();
            let Some(new_path) = parts.next() else { break };
            new_path
        } else {
            rest
        };
        // 二进制文件会输出 `-\t-\t`，跳过不计
        let (Ok(added), Ok(deleted)) = (add.parse::<usize>(), del.parse::<usize>()) else {
            continue;
        };
        map.insert(path.to_string(), LineStat { added, deleted });
    }
    map
}

/// 统计普通文本文件的行数；超过大小上限或像是二进制文件时返回 `None`。
fn count_text_lines(path: &Path, max_bytes: u64) -> Option<usize> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    if meta.len() == 0 {
        return Some(0);
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 8192];
    let mut first = true;
    let mut lines = 0usize;
    let mut last_byte = b'\n';
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        if first && slice.contains(&0) {
            return None;
        }
        first = false;
        lines += slice.iter().filter(|&&b| b == b'\n').count();
        last_byte = slice[n - 1];
    }
    if last_byte != b'\n' {
        lines += 1;
    }
    Some(lines)
}

/// 工作区里一个文件相对暂存区的改动（还没被跟踪的新文件当作整个新增）。
pub fn diff_changes(dir: &Path, rel: &str) -> Result<String, String> {
    let tracked = run_in(dir, &["ls-files", "--error-unmatch", "--", rel], LOCAL_TIMEOUT, false)?.code == 0;
    if !tracked && dir.join(rel).is_file() {
        // 有差异时 `--no-index` 退出码是 1，不算出错
        let r = run_in(
            dir,
            &["diff", "--no-index", "--no-color", "--no-ext-diff", "--", "/dev/null", rel],
            LOCAL_TIMEOUT,
            false,
        )?;
        return if r.code <= 1 { Ok(r.stdout) } else { Err(failure(&r)) };
    }
    run(dir, &["diff", "--no-color", "--no-ext-diff", "--", rel])
}

/// 暂存区里一个文件相对上一次提交的改动。
pub fn diff_staged(dir: &Path, rel: &str) -> Result<String, String> {
    // 限定了路径，git 就配不出重命名；是重命名的话把旧路径也带上
    let mut paths = vec![rel.to_string()];
    paths.extend(staged_renames(dir).into_iter().filter(|(_, to)| to == rel).map(|(from, _)| from));
    let mut args = vec!["diff", "--cached", "-M", "--no-color", "--no-ext-diff", "--"];
    args.extend(paths.iter().map(String::as_str));
    run(dir, &args)
}

/// 独立工作目录里，相对基线提交的全部改动：已经提交的、还没提交的，再加上没跟踪的新文件。
/// 只读，不动暂存区。
pub fn diff_since(dir: &Path, base: &str) -> Result<String, String> {
    /// 没跟踪的新文件最多补这么多个：构建产物没被忽略时，不让它拖垮界面。
    const MAX_UNTRACKED: usize = 200;
    /// 补丁总大小上限。
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    check_ref(base)?;
    let mut patch = run(dir, &["diff", "--no-color", "--no-ext-diff", "--no-renames", base, "--"])?;
    let mut truncated = patch.len() > MAX_BYTES;
    if truncated {
        let mut end = MAX_BYTES;
        while !patch.is_char_boundary(end) {
            end -= 1;
        }
        patch.truncate(end);
    }
    let listed = run(dir, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for rel in listed.split('\0').filter(|rel| !rel.is_empty()).take(MAX_UNTRACKED) {
        if truncated {
            break;
        }
        // 有差异时 `--no-index` 退出码是 1，不算出错
        let r = run_in(
            dir,
            &["diff", "--no-index", "--no-color", "--no-ext-diff", "--", "/dev/null", rel],
            LOCAL_TIMEOUT,
            false,
        )?;
        if r.code <= 1 {
            if patch.len() + r.stdout.len() > MAX_BYTES {
                truncated = true;
                break;
            }
            patch.push_str(&r.stdout);
        } else {
            log::warn!("git diff --no-index 失败（{}）：{}", r.code, rel);
        }
    }
    if truncated {
        patch.push_str("\n[... patch too large, truncated ...]\n");
    }
    Ok(patch)
}

/// 仓库里有没有提交（刚 `git init` 的还没有）。
/// 最近一次提交（HEAD）里这个文件的内容；HEAD 里没有它（新文件、还没有任何提交）就是 `None`。`rel` 相对仓库根目录 `dir`。
pub fn head_file(dir: &Path, rel: &Path) -> Result<Option<String>, String> {
    let spec = format!("HEAD:{}", rel.to_string_lossy().replace('\\', "/"));
    let r = run_in(dir, &["show", &spec], LOCAL_TIMEOUT, false)?;
    Ok((r.code == 0).then_some(r.stdout))
}

pub fn has_commits(dir: &Path) -> bool {
    run_in(dir, &["rev-parse", "--verify", "-q", "HEAD"], LOCAL_TIMEOUT, false).is_ok_and(|r| r.code == 0)
}

/// 一次提交的说明与全部改动。
pub fn show(dir: &Path, hash: &str) -> Result<(CommitInfo, String), String> {
    check_ref(hash)?;
    let head = run(dir, &["show", "-s", "--format=%H%x1f%an <%ae>%x1f%aI%x1f%B", hash])?;
    let f: Vec<&str> = head.splitn(4, '\x1f').collect();
    let info = CommitInfo {
        hash: f.first().copied().unwrap_or(hash).trim().to_string(),
        author: f.get(1).copied().unwrap_or("").to_string(),
        date: f.get(2).copied().unwrap_or("").to_string(),
        message: f.get(3).copied().unwrap_or("").trim().to_string(),
    };
    let patch =
        run(dir, &["show", "--no-color", "--no-ext-diff", "--format=", "--patch", "-m", "--first-parent", hash])?;
    Ok((info, patch))
}

#[derive(Clone, Debug, Default)]
pub struct CommitInfo {
    pub hash: String,
    pub author: String,
    pub date: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::{LineStat, diff_since, diff_stats, parse_numstat};
    use crate::testkit::{Repo, commit_all, git, write};

    #[test]
    fn 相对基线的改动含已提交的_没提交的和没跟踪的新文件_且不动暂存区() {
        let Some(repo) = Repo::new() else { return };
        let base = git(&repo.dir, &["rev-parse", "HEAD"]);
        write(&repo.dir.join("committed.txt"), "from-a-commit\n");
        commit_all(&repo.dir, "add committed.txt");
        write(&repo.dir.join("a.txt"), "edited-after\n");
        write(&repo.dir.join("fresh.txt"), "never-added\n");
        let before = git(&repo.dir, &["status", "--porcelain"]);

        let patch = diff_since(&repo.dir, &base).unwrap();
        for need in ["committed.txt", "from-a-commit", "a.txt", "edited-after", "fresh.txt", "never-added"] {
            assert!(patch.contains(need), "{need} is missing from the patch:\n{patch}");
        }
        assert!(!patch.contains("init"), "nothing from before the baseline");
        assert_eq!(git(&repo.dir, &["status", "--porcelain"]), before, "the index and the files are untouched");

        // 没有改动就是空
        let head = git(&repo.dir, &["rev-parse", "HEAD"]);
        git(&repo.dir, &["checkout", "-q", "--", "a.txt"]);
        std::fs::remove_file(repo.dir.join("fresh.txt")).unwrap();
        assert_eq!(diff_since(&repo.dir, &head).unwrap(), "");
    }

    #[test]
    fn 基线不是提交时报错而不是给出空的对比() {
        let Some(repo) = Repo::new() else { return };
        assert!(diff_since(&repo.dir, "not-a-commit").is_err());
    }

    #[test]
    fn 解析_numstat_支持普通_重命名与二进制() {
        let raw = "12\t3\tsrc/main.rs\x004\t0\t\0old.rs\0new.rs\0-\t-\timage.png\0-\t-\t\0a.bin\0b.bin\0";
        let stats = parse_numstat(raw);
        assert_eq!(stats.get("src/main.rs"), Some(&LineStat { added: 12, deleted: 3 }));
        assert_eq!(stats.get("new.rs"), Some(&LineStat { added: 4, deleted: 0 }));
        assert_eq!(stats.get("image.png"), None);
        assert_eq!(stats.get("b.bin"), None);
    }

    #[test]
    fn 统计暂存区_工作区与未跟踪文件的增减行数() {
        let Some(repo) = Repo::new() else { return };
        write(&repo.dir.join("a.txt"), "line1\nline2\nline3\n");
        commit_all(&repo.dir, "seed a.txt");

        // 暂存一次修改
        write(&repo.dir.join("a.txt"), "line1\nline2-mod\nline3\nline4\n");
        git(&repo.dir, &["add", "a.txt"]);
        // 工作区再改一次
        write(&repo.dir.join("a.txt"), "line1\nline2-mod\nline3\nline4\nline5\n");
        // 未跟踪新文件（末尾无换行）
        write(&repo.dir.join("new.txt"), "one\ntwo");
        // 未跟踪二进制文件
        std::fs::write(repo.dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();

        let stats = diff_stats(&repo.dir, &["new.txt".to_string(), "bin.dat".to_string()]);
        assert_eq!(stats.staged.get("a.txt"), Some(&LineStat { added: 2, deleted: 1 }));
        assert_eq!(stats.unstaged.get("a.txt"), Some(&LineStat { added: 1, deleted: 0 }));
        assert_eq!(stats.unstaged.get("new.txt"), Some(&LineStat { added: 2, deleted: 0 }));
        assert_eq!(stats.unstaged.get("bin.dat"), None);
    }
}
