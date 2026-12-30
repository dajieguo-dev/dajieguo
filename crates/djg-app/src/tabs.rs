//! 右侧栏的标签：只管「有哪些、哪个在前台、怎么排」，不碰界面；`Model` 持有一份。
//!
//! 规则（和浏览器、代码编辑器里的习惯一致）：
//! - 同一个对象只开一个标签，再打开就是切过去；文件树、Git 这两个页面也各只有一个；
//! - 新标签插在当前标签右边；关掉前台标签后回到最近用过的那个；可以一个都不剩（右侧栏显示打开新标签的入口页）；
//! - **预览标签**：从文件树、Git 单击打开的文件与 Diff，下一次预览会原位替换它；固定、编辑后就不再被替换；
//! - **固定**的标签靠左，不被「关闭其他 / 全部关闭」关掉。
//!
//! 对话不在这里：中间主区只放当前这一个对话，换对话走左侧栏、搜索和前进后退。

use std::path::{Path, PathBuf};

pub type TabId = u64;

/// 最多记住这么多个关掉的标签，供「重新打开」。
const CLOSED_LIMIT: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TabKind {
    /// 项目文件树。
    Files,
    /// Git：分支、更改、提交、历史。
    Git,
    File(PathBuf),
    Diff(DiffTarget),
    /// 终端；编号由 `TerminalDock` 分配，只在这次运行里有意义（不落盘，关了也不能「重新打开」）。
    Terminal(u64),
    /// 内置浏览器；编号由 `Model` 分配，只在这次运行里有意义（Cookie/登录态持久化在数据目录 `browser/`）。
    Browser(u64),
    /// 旁白提问：右侧边栏里的独立轻量对话，不打断主对话。
    SideQuestion(u64),
    /// 成本与效率中心（作为右侧栏标签页打开，便于对照主对话/编辑器）。
    CostCenter,
    /// 网络访问监控面板（默认关闭记录，开启后展示全部网络请求与更新检查）。
    NetworkMonitor,
    /// 运行监控面板（Harness Monitor：当前阶段、等待对象与活动摘要）。
    HarnessMonitor,
    /// 本次对话产生或修改的文件（交付物列表，方便办公模式下快速预览和定位）。
    Deliverables,
    /// 对话中附带的文件或图片预览（只读，不落盘）。
    Attachment(AttachmentTarget),
}

/// 对话消息里附带的文件或图片：在右侧栏标签页中只读查看。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AttachmentTarget {
    pub session_id: String,
    pub seq: u64,
    pub index: usize,
    pub name: String,
}

/// 看哪一份 Diff：仓库根 + 看什么。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DiffTarget {
    pub repo: PathBuf,
    pub what: DiffWhat,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DiffWhat {
    /// 工作区里某个文件的更改（含新建、还没被 Git 跟踪的文件）。路径相对仓库根。
    Changes(String),
    /// 已暂存的某个文件的更改。路径相对仓库根。
    Staged(String),
    /// 一次提交的全部更改（提交号）。
    Commit(String),
    /// 独立工作目录相对基线提交（完整哈希）的全部改动：已提交的、没提交的、没跟踪的新文件。
    Baseline(String),
}

#[derive(Clone, Debug)]
pub struct Tab {
    pub id: TabId,
    pub kind: TabKind,
    /// 预览标签：下一次预览会原位替换它。
    pub preview: bool,
    pub pinned: bool,
    /// 有没保存的修改（只有文件标签会有）。
    pub dirty: bool,
}

pub struct Tabs {
    list: Vec<Tab>,
    active: Option<TabId>,
    next_id: TabId,
    /// 用过的标签，最近用的在最后。
    recent: Vec<TabId>,
    /// 关掉的标签，最近关的在最后。
    closed: Vec<TabKind>,
}

impl Default for Tabs {
    /// 一个标签都没有。
    fn default() -> Self {
        Self::restore(Vec::new(), None)
    }
}

