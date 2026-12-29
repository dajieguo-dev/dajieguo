//! 当前项目：文件树的目录缓存、对文件变化的监听、Git 状态。
//!
//! 文件面板、Git 面板、编辑器标签共用这一份：项目换了（`Model.workspace` 变了）就整个重来，
//! 磁盘上有东西变了（比如 Agent 刚改过文件）就合并一小会儿后统一刷新。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{Context, EventEmitter, SharedString, Task};
use notify::{EventKind, RecursiveMode, Watcher as _};

use crate::git::{self, Status};
use crate::model::Model;
use crate::prelude::*;

/// 一个目录最多列这么多项，再多的折叠成一行「还有 N 项」。
const LIST_LIMIT: usize = 5_000;
/// 磁盘上的变化攒这么久再处理，比如一次 `cargo build` 会连着改成千上万个文件。
const DEBOUNCE: Duration = Duration::from_millis(250);

pub enum ProjectEvent {
    /// 磁盘上有文件变了（已合并）：变化的绝对路径。
    Changed(Vec<PathBuf>),
}

impl EventEmitter<ProjectEvent> for Project {}

#[derive(Clone)]
pub struct Entry {
    pub name: SharedString,
    pub path: PathBuf,
    pub is_dir: bool,
}

#[derive(Default)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// 超过上限没列出来的项数。
    pub more: usize,
    pub error: Option<String>,
}

/// 这个项目在 Git 眼里是什么情况。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repo {
    /// 还没查过。
    Unknown,
    /// 不是 Git 仓库。
    None,
    /// 没找到 `git` 命令。
    NoGit,
    Git,
}

/// 文件树里的一行。
#[derive(Clone)]
pub struct Row {
    pub path: PathBuf,
    pub name: SharedString,
    pub depth: usize,
    pub kind: RowKind,
    /// Git 角标（`M` `A` `U` `D` `!`…）。
    pub badge: Option<char>,
    /// 被 `.gitignore` 忽略。
    pub ignored: bool,
    /// 文件夹里有改动的文件。
    pub dir_changed: bool,
}

#[derive(Clone, PartialEq)]
pub enum RowKind {
    Dir {
        expanded: bool,
    },
    File,
    /// 正在读取目录。
    Loading,
    Empty,
    /// 被省略的项数。
    More(usize),
    Error(String),
}

pub struct Project {
    root: PathBuf,
    linked: Vec<PathBuf>,
    independent: bool,
    git_root: Option<PathBuf>,
    /// 项目根切换代次：防止 A -> B -> A 快切时旧的目录读取结果覆盖新状态。
    root_gen: u64,
    /// 项目根的真实路径：文件监听回报的是真实路径（`/tmp/x` 回报成 `/private/tmp/x`），要换回项目里用的写法。
    real_root: PathBuf,
    listings: HashMap<PathBuf, Listing>,
    loading: HashSet<PathBuf>,
    /// 读目录时又来了新变化，读完要再读一遍。
    reload: HashSet<PathBuf>,
    expanded: HashSet<PathBuf>,
    /// 每个项目各自展开了哪些目录，切走再切回来还是原样。
    remembered: HashMap<PathBuf, HashSet<PathBuf>>,
    pub selected: Option<PathBuf>,

    repo: Repo,
    status: Option<Arc<Status>>,
    git_error: Option<String>,
    git_busy: bool,
    git_again: bool,
    /// 绝对路径 → 角标，给文件树查。
    badges: HashMap<PathBuf, char>,
    /// 里面有改动文件的目录。
    changed_dirs: HashSet<PathBuf>,
    ignored: HashSet<PathBuf>,

    watcher: Option<notify::RecommendedWatcher>,
    _watch_task: Option<Task<()>>,
    _observe: Subscription,
}

