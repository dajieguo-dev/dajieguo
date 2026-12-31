use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use djg_plugins::git::{self, Change, Run};
use djg_plugins::worktree;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-git-extra-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(strip_verbatim(dir.canonicalize().unwrap()))
    }
}

// git for Windows 的 MinGW 文件 API 不认 canonicalize 带出的 \\?\ 前缀，传给 git 的路径统一剥掉
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    git::run(dir, args).unwrap_or_else(|e| panic!("git {args:?} 失败：{e}"))
}

fn init_repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git_ok(path, &["init", "-q", "-b", "main"]);
    let hooks_dir = path.join(".git/djg-no-hooks");
    fs::create_dir_all(&hooks_dir).unwrap();
    let excludes = path.join(".git/djg-empty-excludes");
    fs::write(&excludes, b"").unwrap();
    for (key, val) in [
        ("user.name", "tester"),
        ("user.email", "tester@example.com"),
        ("commit.gpgsign", "false"),
        ("tag.gpgsign", "false"),
        ("core.autocrlf", "false"),
        ("core.hooksPath", hooks_dir.to_str().unwrap()),
        ("core.excludesFile", excludes.to_str().unwrap()),
    ] {
        git_ok(path, &["config", key, val]);
    }
}

#[test]
fn status_非仓库空仓库各改动类型改名与软链接调用路径() {
    if !git::available() {
        return;
    }
    let root = TempRoot::new("status");
    let plain = root.0.join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert!(git::status(&plain).unwrap().is_none());

    let repo = root.0.join("repo");
    init_repo(&repo);
    let empty = git::status(&repo).unwrap().unwrap();
    assert!(!empty.has_commits() && empty.head.is_empty() && empty.branch.as_deref() == Some("main"));

    write(&repo.join("tracked.txt"), "one\n");
    write(&repo.join("old name.txt"), "rename me\n");
    write(&repo.join(".gitignore"), "ignored/\n");
    git_ok(&repo, &["add", "tracked.txt", "old name.txt", ".gitignore"]);
    git_ok(&repo, &["commit", "-q", "-m", "init"]);

    write(&repo.join("tracked.txt"), "two\n");
    git_ok(&repo, &["mv", "old name.txt", "renamed 中文.txt"]);
    write(&repo.join("new file.txt"), "untracked\n");
    write(&repo.join("staged.txt"), "staged\n");
    git_ok(&repo, &["add", "staged.txt"]);
    write(&repo.join("ignored/a.log"), "ignored content\n");

    #[cfg(unix)]
    let st = {
        let link = root.0.join("repo-link");
        std::os::unix::fs::symlink(&repo, &link).unwrap();
        let st = git::status(&link).unwrap().unwrap();
        assert_eq!(st.toplevel, link, "toplevel 应按调用者传入的符号链接路径写回");
        assert_eq!(st.git_dir, link.join(".git"));
        st
    };
    #[cfg(not(unix))]
    let st = git::status(&repo).unwrap().unwrap();
    assert_eq!(st.branch.as_deref(), Some("main"));
    assert_eq!(st.head.len(), 7);
    assert!(st.has_commits() && st.upstream.is_none() && st.ahead == 0 && st.behind == 0);

    let tracked = st.change("tracked.txt").unwrap();
    assert_eq!((tracked.index, tracked.worktree, tracked.badge()), ('.', 'M', 'M'));
    assert!(tracked.unstaged() && !tracked.staged() && !tracked.untracked() && !tracked.conflicted());

    let renamed = st.change("renamed 中文.txt").unwrap();
    assert_eq!(renamed.from.as_deref(), Some("old name.txt"));
    assert_eq!((renamed.index, renamed.worktree, renamed.badge()), ('R', '.', 'R'));
    assert!(renamed.staged() && !renamed.unstaged());
    assert!(st.change("old name.txt").is_none());

    let untracked = st.change("new file.txt").unwrap();
    assert_eq!((untracked.index, untracked.worktree, untracked.badge()), ('?', '?', 'U'));
    assert!(untracked.untracked() && untracked.unstaged() && !untracked.staged());

    let staged = st.change("staged.txt").unwrap();
    assert_eq!((staged.index, staged.worktree, staged.badge()), ('A', '.', 'A'));
    assert!(staged.staged() && !staged.unstaged() && !staged.untracked());

    assert!(st.changes.iter().all(|c| !c.path.contains("ignored")));
    assert!(st.ignored.iter().any(|p| p.file_name().is_some_and(|n| n == "ignored")), "{:?}", st.ignored);
    assert_eq!(st.staged().count(), 2);
    assert_eq!(st.unstaged().count(), 2);
    assert_eq!(st.conflicts().count(), 0);
    assert!(!st.merging());
}