impl Tabs {
    /// 按给定的一串标签重建（启动时恢复）。`active` 是其中前台的序号；没有就停在第一个。
    pub fn restore(items: Vec<(TabKind, bool)>, active: Option<usize>) -> Self {
        let mut tabs = Self { list: Vec::new(), active: None, next_id: 1, recent: Vec::new(), closed: Vec::new() };
        // 和 `items` 一一对应：重复的那一项指向已经建好的标签
        let mut ids = Vec::new();
        for (kind, pinned) in items {
            let id = match tabs.find(&kind) {
                Some(id) => id,
                None => {
                    let id = tabs.fresh_id();
                    tabs.list.push(Tab { id, kind, preview: false, pinned, dirty: false });
                    id
                }
            };
            ids.push(id);
        }
        // 保持「固定的在最前」（排序是稳定的，各自的相对顺序不变）
        tabs.list.sort_by_key(|t| !t.pinned);
        let front = active.and_then(|ix| ids.get(ix)).copied().or_else(|| tabs.list.first().map(|t| t.id));
        if let Some(id) = front {
            tabs.activate(id);
        }
        tabs
    }

    fn fresh_id(&mut self) -> TabId {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    // ---- 读 ----------------------------------------------------------------------------------

    pub fn list(&self) -> &[Tab] {
        &self.list
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn active_id(&self) -> Option<TabId> {
        self.active
    }

    pub fn active(&self) -> Option<&Tab> {
        self.get(self.active?)
    }

    pub fn get(&self, id: TabId) -> Option<&Tab> {
        self.list.iter().find(|t| t.id == id)
    }

    pub fn index_of(&self, id: TabId) -> Option<usize> {
        self.list.iter().position(|t| t.id == id)
    }

    pub fn find(&self, kind: &TabKind) -> Option<TabId> {
        self.list.iter().find(|t| &t.kind == kind).map(|t| t.id)
    }

    pub fn can_reopen(&self) -> bool {
        !self.closed.is_empty()
    }

    /// 固定的标签总是排在最前面。
    fn pinned_count(&self) -> usize {
        self.list.iter().take_while(|t| t.pinned).count()
    }

    /// 最近用过的终端标签；没有就是最靠后的那个终端。
    pub fn recent_terminal(&self) -> Option<TabId> {
        let is_terminal = |id: &TabId| matches!(self.get(*id).map(|t| &t.kind), Some(TabKind::Terminal(_)));
        self.recent
            .iter()
            .rev()
            .copied()
            .find(is_terminal)
            .or_else(|| self.list.iter().rev().find(|t| matches!(t.kind, TabKind::Terminal(_))).map(|t| t.id))
    }

    /// 除 `id` 外可以被「关闭其他」关掉的（没固定的）。
    pub fn others(&self, id: TabId) -> Vec<TabId> {
        self.list.iter().filter(|t| t.id != id && !t.pinned).map(|t| t.id).collect()
    }

    /// `id` 右边可以被关掉的（没固定的）。
    pub fn right_of(&self, id: TabId) -> Vec<TabId> {
        let Some(ix) = self.index_of(id) else { return Vec::new() };
        self.list[ix + 1..].iter().filter(|t| !t.pinned).map(|t| t.id).collect()
    }

    /// 全部可以被「全部关闭」关掉的（没固定的）。
    pub fn closable(&self) -> Vec<TabId> {
        self.list.iter().filter(|t| !t.pinned).map(|t| t.id).collect()
    }

    // ---- 写 ----------------------------------------------------------------------------------

    /// 打开（已有就切过去）。`preview` 为真且这个对象还没开着时，替换掉现有的预览标签（只有文件与 Diff 有预览）。
    /// 对已经开着的标签，非预览地再打开一次会把它固定下来。
    pub fn open(&mut self, kind: TabKind, preview: bool) -> TabId {
        let preview = preview && matches!(kind, TabKind::File(_) | TabKind::Diff(_));
        if let Some(id) = self.find(&kind) {
            if !preview && let Some(tab) = self.list.iter_mut().find(|t| t.id == id) {
                tab.preview = false;
            }
            self.activate(id);
            return id;
        }
        let id = self.fresh_id();
        let tab = Tab { id, kind, preview, pinned: false, dirty: false };
        if preview && let Some(ix) = self.list.iter().position(|t| t.preview) {
            let old = self.list[ix].id;
            self.recent.retain(|&r| r != old);
            self.list[ix] = tab;
        } else {
            // 右边紧挨着前台标签；前台标签是固定的，也不能挤进固定区
            let after = self.active.and_then(|a| self.index_of(a)).map_or(self.list.len(), |ix| ix + 1);
            let at = after.max(self.pinned_count()).min(self.list.len());
            self.list.insert(at, tab);
        }
        self.activate(id);
        id
    }

    pub fn activate(&mut self, id: TabId) -> bool {
        if self.get(id).is_none() {
            return false;
        }
        self.active = Some(id);
        self.recent.retain(|&r| r != id);
        self.recent.push(id);
        true
    }

    /// 关掉一个标签。前台标签被关，就回到最近用过的；可以关光。返回是否真的关了。
    pub fn close(&mut self, id: TabId) -> bool {
        let Some(ix) = self.index_of(id) else { return false };
        let tab = self.list.remove(ix);
        self.recent.retain(|&r| r != id);
        // 终端、旁白提问与消息附件预览都是本次运行的临时标签，关了就没了
        if !matches!(tab.kind, TabKind::Terminal(_) | TabKind::SideQuestion(_) | TabKind::Attachment(_)) {
            self.closed.retain(|k| k != &tab.kind);
            self.closed.push(tab.kind);
            if self.closed.len() > CLOSED_LIMIT {
                self.closed.remove(0);
            }
        }
        if self.active == Some(id) {
            self.active = None;
            let next = self
                .recent
                .last()
                .copied()
                .or_else(|| self.list.get(ix.min(self.list.len().saturating_sub(1))).map(|t| t.id));
            if let Some(next) = next {
                self.activate(next);
            }
        }
        true
    }

    /// 重新打开最近关掉的那个（已经开着的跳过）。
    pub fn reopen(&mut self) -> Option<TabId> {
        while let Some(kind) = self.closed.pop() {
            if self.find(&kind).is_none() {
                return Some(self.open(kind, false));
            }
        }
        None
    }

    /// 把标签挪到第 `to` 个位置（按挪完以后的位置算）。固定的只能在固定区里挪，没固定的只能在普通区里挪。
    pub fn move_to(&mut self, id: TabId, to: usize) {
        let Some(ix) = self.index_of(id) else { return };
        let tab = self.list.remove(ix);
        let pinned = self.pinned_count();
        let (low, high) = if tab.pinned { (0, pinned) } else { (pinned, self.list.len()) };
        self.list.insert(to.clamp(low, high), tab);
    }

    /// 固定或取消固定；固定后排到固定区末尾，取消后排到普通区开头。
    pub fn set_pinned(&mut self, id: TabId, pinned: bool) {
        let Some(ix) = self.index_of(id) else { return };
        if self.list[ix].pinned == pinned {
            return;
        }
        let mut tab = self.list.remove(ix);
        tab.pinned = pinned;
        tab.preview = false;
        let at = self.pinned_count();
        self.list.insert(at, tab);
    }

    /// 预览标签变成正式标签。
    pub fn keep_open(&mut self, id: TabId) {
        if let Some(tab) = self.list.iter_mut().find(|t| t.id == id) {
            tab.preview = false;
        }
    }

    /// 同一个标签换个对象（文件改了名）。
    pub fn retarget(&mut self, id: TabId, kind: TabKind) {
        if let Some(tab) = self.list.iter_mut().find(|t| t.id == id) {
            tab.kind = kind;
        }
    }

    pub fn set_dirty(&mut self, path: &Path, dirty: bool) {
        for tab in self.list.iter_mut() {
            if matches!(&tab.kind, TabKind::File(p) if p == path) {
                tab.dirty = dirty;
                if dirty {
                    tab.preview = false;
                }
            }
        }
    }

    /// 往后（`step` > 0）或往前（< 0）切，首尾相接。返回切到的标签；一个标签都没有就是 `None`。
    pub fn cycle(&mut self, step: isize) -> Option<TabId> {
        if self.list.is_empty() {
            return None;
        }
        let len = self.list.len() as isize;
        let ix = self.active.and_then(|a| self.index_of(a)).unwrap_or(0) as isize;
        let id = self.list[(ix + step).rem_euclid(len) as usize].id;
        self.activate(id);
        Some(id)
    }

    /// 第 `n` 个（从 0 数）；超出就是最后一个。一个标签都没有就是 `None`。
    pub fn nth(&mut self, n: usize) -> Option<TabId> {
        let id = self.list.get(n.min(self.list.len().checked_sub(1)?))?.id;
        self.activate(id);
        Some(id)
    }
}

/// Diff 标签上的名字。
pub fn diff_title(target: &DiffTarget) -> String {
    let name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_string();
    match &target.what {
        DiffWhat::Changes(path) => ::djg_l10n::t!("{} · 更改", name(path)),
        DiffWhat::Staged(path) => ::djg_l10n::t!("{} · 已暂存", name(path)),
        DiffWhat::Commit(hash) => ::djg_l10n::t!("提交 {}", hash.chars().take(7).collect::<String>()),
        DiffWhat::Baseline(base) => ::djg_l10n::t!("对比基线 {}", base.chars().take(7).collect::<String>()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> TabKind {
        TabKind::File(PathBuf::from(name))
    }

    #[test]
    fn 同一个对象只开一个标签() {
        let mut tabs = Tabs::default();
        let git = tabs.open(TabKind::Git, false);
        let files = tabs.open(TabKind::Files, false);
        assert_eq!(tabs.open(TabKind::Git, false), git);
        assert_eq!(tabs.list().len(), 2);
        assert_eq!(tabs.active_id(), Some(git));
        assert_ne!(git, files);
    }

    #[test]
    fn 新标签插在当前标签右边() {
        let mut tabs = Tabs::default();
        let a = tabs.open(file("a"), false);
        let c = tabs.open(file("c"), false);
        tabs.activate(a);
        let b = tabs.open(file("b"), false);
        let order: Vec<TabId> = tabs.list().iter().map(|t| t.id).collect();
        assert_eq!(order, vec![a, b, c]);
    }

    #[test]
    fn 预览标签被下一次预览原位替换() {
        let mut tabs = Tabs::default();
        let first = tabs.open(file("a"), true);
        let second = tabs.open(file("b"), true);
        assert_eq!(tabs.list().len(), 1);
        assert_ne!(first, second);
        assert!(tabs.get(second).is_some_and(|t| t.preview));
        // 再正式打开一次就固定下来，之后的预览不再替换它
        tabs.open(file("b"), false);
        tabs.open(file("c"), true);
        assert_eq!(tabs.list().len(), 2);
        // 页面没有预览一说
        let files = tabs.open(TabKind::Files, true);
        assert!(tabs.get(files).is_some_and(|t| !t.preview));
    }

    #[test]
    fn 关掉前台标签回到最近用过的且可以关光() {
        let mut tabs = Tabs::default();
        let a = tabs.open(file("a"), false);
        let b = tabs.open(file("b"), false);
        let c = tabs.open(file("c"), false);
        tabs.activate(a);
        tabs.activate(c);
        assert!(tabs.close(c));
        assert_eq!(tabs.active_id(), Some(a));
        assert!(tabs.close(b));
        assert!(tabs.close(a));
        assert!(tabs.is_empty());
        assert_eq!(tabs.active_id(), None);
        assert!(tabs.active().is_none());
        // 关光了照样能切、能开
        assert_eq!(tabs.cycle(1), None);
        assert_eq!(tabs.nth(0), None);
        assert!(tabs.open(TabKind::Git, false) > 0);
    }

    #[test]
    fn 终端关了不能重新打开() {
        let mut tabs = Tabs::default();
        let note = tabs.open(file("a"), false);
        let term = tabs.open(TabKind::Terminal(7), false);
        assert_eq!(tabs.recent_terminal(), Some(term));
        tabs.close(term);
        tabs.close(note);
        assert_eq!(tabs.recent_terminal(), None);
        assert_eq!(tabs.reopen().and_then(|id| tabs.get(id).map(|t| t.kind.clone())), Some(file("a")));
        assert!(tabs.reopen().is_none());
    }

    #[test]
    fn 固定的靠左且不被批量关闭() {
        let mut tabs = Tabs::default();
        let a = tabs.open(file("a"), false);
        let b = tabs.open(file("b"), false);
        tabs.set_pinned(b, true);
        assert_eq!(tabs.list()[0].id, b);
        assert_eq!(tabs.closable(), vec![a]);
        assert_eq!(tabs.others(a), Vec::<TabId>::new());
    }

    #[test]
    fn 恢复时去重并停在记下的前台() {
        let tabs = Tabs::restore(vec![(file("a"), false), (file("a"), false), (TabKind::Git, true)], Some(2));
        assert_eq!(tabs.list().len(), 2);
        assert_eq!(tabs.active().map(|t| t.kind.clone()), Some(TabKind::Git));
        let none = Tabs::restore(vec![(file("a"), false)], None);
        assert_eq!(none.active().map(|t| t.kind.clone()), Some(file("a")));
    }
}