impl Project {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let roots = model.read(cx).workspace_paths();
        let independent = model.read(cx).workspace_entry(&roots[0]).is_some_and(|entry| entry.independent);
        let observe = cx.observe(&model, |this, model, cx| {
            let roots = model.read(cx).workspace_paths();
            let independent = model.read(cx).workspace_entry(&roots[0]).is_some_and(|entry| entry.independent);
            if roots[0] != this.root || roots[1..] != this.linked || independent != this.independent {
                this.set_roots(roots, independent, cx);
            }
        });
        let mut this = Self {
            root: PathBuf::new(),
            linked: Vec::new(),
            independent,
            git_root: None,
            root_gen: 0,
            real_root: PathBuf::new(),
            listings: HashMap::new(),
            loading: HashSet::new(),
            reload: HashSet::new(),
            expanded: HashSet::new(),
            remembered: HashMap::new(),
            selected: None,
            repo: Repo::Unknown,
            status: None,
            git_error: None,
            git_busy: false,
            git_again: false,
            badges: HashMap::new(),
            changed_dirs: HashSet::new(),
            ignored: HashSet::new(),
            watcher: None,
            _watch_task: None,
            _observe: observe,
        };
        this.set_roots(roots, independent, cx);
        this
    }

    // ---- 读 ----------------------------------------------------------------------------------

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn linked(&self) -> &[PathBuf] {
        &self.linked
    }

    pub fn independent(&self) -> bool {
        self.independent
    }

    /// Git 面板可选的仓库根目录：独立工作区只列关联目录，项目型工作区列主目录与关联目录。
    pub fn git_candidates(&self) -> Vec<PathBuf> {
        if self.independent {
            self.linked.clone()
        } else {
            let mut list = vec![self.root.clone()];
            list.extend(self.linked.iter().cloned());
            list
        }
    }

    pub fn active_git_root(&self) -> &Path {
        self.git_root.as_deref().unwrap_or(&self.root)
    }

    pub fn set_git_root(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.is_root(&dir) || self.git_root.as_deref() == Some(dir.as_path()) {
            return;
        }
        self.git_root = Some(dir);
        self.repo = Repo::Unknown;
        self.status = None;
        self.git_error = None;
        self.badges.clear();
        self.changed_dirs.clear();
        self.ignored.clear();
        self.refresh_git(cx);
        cx.notify();
    }

    pub fn repo(&self) -> Repo {
        self.repo
    }

    pub fn status(&self) -> Option<&Arc<Status>> {
        self.status.as_ref()
    }

    pub fn git_error(&self) -> Option<&str> {
        self.git_error.as_deref()
    }

    /// 路径（或它的某一级上层目录）是否被 `.gitignore` 忽略。
    pub fn is_ignored(&self, path: &Path) -> bool {
        !self.ignored.is_empty() && path.ancestors().any(|p| self.ignored.contains(p))
    }

    /// 把当前展开的树摊平成一行一行，给列表显示。
    pub fn rows(&self) -> Vec<Row> {
        let mut rows = Vec::new();
        if self.linked.is_empty() {
            self.push_dir(&self.root, 0, &mut rows);
        } else {
            let ordered: Vec<&PathBuf> = if self.independent {
                self.linked.iter().chain(std::iter::once(&self.root)).collect()
            } else {
                std::iter::once(&self.root).chain(&self.linked).collect()
            };
            for dir in ordered {
                let expanded = self.expanded.contains(dir);
                let name = if self.independent && dir == &self.root {
                    ::djg_l10n::t!("工作区文件").to_string()
                } else if self.linked.iter().chain([&self.root]).filter(|p| p.file_name() == dir.file_name()).count()
                    > 1
                {
                    crate::kit::tilde(dir)
                } else {
                    file_label(dir)
                };
                rows.push(Row {
                    path: dir.clone(),
                    name: name.into(),
                    depth: 0,
                    kind: RowKind::Dir { expanded },
                    badge: None,
                    ignored: false,
                    dir_changed: false,
                });
                if expanded {
                    self.push_dir(dir, 1, &mut rows);
                }
            }
        }
        rows
    }

    fn push_dir(&self, dir: &Path, depth: usize, rows: &mut Vec<Row>) {
        let plain = |path: PathBuf, name: &str, kind: RowKind| Row {
            path,
            name: name.to_string().into(),
            depth,
            kind,
            badge: None,
            ignored: false,
            dir_changed: false,
        };
        let Some(listing) = self.listings.get(dir) else {
            rows.push(plain(dir.to_path_buf(), ::djg_l10n::t!("正在读取…"), RowKind::Loading));
            return;
        };
        if let Some(error) = &listing.error {
            rows.push(plain(dir.to_path_buf(), ::djg_l10n::t!("无法读取这个文件夹"), RowKind::Error(error.clone())));
            return;
        }
        for entry in &listing.entries {
            let expanded = entry.is_dir && self.expanded.contains(&entry.path);
            rows.push(Row {
                path: entry.path.clone(),
                name: entry.name.clone(),
                depth,
                kind: if entry.is_dir { RowKind::Dir { expanded } } else { RowKind::File },
                badge: self.badges.get(&entry.path).copied(),
                ignored: self.is_ignored(&entry.path),
                dir_changed: entry.is_dir && self.changed_dirs.contains(&entry.path),
            });
            if expanded {
                self.push_dir(&entry.path, depth + 1, rows);
            }
        }
        if listing.entries.is_empty() {
            rows.push(plain(dir.to_path_buf(), ::djg_l10n::t!("空文件夹"), RowKind::Empty));
        }
        if listing.more > 0 {
            rows.push(plain(
                dir.to_path_buf(),
                &::djg_l10n::t!("还有 {} 项没有列出", listing.more),
                RowKind::More(listing.more),
            ));
        }
    }

    // ---- 换项目 ------------------------------------------------------------------------------

    pub fn is_root(&self, path: &Path) -> bool {
        path == self.root || self.linked.iter().any(|root| root == path)
    }

    fn set_roots(&mut self, mut roots: Vec<PathBuf>, independent: bool, cx: &mut Context<Self>) {
        self.independent = independent;
        let root = roots.remove(0);
        self.linked = roots;
        if !self.root.as_os_str().is_empty() {
            self.remembered.insert(self.root.clone(), std::mem::take(&mut self.expanded));
        }
        self.expanded = self.remembered.remove(&root).unwrap_or_default();
        self.expanded
            .retain(|p| (p != &root && p.starts_with(&root)) || self.linked.iter().any(|dir| p.starts_with(dir)));
        if !self.linked.is_empty() {
            if self.independent {
                self.expanded.insert(self.linked[0].clone());
            } else {
                self.expanded.insert(root.clone());
            }
        }
        let candidates = if self.independent {
            self.linked.clone()
        } else {
            std::iter::once(root.clone()).chain(self.linked.iter().cloned()).collect()
        };
        if !self.git_root.as_ref().is_some_and(|g| candidates.contains(g)) {
            self.git_root = candidates
                .iter()
                .find(|p| p.join(".git").exists())
                .cloned()
                .or_else(|| if self.independent { candidates.first().cloned() } else { Some(root.clone()) });
        }
        self.real_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        self.root = root.clone();
        self.root_gen += 1;
        self.listings.clear();
        self.loading.clear();
        self.reload.clear();
        self.selected = None;
        self.repo = Repo::Unknown;
        self.status = None;
        self.git_error = None;
        self.badges.clear();
        self.changed_dirs.clear();
        self.ignored.clear();
        // GPUI 的测试调度器只能由测试线程唤醒。测试通过显式刷新验证磁盘变化，
        // 系统文件监听回调只在实际应用中启用。
        if !cfg!(test) {
            self.start_watching(cx);
        }
        if self.linked.is_empty() {
            self.load_dir(root, cx);
        }
        let expanded: Vec<PathBuf> = self.expanded.iter().cloned().collect();
        for dir in expanded {
            self.load_dir(dir, cx);
        }
        self.refresh_git(cx);
        cx.notify();
    }

    // ---- 目录 --------------------------------------------------------------------------------

    fn load_dir(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if !self.loading.insert(dir.clone()) {
            // 已经在读了：读完再读一遍，不然会漏掉这之间的变化
            self.reload.insert(dir);
            return;
        }
        let gen_id = self.root_gen;
        cx.spawn(async move |this, cx| {
            let listing = cx.background_executor().spawn({
                let dir = dir.clone();
                async move { read_listing(&dir) }
            });
            let listing = listing.await;
            let _ = this.update(cx, |this, cx| {
                if this.root_gen != gen_id {
                    return;
                }
                this.loading.remove(&dir);
                if dir.starts_with(&this.root) || this.linked.iter().any(|root| dir.starts_with(root)) {
                    this.listings.insert(dir.clone(), listing);
                }
                if this.reload.remove(&dir) {
                    this.load_dir(dir, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 展开或收起一个目录。
    pub fn toggle(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if self.expanded.remove(dir) {
            self.unwatch_dir(dir);
        } else {
            self.expand(dir, cx);
        }
        cx.notify();
    }

    pub fn expand(&mut self, dir: &Path, cx: &mut Context<Self>) {
        if self.expanded.insert(dir.to_path_buf()) {
            self.watch_dir(dir);
        }
        if !self.listings.contains_key(dir) {
            self.load_dir(dir.to_path_buf(), cx);
        }
        cx.notify();
    }

    pub fn collapse_all(&mut self, cx: &mut Context<Self>) {
        let dirs: Vec<PathBuf> = self.expanded.drain().collect();
        for dir in dirs {
            self.unwatch_dir(&dir);
        }
        cx.notify();
    }

    /// 重新读所有已展开的目录与 Git 状态。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.linked.is_empty() {
            self.load_dir(self.root.clone(), cx);
        }
        let dirs: Vec<PathBuf> = self.expanded.iter().cloned().collect();
        for dir in dirs {
            self.load_dir(dir, cx);
        }
        self.refresh_git(cx);
    }

    /// 在树里选中并露出一个文件：把它上面的目录都展开。不在项目里的路径不处理。
    pub fn reveal(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(base) = std::iter::once(&self.root).chain(&self.linked).find(|dir| path.starts_with(dir)) else {
            return;
        };
        if path == base {
            return;
        }
        let parents: Vec<PathBuf> = path
            .ancestors()
            .skip(1)
            .take_while(|p| p.starts_with(base) && (!self.linked.is_empty() || *p != base))
            .map(Path::to_path_buf)
            .collect();
        for dir in parents {
            self.expand(&dir, cx);
        }
        self.selected = Some(path.to_path_buf());
        cx.notify();
    }

    // ---- Git ---------------------------------------------------------------------------------

    /// 重新读 Git 状态（后台）。正在读时记一笔，读完再读一次。
    pub fn refresh_git(&mut self, cx: &mut Context<Self>) {
        if self.git_busy {
            self.git_again = true;
            return;
        }
        self.git_busy = true;
        let root = self.active_git_root().to_path_buf();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn({
                let root = root.clone();
                // 找 git 要读登录 shell 的环境，头一回可能要几百毫秒，所以也放在后台
                async move { if git::available() { Some(git::status(&root)) } else { None } }
            });
            let result = result.await;
            let _ = this.update(cx, |this, cx| this.git_done(root, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn git_done(&mut self, root: PathBuf, result: Option<Result<Option<Status>, String>>, cx: &mut Context<Self>) {
        self.git_busy = false;
        let Some(result) = result else {
            self.repo = Repo::NoGit;
            self.git_again = false;
            cx.notify();
            return;
        };
        if root != self.active_git_root() {
            // 读的时候项目已经换了，这份结果作废
            self.git_again = false;
            self.refresh_git(cx);
            return;
        }
        match result {
            Ok(Some(status)) => {
                self.repo = Repo::Git;
                self.git_error = None;
                self.index(&status);
                self.status = Some(Arc::new(status));
            }
            Ok(None) => {
                self.repo = Repo::None;
                self.git_error = None;
                self.status = None;
                self.badges.clear();
                self.changed_dirs.clear();
                self.ignored.clear();
            }
            Err(e) => {
                // 保留上一次的状态，只记下错误
                log::warn!("读取 Git 状态失败：{e}");
                self.git_error = Some(e);
            }
        }
        cx.notify();
        if std::mem::take(&mut self.git_again) {
            self.refresh_git(cx);
        }
    }

    /// 把状态整理成按路径查的表。
    fn index(&mut self, status: &Status) {
        self.badges.clear();
        self.changed_dirs.clear();
        for change in &status.changes {
            let path = status.toplevel.join(&change.path);
            for dir in path.ancestors().skip(1).take_while(|p| p.starts_with(&status.toplevel)) {
                if !self.changed_dirs.insert(dir.to_path_buf()) {
                    break;
                }
            }
            self.badges.insert(path, change.badge());
        }
        self.ignored = status.ignored.iter().cloned().collect();
    }

    // ---- 监听磁盘变化 ------------------------------------------------------------------------

    fn start_watching(&mut self, cx: &mut Context<Self>) {
        self.watcher = None;
        self._watch_task = None;
        // 变化的路径合并进共享集合，通道只传「有变化」的信号（容量 1），不会无限堆积
        let dirty = std::sync::Arc::new(std::sync::Mutex::new(HashSet::<PathBuf>::new()));
        let (tx, rx) = async_channel::bounded::<()>(1);
        let handler = {
            let dirty = dirty.clone();
            move |res: notify::Result<notify::Event>| {
                if let Ok(event) = res
                    && !matches!(event.kind, EventKind::Access(_))
                {
                    if let Ok(mut set) = dirty.lock() {
                        set.extend(event.paths);
                    }
                    let _ = tx.try_send(());
                }
            }
        };
        match notify::recommended_watcher(handler) {
            Ok(mut watcher) => {
                // 仓库里整个监听（改动深处的文件也要反映到 Git 状态上）；
                // 别的文件夹（比如家目录）太大，只看已展开的那几层。
                if in_repo(&self.root) {
                    if let Err(e) = watcher.watch(&self.root, RecursiveMode::Recursive) {
                        log::warn!("监听 {} 失败：{e}", self.root.display());
                    }
                } else if let Err(e) = watcher.watch(&self.root, RecursiveMode::NonRecursive) {
                    log::warn!("监听 {} 失败：{e}", self.root.display());
                }
                self.watcher = Some(watcher);
            }
            Err(e) => log::warn!("无法监听文件变化：{e}"),
        }
        let expanded: Vec<PathBuf> = self.expanded.iter().cloned().collect();
        for dir in expanded {
            self.watch_dir(&dir);
        }
        self._watch_task = Some(cx.spawn(async move |this, cx| {
            while rx.recv().await.is_ok() {
                // 攒一会儿，把这段时间里到的变化一起处理
                cx.background_executor().timer(DEBOUNCE).await;
                let paths = dirty.lock().map(|mut set| std::mem::take(&mut *set)).unwrap_or_default();
                if this.update(cx, |this, cx| this.on_disk_changed(paths, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    fn watch_dir(&mut self, dir: &Path) {
        // 仓库里已经整个监听了
        if dir == self.root || (dir.starts_with(&self.root) && (self.repo == Repo::Git || in_repo(&self.root))) {
            return;
        }
        if let Some(watcher) = self.watcher.as_mut() {
            let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
        }
    }

    fn unwatch_dir(&mut self, dir: &Path) {
        if dir == self.root || (dir.starts_with(&self.root) && (self.repo == Repo::Git || in_repo(&self.root))) {
            return;
        }
        if let Some(watcher) = self.watcher.as_mut() {
            let _ = watcher.unwatch(dir);
        }
    }

    fn on_disk_changed(&mut self, paths: HashSet<PathBuf>, cx: &mut Context<Self>) {
        let git_dir = self.status.as_ref().map(|s| s.git_dir.clone());
        let mut git_touched = false;
        let mut relevant = Vec::new();
        for path in paths {
            let path = match path.strip_prefix(&self.real_root) {
                Ok(rest) => self.root.join(rest),
                Err(_) => path,
            };
            if path.file_name().is_some_and(|n| n == ".DS_Store") {
                continue;
            }
            // .git 里面只有暂存区、HEAD 这几个文件的变化说明状态变了，其余（对象、日志）都是噪音
            let inside_git = match &git_dir {
                Some(dir) => path.starts_with(dir),
                None => path.components().any(|c| c.as_os_str() == ".git"),
            };
            if inside_git {
                let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if matches!(name.as_str(), "index" | "HEAD" | "MERGE_HEAD" | "REBASE_HEAD" | "CHERRY_PICK_HEAD")
                    && git_dir.as_ref().is_none_or(|dir| path.parent() == Some(dir.as_path()))
                {
                    git_touched = true;
                }
                continue;
            }
            // 被忽略的目录（target、node_modules…）里的变化不理会
            if self.is_ignored(&path) {
                continue;
            }
            relevant.push(path);
        }
        if relevant.is_empty() && !git_touched {
            return;
        }
        let mut dirs = HashSet::new();
        for path in &relevant {
            if let Some(parent) = path.parent()
                && self.listings.contains_key(parent)
            {
                dirs.insert(parent.to_path_buf());
            }
            if self.listings.contains_key(path) {
                dirs.insert(path.clone());
            }
        }
        for dir in dirs {
            self.load_dir(dir, cx);
        }
        self.refresh_git(cx);
        if !relevant.is_empty() {
            cx.emit(ProjectEvent::Changed(relevant));
        }
    }

    // ---- 文件操作 ----------------------------------------------------------------------------

    /// 新建一个空文件（上层目录不存在就一起建）。
    pub fn create_file(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                ::djg_l10n::t!("「{}」已经存在", file_label(path))
            } else {
                e.to_string()
            }
        })?;
        self.changed_under(path, cx);
        Ok(())
    }

    pub fn create_dir(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<(), String> {
        if path.exists() {
            return Err(::djg_l10n::t!("「{}」已经存在", file_label(path)));
        }
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
        self.changed_under(path, cx);
        Ok(())
    }

    pub fn rename(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) -> Result<(), String> {
        if self.is_root(from) {
            return Err(::djg_l10n::t!("请在工作区设置里管理根目录。").into());
        }
        if to.exists() {
            return Err(::djg_l10n::t!("「{}」已经存在", file_label(to)));
        }
        std::fs::rename(from, to).map_err(|e| e.to_string())?;
        self.changed_under(from, cx);
        self.changed_under(to, cx);
        Ok(())
    }

    /// 移到废纸篓（可以找回）。
    pub fn trash(&mut self, path: &Path, cx: &mut Context<Self>) -> Result<(), String> {
        if self.is_root(path) {
            return Err(::djg_l10n::t!("请在工作区设置里管理根目录。").into());
        }
        trash(path)?;
        self.changed_under(path, cx);
        Ok(())
    }

    /// 自己动了磁盘：不等监听的回报，先把这一处的目录重新读一遍。
    fn changed_under(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(parent) = path.parent()
            && (self.listings.contains_key(parent) || parent == self.root)
        {
            self.load_dir(parent.to_path_buf(), cx);
        }
        self.refresh_git(cx);
        cx.emit(ProjectEvent::Changed(vec![path.to_path_buf()]));
    }
}

fn file_label(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

/// 这个文件夹是不是在某个 Git 仓库里（它自己或上层有 `.git`）。
fn in_repo(dir: &Path) -> bool {
    dir.ancestors().any(|p| p.join(".git").exists())
}

/// 读一个目录：文件夹在前，各自按名字（不分大小写）排；不列 `.git` 与 `.DS_Store`。
fn read_listing(dir: &Path) -> Listing {
    let read = match std::fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) => return Listing { error: Some(e.to_string()), ..Listing::default() },
    };
    let mut entries: Vec<Entry> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name == ".git" || name == ".DS_Store" {
                return None;
            }
            let path = entry.path();
            // 符号链接按它指向的东西算
            let is_dir = match entry.file_type() {
                Ok(t) if t.is_symlink() => path.is_dir(),
                Ok(t) => t.is_dir(),
                Err(_) => false,
            };
            Some(Entry { name: name.into(), path, is_dir })
        })
        .collect();
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    let more = entries.len().saturating_sub(LIST_LIMIT);
    entries.truncate(LIST_LIMIT);
    Listing { entries, more, error: None }
}

#[cfg(target_os = "macos")]
fn trash(path: &Path) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    let path = path.to_str().ok_or(::djg_l10n::t!("路径不是有效的 UTF-8"))?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|e| e.localizedDescription().to_string())
}

/// Windows 的回收站、Linux 的垃圾箱：文件还能找回，不能直接删。
#[cfg(not(target_os = "macos"))]
fn trash(path: &Path) -> Result<(), String> {
    ::trash::delete(path).map_err(|e| e.to_string())
}