#[test]
fn status_合并冲突_uu_与_merging_标志及纯函数分类矩阵() {
    if !git::available() {
        return;
    }
    let root = TempRoot::new("conflict");
    let repo = root.0.join("repo");
    init_repo(&repo);
    write(&repo.join("a.txt"), "base\n");
    git_ok(&repo, &["add", "a.txt"]);
    git_ok(&repo, &["commit", "-q", "-m", "base"]);

    git_ok(&repo, &["switch", "-q", "-c", "other"]);
    write(&repo.join("a.txt"), "other\n");
    git_ok(&repo, &["commit", "-q", "-am", "other"]);
    git_ok(&repo, &["switch", "-q", "main"]);
    write(&repo.join("a.txt"), "main\n");
    git_ok(&repo, &["commit", "-q", "-am", "main"]);

    assert!(git::run(&repo, &["merge", "other"]).is_err());
    let st = git::status(&repo).unwrap().unwrap();
    assert!(st.merging());
    assert_eq!(st.conflicts().count(), 1);
    assert_eq!(st.staged().count(), 0);
    let c = st.change("a.txt").unwrap();
    assert_eq!((c.index, c.worktree, c.badge()), ('U', 'U', '!'));
    assert!(c.conflicted() && !c.staged() && !c.unstaged());

    git_ok(&repo, &["merge", "--abort"]);
    assert!(!git::status(&repo).unwrap().unwrap().merging());

    for (index, worktree, conflicted, badge) in [
        ('U', 'A', true, '!'),
        ('A', 'U', true, '!'),
        ('A', 'A', true, '!'),
        ('D', 'D', true, '!'),
        ('.', 'D', false, 'D'),
        ('M', '.', false, 'M'),
        ('.', '.', false, '.'),
    ] {
        let c = Change { path: "p".into(), from: None, index, worktree };
        assert_eq!(c.conflicted(), conflicted, "({index}{worktree}) conflicted");
        assert_eq!(c.badge(), badge, "({index}{worktree}) badge");
        if conflicted {
            assert!(!c.staged() && !c.unstaged());
        }
    }
    let ad = Change { path: "p".into(), from: None, index: 'A', worktree: 'D' };
    assert!(ad.staged() && ad.unstaged());
}

#[test]
fn worktree_游离_head_探测与带子目录_inspect_大小和其他工作树() {
    if !git::available() {
        return;
    }
    let root = TempRoot::new("worktree-probe");
    let repo = root.0.join("repo");
    init_repo(&repo);
    write(&repo.join("root.txt"), "0123456789\n");
    write(&repo.join("sub/file.txt"), "hello\n");
    git_ok(&repo, &["add", "root.txt", "sub/file.txt"]);
    git_ok(&repo, &["commit", "-q", "-m", "init"]);

    let expected_bytes: u64 =
        [repo.join("root.txt"), repo.join("sub/file.txt")].iter().map(|p| fs::metadata(p).unwrap().len()).sum();
    let full_oid = git_ok(&repo, &["rev-parse", "HEAD"]).trim().to_string();

    git_ok(&repo, &["update-ref", "--no-deref", "HEAD", &full_oid]);
    let st = git::status(&repo).unwrap().unwrap();
    assert!(st.branch.is_none() && st.has_commits() && st.head == full_oid[..7]);
    let probe = worktree::probe(&repo).unwrap();
    assert_eq!(probe.branch, None);
    assert!(probe.has_commits);

    let external_root = root.0.join("external-worktrees");
    fs::create_dir_all(&external_root).unwrap();
    let wt_path = external_root.join("linked-wt");
    git_ok(&repo, &["worktree", "add", "-q", "-b", "linked-br", wt_path.to_str().unwrap(), "HEAD"]);

    let pre = worktree::inspect(&repo.join("sub"), &external_root).unwrap();
    assert_eq!(pre.repo_root.canonicalize().unwrap(), repo.canonicalize().unwrap());
    assert_eq!(pre.subdir, PathBuf::from("sub"));
    assert_eq!(pre.need_bytes, Some(expected_bytes), "子目录调用 inspect 也应估算整个仓库的检出大小");
    assert_eq!(pre.head_oid, full_oid);
    assert_eq!(pre.head_branch, None, "游离 HEAD 没有可合回的分支");
    assert_eq!(worktree::inspect(&repo, &external_root).unwrap().need_bytes, Some(expected_bytes));
    #[cfg(unix)]
    assert!(pre.free_bytes.is_some());
    assert_eq!(pre.others.len(), 1);
    assert_eq!(pre.others[0].branch.as_deref(), Some("linked-br"));
    assert!(!pre.others[0].locked && !pre.others[0].prunable && !pre.others[0].head.is_empty());
    assert_eq!(worktree::pending_changes(&repo), Some((0, 0)));

    git_ok(&repo, &["worktree", "remove", wt_path.to_str().unwrap()]);
    assert!(worktree::inspect(&repo.join("sub"), &external_root).unwrap().others.is_empty());

    let no_commit = root.0.join("no-commit");
    init_repo(&no_commit);
    assert!(worktree::inspect(&no_commit, &external_root).is_err());
    assert_eq!(worktree::pending_changes(&root.0), None);
    assert!(worktree::probe(&root.0).is_none());
}

#[test]
fn git_run_退出码_failure_回退_exclusive_与超时终止钩子进程组() {
    if !git::available() {
        return;
    }
    let root = TempRoot::new("run");
    let plain = root.0.join("plain");
    fs::create_dir_all(&plain).unwrap();

    assert!(git::run(&plain, &["--version"]).unwrap().contains("git version"));
    assert!(git::run(&plain, &["rev-parse", "--show-toplevel"]).is_err());
    let failed = git::run_in(&plain, &["rev-parse", "--show-toplevel"], Duration::from_secs(5), false).unwrap();
    assert_ne!(failed.code, 0);
    assert!(!git::failure(&failed).is_empty());

    assert_eq!(git::failure(&Run { code: 3, stdout: " out \n".into(), stderr: "  ".into() }), "out");
    assert_eq!(git::failure(&Run { code: 7, stdout: "".into(), stderr: " err \n".into() }), "err");
    assert!(git::failure(&Run { code: 42, stdout: " ".into(), stderr: "\n".into() }).contains("42"));

    let repo = root.0.join("repo");
    init_repo(&repo);
    assert!(git::run(&repo, &["var", "GIT_AUTHOR_IDENT"]).unwrap().contains("tester@example.com"));
    assert_eq!(git::exclusive(|| 6 * 7), 42);

    #[cfg(unix)]
    {
        let script = repo.join("slow-fsmonitor.sh");
        fs::write(&script, "#!/bin/sh\nsleep 3\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let hook = script.to_str().unwrap().to_string();

        let started = std::time::Instant::now();
        let timed_out = git::run_in(
            &repo,
            &["-c", &format!("core.fsmonitor={hook}"), "status", "--porcelain"],
            Duration::from_millis(150),
            false,
        );
        let elapsed = started.elapsed();
        assert!(timed_out.is_err(), "超时应返回 Err 而非正常结果");
        assert!(elapsed < Duration::from_secs(2), "超时后应及时杀掉整个进程组，实际耗时 {elapsed:?}");
    }
}
