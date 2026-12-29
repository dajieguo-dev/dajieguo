//! 整轮代码修改审查（方案 P09）：把一轮对话里 Agent 用 `edit` / `write` 改过的文件按文件串起来，
//! 给出这一轮的净差异、每次修改的来源（含子任务），并在有把握时整批恢复到这一轮开始前的样子。
//!
//! 能说什么、不能说什么（界面上也这样如实写明）：
//! - 只认 `edit` / `write` 留下的记录：每次修改都带着改动前后的完整版本（恢复版本，见 `checkpoint`）。
//!   命令（`bash`）改了哪些文件没有记录，这里只能数出本轮跑过几条命令；重命名、权限变化、二进制文件
//!   不是这两个工具能做的事，既不展示，也不声称它们没发生；
//! - 同一个文件改了好几次，就从第一次修改前的版本串到最后一次修改后的版本，逐段核对前后接得上。
//!   缺恢复版本、恢复版本读不出来、中间被你或别的程序改过（前后接不上），这个文件就只给逐次的差异，不能整体恢复；
//! - 恢复永远不覆盖后来的改动：磁盘上的内容必须正好是本轮最后一次写入的版本，编辑器里有没保存的草稿也不行；
//! - 整批恢复先逐个预检，全部通过才开始写；写的过程中某个文件失败就停下，如实列出已恢复、失败和没处理的文件。
//!   多个文件的写入不是原子的，所以不会有「已回滚」的说法。提交和推送永远是另一回事，这里不碰 Git。

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use djg_core::tool::RestoreForecast;
use djg_core::{EventKind, Harness, Part, SessionMeta, ToolDisplay, ToolKind};
use similar::{ChangeTag, TextDiff};
use uuid::Uuid;

use crate::checkpoint::{self, BatchReport, FileCheckpoint, ReadError};
use crate::tools::display_path;

/// 磁盘上的内容和本轮最后一次写入的不一样时，最多比较这么多字节来算「相差几行」；更大的只说不一样。
const COMPARE_LIMIT: usize = 4 * 1024 * 1024;
/// 一轮的提示词在列表里最多显示多少个字符。
const PROMPT_CHARS: usize = 80;

// ------------------------------------------------------------------------------------ 类型

/// 要审查哪一轮。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Turn {
    /// 最近一轮：最后一条用户亲手输入的消息起，到下一条之前（还没有下一条就是到现在）。
    Latest,
    /// 指定的一次运行（记在用户消息和这一轮的结束事件上）。旧版本写下的对话没有编号，用不了。
    Run(Uuid),
    /// 明确的事件序号范围，两端都算。
    Seq { from: u64, to: u64 },
}

/// 一轮的概况，给选择「审查哪一轮」的列表用。
#[derive(Clone, Debug)]
pub struct TurnInfo {
    pub first_seq: u64,
    pub last_seq: u64,
    pub run_id: Option<Uuid>,
    /// 这一轮的提示词（第一行，截短）。
    pub prompt: String,
    pub started_at: DateTime<Utc>,
    /// 主对话自己在这一轮里用 `edit` / `write` 改了几次文件（不含子任务）。
    pub edits: usize,
    /// 这一轮派出了几个子任务。
    pub subtasks: usize,
}

/// 一次修改为什么不能用来恢复。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    /// 这次修改没有保存恢复版本，原因见 [`RestoreForecast`]。
    NoPoint(RestoreForecast),
    /// 这次修改没有留下恢复版本的记录（旧版本写下的对话）。
    NoRecord,
    /// 恢复版本已被清理。
    Gone,
    /// 恢复版本读不出来或对不上。
    Damaged(String),
    /// 同一个文件前后两次修改之间被别的方式改过，版本接不上。
    Gap,
    /// 文件现在在工作区之外。
    Outside,
    /// 文件现在不存在了。
    Missing,
    /// 它现在不是普通文件。
    NotFile,
    /// 磁盘上的内容和本轮最后一次写入的不一样；括号里是相差的（增，删）行数，太大没细算就是 `None`。
    Changed(Option<(u32, u32)>),
    /// 读不了这个文件。
    Io(String),
    /// 编辑器里有没保存的修改。
    Draft,
}

impl Block {
    /// 给人看的原因。
    pub fn reason(&self) -> String {
        match self {
            Block::NoPoint(why) => why.label().to_owned(),
            Block::NoRecord => {
                ::djg_l10n::t!("这次修改没有留下恢复版本的记录（可能是旧版本写下的对话），无法恢复。").to_owned()
            }
            Block::Gone => ::djg_l10n::t!("这个恢复版本已经被清理了。").to_owned(),
            Block::Damaged(e) => ::djg_l10n::t!("恢复版本读不出来：{e}"; e: e),
            Block::Gap => {
                ::djg_l10n::t!("这个文件在本轮的两次修改之间被改过（不是这一轮的修改），前后版本接不上，不能整体恢复。")
                    .to_owned()
            }
            Block::Outside => ::djg_l10n::t!("文件已移出工作区，无法恢复。").to_owned(),
            Block::Missing => ::djg_l10n::t!("文件现在不存在了（被删除或移走了），没有可恢复的内容。").to_owned(),
            Block::NotFile => ::djg_l10n::t!("它现在不是普通文件（是目录或链接），不能恢复。").to_owned(),
            Block::Changed(Some((added, removed))) => ::djg_l10n::t!(
                "磁盘上的内容和本轮最后一次写入的不一样（相差 +{added} −{removed} 行），可能是你、别的程序或命令改过。为了不覆盖这些改动，不能恢复。";
                added: added, removed: removed
            ),
            Block::Changed(None) => ::djg_l10n::t!(
                "磁盘上的内容和本轮最后一次写入的不一样，可能是你、别的程序或命令改过。为了不覆盖这些改动，不能恢复。"
            )
            .to_owned(),
            Block::Io(e) => ::djg_l10n::t!("读不了这个文件：{e}"; e: e),
            Block::Draft => ::djg_l10n::t!("编辑器里这个文件有没保存的修改。先保存或放弃它们，再恢复。").to_owned(),
        }
    }

    /// 标签上的短说法。
    pub fn short(&self) -> &'static str {
        match self {
            Block::NoPoint(_) | Block::NoRecord | Block::Gone | Block::Damaged(_) => ::djg_l10n::t!("没有恢复版本"),
            Block::Gap => ::djg_l10n::t!("前后版本接不上"),
            Block::Outside => ::djg_l10n::t!("已移出工作区"),
            Block::Missing => ::djg_l10n::t!("文件已不存在"),
            Block::NotFile => ::djg_l10n::t!("不是普通文件"),
            Block::Changed(_) => ::djg_l10n::t!("之后被改过"),
            Block::Io(_) => ::djg_l10n::t!("读不了"),
            Block::Draft => ::djg_l10n::t!("编辑器里有草稿"),
        }
    }
}

/// 净差异里这个文件是怎么变的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// 本轮新建的。
    Created,
    /// 本轮改了内容。
    Modified,
    /// 改了又改回去，净结果和本轮开始前一样。
    Reverted,
    /// 缺恢复版本，只知道被改过，说不清是新建还是修改。
    Edited,
}

/// 一次 `edit` / `write`。
#[derive(Clone, Debug)]
pub struct Edit {
    /// 记录这次修改的会话：主对话，或者某个子任务。
    pub session_id: String,
    /// 子任务的标题；主对话自己改的是 `None`。
    pub subtask: Option<String>,
    pub seq: u64,
    pub at: DateTime<Utc>,
    /// 用的是哪个工具（`edit` / `write`）。
    pub tool: String,
    pub added: u32,
    pub removed: u32,
    /// 这次修改没能用作恢复的原因；有恢复版本就是 `None`。
    pub unprotected: Option<Block>,
}

/// 磁盘上这个文件现在的样子，和本轮的两端比。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disk {
    /// 缺恢复版本，没法比。
    Unchecked,
    /// 正好是本轮最后一次写入的版本。
    AtAfter,
    /// 已经是本轮开始前的样子（新建的文件已经不在了也算）。
    AtBefore,
    /// 和两端都不一样；括号里是和最后一次写入相差的（增，删）行数。
    Changed(Option<(u32, u32)>),
    Missing,
    NotFile,
    Outside,
    Unreadable(String),
}

/// 一个文件现在能不能恢复。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileState {
    /// 可以恢复到本轮开始前的样子。
    Restorable,
    /// 不用恢复：已经是本轮开始前的样子（改回去了、恢复过，或新建的文件已经不在了）。
    AlreadyBefore,
    Blocked(Block),
}

/// 恢复要写回的两端：整轮第一次修改前的版本（`None` 表示文件是本轮新建的），和最后一次修改后的版本。
#[derive(Clone, Debug)]
struct Plan {
    before: Option<String>,
    after: String,
}

#[derive(Clone, Debug)]
pub struct FileReview {
    pub path: PathBuf,
    /// 工作区里用相对路径，家目录下用 `~`。
    pub shown: String,
    pub change: Change,
    /// 按先后顺序的每一次修改。
    pub edits: Vec<Edit>,
    /// 净增删的行数（第一次修改前 → 最后一次修改后）；缺恢复版本时是各次修改的累加。
    pub added: u32,
    pub removed: u32,
    /// `patch` 是不是净差异；否则是逐次差异串在一起。
    pub net: bool,
    /// 统一格式的差异。
    pub patch: String,
    /// `patch` 里有被截短的部分（某次差异太长），解析时要容忍不完整的片段。
    pub truncated: bool,
    pub disk: Disk,
    /// 编辑器里有这个文件没保存的修改。
    pub draft: bool,
    plan: Result<Plan, Block>,
}

impl FileReview {
    pub fn state(&self) -> FileState {
        let plan = match &self.plan {
            Ok(plan) => plan,
            Err(block) => return FileState::Blocked(block.clone()),
        };
        // 净结果和开始前一样：不管磁盘上现在是什么，这一轮都没有需要恢复的东西
        if plan.before.as_deref() == Some(plan.after.as_str()) {
            return FileState::AlreadyBefore;
        }
        match &self.disk {
            Disk::AtBefore => FileState::AlreadyBefore,
            Disk::AtAfter if self.draft => FileState::Blocked(Block::Draft),
            Disk::AtAfter => FileState::Restorable,
            Disk::Changed(counts) => FileState::Blocked(Block::Changed(*counts)),
            Disk::Missing => FileState::Blocked(Block::Missing),
            Disk::NotFile => FileState::Blocked(Block::NotFile),
            Disk::Outside => FileState::Blocked(Block::Outside),
            Disk::Unreadable(e) => FileState::Blocked(Block::Io(e.clone())),
            // 有恢复版本的文件在组装时就核对过磁盘，这一支只会出现在没有恢复版本的文件上，前面已经返回了
            Disk::Unchecked => FileState::Blocked(Block::NoRecord),
        }
    }

    /// 本轮开始前的版本（给「和 Git 里的版本比」这类用途）；新建的文件、缺恢复版本的文件没有。
    pub fn before_text(&self) -> Option<&str> {
        self.plan.as_ref().ok()?.before.as_deref()
    }

    fn refresh(&mut self, roots: &[PathBuf], drafts: &HashSet<PathBuf>) {
        self.draft = drafts.contains(&self.path);
        self.disk = match &self.plan {
            Ok(plan) => disk_state(roots, &self.path, plan),
            Err(_) => Disk::Unchecked,
        };
    }
}

#[derive(Clone, Debug)]
pub struct Subtask {
    pub session_id: String,
    pub title: String,
    /// 它改过几个文件。
    pub files: usize,
}

#[derive(Clone, Debug)]
pub struct Review {
    pub session_id: String,
    pub workspace: PathBuf,
    pub roots: Vec<PathBuf>,
    pub turn: TurnInfo,
    /// 按路径排序。
    pub files: Vec<FileReview>,
    pub subtasks: Vec<Subtask>,
    /// 本轮（含子任务）运行过几条命令。命令对文件的改动没有记录。
    pub commands: usize,
    /// 没能读出来的部分（比如某个子任务的记录），审查结果里不含它们。
    pub warnings: Vec<String>,
}

impl Review {
    /// 重新核对磁盘上每个文件现在的样子。`drafts` 是编辑器里有没保存修改的文件。
    pub fn refresh(&mut self, drafts: &HashSet<PathBuf>) {
        for file in &mut self.files {
            file.refresh(&self.roots, drafts);
        }
    }

    /// 净增删的总行数。
    pub fn totals(&self) -> (u32, u32) {
        self.files.iter().fold((0, 0), |(added, removed), file| (added + file.added, removed + file.removed))
    }
}

// ------------------------------------------------------------------------------------ 读日志

struct Prompt {
    seq: u64,
    ts: DateTime<Utc>,
    run_id: Option<Uuid>,
    text: String,
}

/// 一次 `edit` / `write` 的结果事件里留下的东西。
#[derive(Clone)]
struct Mark {
    seq: u64,
    ts: DateTime<Utc>,
    tool: String,
    shown: String,
    diff: String,
    added: u32,
    removed: u32,
    checkpoint: Option<String>,
    unprotected: Option<RestoreForecast>,
}

struct Call {
    seq: u64,
    id: String,
    command: bool,
    agent: bool,
}

/// 扫一遍会话日志，只留审查要用的几类事件。
struct Scan {
    meta: SessionMeta,
    prompts: Vec<Prompt>,
    marks: Vec<Mark>,
    calls: Vec<Call>,
    last_seq: u64,
}

fn scan(harness: &Harness, id: &str) -> Result<Scan, String> {
    let (mut prompts, mut marks, mut calls, mut last_seq) = (Vec::new(), Vec::new(), Vec::new(), 0);
    let meta = harness
        .read_session(id, |event| {
            last_seq = event.seq;
            match &event.kind {
                EventKind::UserMessage { parts, injected: false, .. } => {
                    let text = parts
                        .iter()
                        .filter_map(|part| match part {
                            Part::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    prompts.push(Prompt { seq: event.seq, ts: event.ts, run_id: event.run_id, text });
                }
                EventKind::ToolCall { call_id, tool_kind, .. } => calls.push(Call {
                    seq: event.seq,
                    id: call_id.clone(),
                    command: *tool_kind == ToolKind::Execute,
                    agent: *tool_kind == ToolKind::Agent,
                }),
                EventKind::ToolResult {
                    name,
                    is_error: false,
                    display: Some(ToolDisplay::Diff { path, diff, added, removed, checkpoint, unprotected }),
                    ..
                } => marks.push(Mark {
                    seq: event.seq,
                    ts: event.ts,
                    tool: name.clone(),
                    shown: path.clone(),
                    diff: diff.clone(),
                    added: *added,
                    removed: *removed,
                    checkpoint: checkpoint.clone(),
                    unprotected: *unprotected,
                }),
                _ => {}
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Scan { meta, prompts, marks, calls, last_seq })
}

/// 一轮的范围：从这一轮的用户消息，到下一条用户消息之前。
struct Span {
    first: u64,
    last: u64,
    info: TurnInfo,
}

fn first_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let mut out: String = line.chars().take(PROMPT_CHARS).collect();
    if line.chars().count() > PROMPT_CHARS {
        out.push('…');
    }
    out
}

fn span_between(scan: &Scan, prompt: Option<&Prompt>, first: u64, last: u64) -> Span {
    let inside = |seq: u64| (first..=last).contains(&seq);
    Span {
        first,
        last,
        info: TurnInfo {
            first_seq: first,
            last_seq: last,
            run_id: prompt.and_then(|p| p.run_id),
            prompt: prompt.map(|p| first_line(&p.text)).unwrap_or_default(),
            started_at: prompt.map_or_else(Utc::now, |p| p.ts),
            edits: scan.marks.iter().filter(|m| inside(m.seq)).count(),
            subtasks: scan.calls.iter().filter(|c| c.agent && inside(c.seq)).count(),
        },
    }
}

fn span_of(scan: &Scan, index: usize) -> Span {
    let prompt = &scan.prompts[index];
    let last = scan.prompts.get(index + 1).map_or(scan.last_seq.max(prompt.seq), |next| next.seq - 1);
    span_between(scan, Some(prompt), prompt.seq, last)
}

fn select(scan: &Scan, turn: &Turn) -> Result<Span, String> {
    match turn {
        Turn::Latest => scan
            .prompts
            .len()
            .checked_sub(1)
            .map(|index| span_of(scan, index))
            .ok_or_else(|| ::djg_l10n::t!("这个对话里还没有任何一轮。").to_owned()),
        Turn::Run(id) => scan
            .prompts
            .iter()
            .position(|p| p.run_id == Some(*id))
            .map(|index| span_of(scan, index))
            .ok_or_else(|| ::djg_l10n::t!("找不到这一轮（编号 {id}）。旧版本写下的对话没有轮次编号。"; id: id)),
        Turn::Seq { from, to } => {
            if from > to {
                return Err(::djg_l10n::t!("事件序号的范围不对：{from} 在 {to} 之后。"; from: from, to: to));
            }
            let prompt = scan.prompts.iter().rev().find(|p| p.seq <= *from);
            Ok(span_between(scan, prompt, *from, *to))
        }
    }
}

/// 这个会话里的各轮，最近的在前。
pub fn turns(harness: &Harness, session_id: &str) -> Result<Vec<TurnInfo>, String> {
    let scan = scan(harness, session_id)?;
    Ok((0..scan.prompts.len()).rev().map(|index| span_of(&scan, index).info).collect())
}

// ------------------------------------------------------------------------------------ 组装

/// 一个会话在这一轮里的全部修改：主对话，或者某个子任务。
struct Source {
    session: String,
    subtask: Option<String>,
    marks: Vec<Mark>,
}

/// 一次修改，连同读出来的前后版本。
struct Loaded {
    session: String,
    subtask: Option<String>,
    mark: Mark,
    path: PathBuf,
    version: Result<FileCheckpoint, Block>,
}

/// 把各会话的修改按发生的先后合在一起：同一个会话里保持它自己的顺序（不信时钟），不同会话之间按时间。
fn merged(sources: Vec<Source>) -> Vec<(String, Option<String>, Mark)> {
    let mut queues: Vec<_> = sources
        .into_iter()
        .map(|s| {
            let (session, subtask) = (s.session, s.subtask);
            s.marks
                .into_iter()
                .map(move |m| (session.clone(), subtask.clone(), m))
                .collect::<std::collections::VecDeque<_>>()
        })
        .collect();
    let mut out = Vec::new();
    loop {
        let next = queues
            .iter()
            .enumerate()
            .filter_map(|(ix, q)| q.front().map(|(_, _, m)| (ix, m.ts)))
            .min_by_key(|(_, ts)| *ts)
            .map(|(ix, _)| ix);
        let Some(ix) = next else { break };
        out.extend(queues[ix].pop_front());
    }
    out
}

/// 工具结果里的路径是展示用的：工作区里的相对路径、`~/` 开头、或者绝对路径。
fn resolve(workspace: &Path, shown: &str) -> PathBuf {
    if let Some(rest) = shown.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    let path = Path::new(shown);
    if path.is_absolute() { path.to_owned() } else { workspace.join(path) }
}

fn load(harness: &Harness, workspace: &Path, session: String, subtask: Option<String>, mark: Mark) -> Loaded {
    let shown_path = || resolve(workspace, &mark.shown);
    let (path, version) = match (&mark.checkpoint, mark.unprotected) {
        (Some(id), _) => match checkpoint::read(&harness.artifact_dir(&session), id) {
            Ok(saved) => (saved.path.clone(), Ok(saved)),
            Err(ReadError::Gone) => (shown_path(), Err(Block::Gone)),
            Err(ReadError::Damaged(e)) => (shown_path(), Err(Block::Damaged(e))),
        },
        (None, Some(why)) => (shown_path(), Err(Block::NoPoint(why))),
        (None, None) => (shown_path(), Err(Block::NoRecord)),
    };
    Loaded { session, subtask, mark, path, version }
}

/// 同一个文件的各次修改能不能首尾相接：每一次的「改动前」必须正好是上一次的「改动后」。
fn chain(edits: &[Loaded]) -> Result<Plan, Block> {
    let mut saved = Vec::with_capacity(edits.len());
    for edit in edits {
        saved.push(edit.version.as_ref().map_err(Clone::clone)?);
    }
    if saved.windows(2).any(|pair| pair[1].before.as_deref() != Some(pair[0].after.as_str())) {
        return Err(Block::Gap);
    }
    match (saved.first(), saved.last()) {
        (Some(first), Some(last)) => Ok(Plan { before: first.before.clone(), after: last.after.clone() }),
        _ => Err(Block::NoRecord),
    }
}

/// 差异头里的路径不能带引号、制表符、换行：解析差异的一方会把它们当成转义或分隔。
/// 差异里的路径一律用 `/` 分隔（`git apply` 也只认这个）；Windows 上展示的路径是 `src\lib.rs`，要换过来。
fn header_name(shown: &str) -> String {
    shown
        .chars()
        .map(|c| match c {
            '"' | '\t' | '\n' | '\r' => '_',
            '\\' if cfg!(windows) => '/',
            c => c,
        })
        .collect()
}

/// `before` → `after` 的统一格式差异和增删行数。`before` 是 `None` 表示新建文件。
fn net_patch(shown: &str, before: Option<&str>, after: &str) -> (String, u32, u32) {
    let diff = TextDiff::from_lines(before.unwrap_or(""), after);
    let (mut added, mut removed) = (0, 0);
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    if added == 0 && removed == 0 {
        return (String::new(), 0, 0);
    }
    let name = header_name(shown);
    let old = if before.is_some() { format!("a/{name}") } else { "/dev/null".to_owned() };
    let patch = diff.unified_diff().context_radius(3).header(&old, &format!("b/{name}")).to_string();
    (patch, added, removed)
}

/// 工具结果里存的差异最多 400 行，超出的换成一行「还有 N 行未显示」：只留合法的差异行，其余当作被截短。
fn event_patch(diff: &str) -> (String, bool) {
    let mut out = String::new();
    for line in diff.split_inclusive('\n') {
        let valid = line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("@@ ")
            || line.starts_with(['+', '-', ' ', '\\'])
            || line == "\n";
        if !valid {
            return (out, true);
        }
        out.push_str(line);
    }
    (out, false)
}

fn file_review(workspace: &Path, roots: &[PathBuf], path: PathBuf, edits: Vec<Loaded>) -> FileReview {
    let shown = display_path(workspace, &path);
    let plan = chain(&edits);
    let records = edits
        .iter()
        .map(|e| Edit {
            session_id: e.session.clone(),
            subtask: e.subtask.clone(),
            seq: e.mark.seq,
            at: e.mark.ts,
            tool: e.mark.tool.clone(),
            added: e.mark.added,
            removed: e.mark.removed,
            unprotected: e.version.as_ref().err().cloned(),
        })
        .collect();
    let (change, net, patch, added, removed, truncated) = match &plan {
        Ok(plan) => {
            let (patch, added, removed) = net_patch(&shown, plan.before.as_deref(), &plan.after);
            let change = if plan.before.as_deref() == Some(plan.after.as_str()) {
                Change::Reverted
            } else if plan.before.is_none() {
                Change::Created
            } else {
                Change::Modified
            };
            (change, true, patch, added, removed, false)
        }
        Err(_) => {
            let (mut patch, mut truncated) = (String::new(), false);
            for edit in &edits {
                let (text, cut) = event_patch(&edit.mark.diff);
                patch.push_str(&text);
                if !text.ends_with('\n') && !text.is_empty() {
                    patch.push('\n');
                }
                truncated |= cut;
            }
            let added = edits.iter().map(|e| e.mark.added).sum();
            let removed = edits.iter().map(|e| e.mark.removed).sum();
            (Change::Edited, false, patch, added, removed, truncated)
        }
    };
    let mut review = FileReview {
        path,
        shown,
        change,
        edits: records,
        added,
        removed,
        net,
        patch,
        truncated,
        disk: Disk::Unchecked,
        draft: false,
        plan,
    };
    review.refresh(roots, &HashSet::new());
    review
}

/// 审查一个会话的某一轮。要读恢复版本、算差异，不是瞬间的事，界面上放在后台线程里调用。
pub fn build(harness: &Harness, session_id: &str, turn: &Turn) -> Result<Review, String> {
    let root = scan(harness, session_id)?;
    let span = select(&root, turn)?;
    let inside = |seq: u64| (span.first..=span.last).contains(&seq);
    let workspace = root.meta.workspace.clone();

    let mut commands = root.calls.iter().filter(|c| inside(c.seq) && c.command).count();
    let mut sources = vec![Source {
        session: root.meta.id.clone(),
        subtask: None,
        marks: root.marks.iter().filter(|m| inside(m.seq)).cloned().collect(),
    }];
    let (mut subtasks, mut warnings) = (Vec::new(), Vec::new());

    // 子任务：谁的哪一次工具调用开出来的，记在子会话的 `parent` 里。这一轮里调用的才算这一轮的；
    // 子任务自己再派出的孙辈，跟着它走。
    let mut family = harness.child_sessions(&root.meta.id);
    family.sort_by_key(|meta| meta.created_at);
    let mut seen = HashSet::from([root.meta.id.clone()]);
    let mut frontier = vec![(
        root.meta.id.clone(),
        root.calls.iter().filter(|c| inside(c.seq)).map(|c| c.id.clone()).collect::<HashSet<_>>(),
    )];
    while let Some((parent, calls)) = frontier.pop() {
        let spawned =
            |m: &&SessionMeta| m.parent.as_ref().is_some_and(|p| p.session_id == parent && calls.contains(&p.call_id));
        for child in family.iter().filter(spawned) {
            // 记录坏了、出现环的话，每个会话也只看一次
            if !seen.insert(child.id.clone()) {
                continue;
            }
            let title = match child.title.trim() {
                "" => ::djg_l10n::t!("子任务").to_owned(),
                title => title.to_owned(),
            };
            match scan(harness, &child.id) {
                Ok(scan) => {
                    commands += scan.calls.iter().filter(|c| c.command).count();
                    frontier.push((child.id.clone(), scan.calls.iter().map(|c| c.id.clone()).collect()));
                    subtasks.push(Subtask { session_id: child.id.clone(), title: title.clone(), files: 0 });
                    sources.push(Source { session: child.id.clone(), subtask: Some(title), marks: scan.marks });
                }
                Err(e) => warnings
                    .push(::djg_l10n::t!("子任务「{title}」的记录读不出来：{e}。它改过的文件没有列在这里。"; title: title, e: e)),
            }
        }
    }

    let mut by_path = BTreeMap::<PathBuf, Vec<Loaded>>::new();
    for (session, subtask, mark) in merged(sources) {
        let loaded = load(harness, &workspace, session, subtask, mark);
        by_path.entry(loaded.path.clone()).or_default().push(loaded);
    }
    for subtask in &mut subtasks {
        subtask.files = by_path.values().filter(|edits| edits.iter().any(|e| e.session == subtask.session_id)).count();
    }
    let mut roots = vec![workspace.clone()];
    roots.extend(harness.linked_roots(&root.meta));
    let files = by_path.into_iter().map(|(path, edits)| file_review(&workspace, &roots, path, edits)).collect();
    Ok(Review {
        session_id: root.meta.id.clone(),
        workspace,
        roots,
        turn: span.info,
        files,
        subtasks,
        commands,
        warnings,
    })
}

// ------------------------------------------------------------------------------------ 磁盘

/// 磁盘上现在的内容比起本轮的两端是什么样。
fn disk_state(roots: &[PathBuf], path: &Path, plan: &Plan) -> Disk {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return if plan.before.is_none() { Disk::AtBefore } else { Disk::Missing };
        }
        Err(e) => return Disk::Unreadable(e.to_string()),
    };
    if !meta.is_file() {
        return Disk::NotFile;
    }
    if !checkpoint::within_any(roots, path) {
        return Disk::Outside;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => return Disk::Unreadable(e.to_string()),
    };
    if bytes == plan.after.as_bytes() {
        return Disk::AtAfter;
    }
    if plan.before.as_deref().map(str::as_bytes) == Some(bytes.as_slice()) {
        return Disk::AtBefore;
    }
    // 都不是：能细算就算出和最后一次写入相差几行，帮人判断是改了一两行还是整个换掉了
    let counts = (bytes.len() <= COMPARE_LIMIT && plan.after.len() <= COMPARE_LIMIT).then(|| {
        let now = String::from_utf8_lossy(&bytes);
        let diff = TextDiff::from_lines(plan.after.as_str(), now.as_ref());
        diff.iter_all_changes().fold((0u32, 0u32), |(added, removed), change| match change.tag() {
            ChangeTag::Insert => (added + 1, removed),
            ChangeTag::Delete => (added, removed + 1),
            ChangeTag::Equal => (added, removed),
        })
    });
    Disk::Changed(counts)
}

// ------------------------------------------------------------------------------------ 恢复

/// 把选中的文件整批恢复到本轮开始前的样子。
///
/// 先重新核对每个文件（磁盘、编辑器草稿都按此刻的样子算），只要有一个不能恢复就一个都不写；
/// 全部通过再逐个写回，写的时候每个文件还会各自再核对一次。返回的 `Err` 是根本没开始的原因（对话正忙、没选文件……）。
pub fn restore(
    harness: &Harness,
    review: &Review,
    paths: &[PathBuf],
    drafts: &HashSet<PathBuf>,
    progress: impl FnMut(usize, usize, &Path),
) -> Result<BatchReport, String> {
    if paths.is_empty() {
        return Err(::djg_l10n::t!("没有选中要恢复的文件。").to_owned());
    }
    if harness.agent_status(&review.session_id).is_busy() {
        return Err(::djg_l10n::t!("请等待当前任务结束。").to_owned());
    }
    let session = harness.session(&review.session_id).map_err(|e| e.to_string())?;
    // 整批恢复期间持有会话写锁，防止新回合并发启动与批量恢复同时改写工作区文件。
    let _writer = session.claim_writer().map_err(|e| e.to_string())?;
    if harness.agent_status(&review.session_id).is_busy() {
        return Err(::djg_l10n::t!("请等待当前任务结束。").to_owned());
    }
    let mut files = Vec::new();
    for path in paths {
        let Some(found) = review.files.iter().find(|f| &f.path == path) else {
            return Err(::djg_l10n::t!("{file} 不在这一轮的审查结果里。"; file: path.display()));
        };
        let mut file = found.clone();
        file.refresh(&review.roots, drafts);
        match file.state() {
            FileState::Restorable => {
                if let Ok(plan) = &file.plan {
                    files.push(FileCheckpoint {
                        path: file.path.clone(),
                        before: plan.before.clone(),
                        after: plan.after.clone(),
                    });
                }
            }
            // 趁这会儿已经被人恢复过了：不用再动
            FileState::AlreadyBefore => {}
            FileState::Blocked(block) => {
                return Ok(BatchReport { refused: Some((file.path.clone(), block.reason())), ..Default::default() });
            }
        }
    }
    Ok(checkpoint::restore_batch_in(&session, &review.roots, &files, progress))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use djg_core::{
        ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, PermissionMode, ProviderConfig, ProviderDirectory,
        Role, RuntimeSettings, SendMode, Session, StreamChunk, Tool, ToolContext, ToolOutput,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::tools::fs::{EditTool, ReadTool, WriteTool};

    /// 一个临时工作区加一个对话。工具是真的 `write` / `edit`，调用和结果像引擎那样记进会话日志，
    /// 所以审查读到的事件、恢复版本和线上一模一样。
    struct Lab {
        harness: Harness,
        session: Arc<Session>,
        workspace: PathBuf,
        base: PathBuf,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            for id in std::iter::once(self.session.id.clone())
                .chain(self.harness.child_sessions(&self.session.id).into_iter().map(|m| m.id))
            {
                std::fs::remove_dir_all(self.harness.artifact_dir(&id)).ok();
            }
            std::fs::remove_dir_all(&self.base).ok();
        }
    }

    impl Lab {
        fn new() -> Self {
            let base = std::env::temp_dir().join(djg_core::new_id());
            let workspace = base.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let harness = Harness::builder(tokio::runtime::Handle::current()).build();
            let session = harness.new_session(workspace.clone()).unwrap();
            Self { harness, session, workspace, base }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.workspace.join(rel)
        }

        fn put(&self, rel: &str, text: &str) {
            let path = self.path(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.path(rel)).unwrap()
        }

        /// 用户发了一条消息，开始新的一轮。
        fn say(&self, text: &str) {
            self.session.append(EventKind::UserMessage {
                parts: vec![Part::text(text)],
                injected: false,
                queued_id: None,
                model: None,
            });
        }

        async fn call(
            &self,
            session: &Arc<Session>,
            tool: &dyn Tool,
            name: &str,
            kind: ToolKind,
            args: Value,
        ) -> ToolOutput {
            let call_id = djg_core::new_id();
            session.append(EventKind::ToolCall {
                call_id: call_id.clone(),
                name: name.into(),
                arguments: args.clone(),
                tool_kind: kind,
                summary: String::new(),
            });
            let cx = ToolContext {
                harness: self.harness.clone(),
                session: session.clone(),
                workspace: self.workspace.clone(),
                call_id: call_id.clone(),
                depth: 0,
                root_run_id: None,
                cancel: Default::default(),
                observer: Arc::default(),
            };
            // 改已有的文件之前，工具要求这个文件读过：照实记下磁盘上现在的内容
            if let Some(raw) = args["path"].as_str() {
                let path = cx.resolve_path(raw);
                if let Ok(bytes) = std::fs::read(&path) {
                    cx.observer.record_content(&path, &bytes);
                }
            }
            let out = tool.execute(args, cx).await;
            session.append(EventKind::ToolResult {
                call_id,
                name: name.into(),
                content: out.text.clone(),
                is_error: out.is_error,
                status: None,
                display: out.display.clone(),
                duration_ms: 0,
                images: Vec::new(),
            });
            out
        }

        async fn write_in(&self, session: &Arc<Session>, rel: &str, content: &str) {
            let out =
                self.call(session, &WriteTool, "write", ToolKind::Edit, json!({"path": rel, "content": content})).await;
            assert!(!out.is_error, "{}", out.text);
        }

        async fn edit_in(&self, session: &Arc<Session>, rel: &str, old: &str, new: &str) {
            let args = json!({"path": rel, "old_string": old, "new_string": new});
            let out = self.call(session, &EditTool, "edit", ToolKind::Edit, args).await;
            assert!(!out.is_error, "{}", out.text);
        }

        async fn write(&self, rel: &str, content: &str) {
            self.write_in(&self.session.clone(), rel, content).await;
        }

        async fn edit(&self, rel: &str, old: &str, new: &str) {
            self.edit_in(&self.session.clone(), rel, old, new).await;
        }

        /// 主对话里跑了一条命令。
        fn command(&self, session: &Arc<Session>) {
            session.append(EventKind::ToolCall {
                call_id: djg_core::new_id(),
                name: "bash".into(),
                arguments: json!({"command": "make"}),
                tool_kind: ToolKind::Execute,
                summary: String::new(),
            });
        }

        /// 主对话派出一个子任务：记下这次调用，开出子会话。
        fn spawn(&self, parent: &Arc<Session>, title: &str) -> Arc<Session> {
            let call_id = djg_core::new_id();
            parent.append(EventKind::ToolCall {
                call_id: call_id.clone(),
                name: "subagent".into(),
                arguments: json!({"description": title}),
                tool_kind: ToolKind::Agent,
                summary: title.into(),
            });
            self.harness
                .create_child_session(&parent.meta(), &call_id, title.into(), "general", PermissionMode::default())
                .unwrap()
        }

        fn build(&self, turn: &Turn) -> Review {
            build(&self.harness, &self.session.id, turn).unwrap()
        }

        fn file<'a>(&self, review: &'a Review, rel: &str) -> &'a FileReview {
            let path = self.path(rel);
            review.files.iter().find(|f| f.path == path).unwrap_or_else(|| panic!("{rel} is not in the review"))
        }

        fn restore(&self, review: &Review, rels: &[&str], drafts: &HashSet<PathBuf>) -> Result<BatchReport, String> {
            let paths: Vec<PathBuf> = rels.iter().map(|rel| self.path(rel)).collect();
            restore(&self.harness, review, &paths, drafts, |_, _, _| {})
        }
    }

    fn nothing() -> HashSet<PathBuf> {
        HashSet::new()
    }

    #[tokio::test]
    async fn 同一个文件改了几次就串成首尾相接的净差异() {
        let lab = Lab::new();
        lab.put("src/lib.rs", "fn a() {}\nfn b() {}\n");
        lab.say("整理一下");
        lab.edit("src/lib.rs", "fn a() {}", "fn a() { 1 }").await;
        lab.write("notes.md", "# 记录\n").await;
        lab.edit("src/lib.rs", "fn b() {}", "fn b() { 2 }").await;
        lab.edit("notes.md", "# 记录", "# 记录\n第二行").await;
        let before = lab.read("src/lib.rs");

        let review = lab.build(&Turn::Latest);
        // 审查本身只读，不碰任何文件
        assert_eq!(lab.read("src/lib.rs"), before);
        assert_eq!(review.files.len(), 2);
        assert_eq!(review.turn.prompt, "整理一下");
        assert_eq!(review.turn.edits, 4);

        let lib = lab.file(&review, "src/lib.rs");
        assert_eq!(lib.change, Change::Modified);
        assert_eq!(lib.edits.len(), 2);
        assert!(lib.net, "two edits that follow each other chain into a net diff");
        assert_eq!((lib.added, lib.removed), (2, 2));
        assert!(lib.patch.starts_with("--- a/src/lib.rs\n+++ b/src/lib.rs\n"), "{}", lib.patch);
        assert!(lib.patch.contains("-fn a() {}\n") && lib.patch.contains("+fn b() { 2 }\n"));
        assert_eq!(lib.state(), FileState::Restorable);
        assert_eq!(lib.before_text(), Some("fn a() {}\nfn b() {}\n"));

        let notes = lab.file(&review, "notes.md");
        assert_eq!(notes.change, Change::Created);
        assert!(notes.patch.starts_with("--- /dev/null\n+++ b/notes.md\n"), "{}", notes.patch);
        assert_eq!((notes.added, notes.removed), (2, 0));
        assert_eq!(notes.before_text(), None);
        assert_eq!(review.totals(), (4, 2));
        assert_eq!(review.commands, 0);
    }

    #[tokio::test]
    async fn 整批恢复把改过的和新建的文件都带回本轮开始前() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.put("b.txt", "b0\n");
        lab.say("改三个文件");
        lab.edit("a.txt", "a0", "a1").await;
        lab.write("b.txt", "b1\n").await;
        lab.write("new/c.txt", "c1\n").await;

        let review = lab.build(&Turn::Latest);
        assert!(review.files.iter().all(|f| f.state() == FileState::Restorable));
        let mut seen = Vec::new();
        let paths: Vec<PathBuf> = review.files.iter().map(|f| f.path.clone()).collect();
        let report = restore(&lab.harness, &review, &paths, &nothing(), |done, total, path| {
            seen.push((done, total, path.to_owned()))
        })
        .unwrap();
        assert!(report.is_ok(), "{:?}", report.error(&lab.workspace));
        assert_eq!(report.restored.len(), 3);
        assert_eq!(seen.iter().map(|(done, total, _)| (*done, *total)).collect::<Vec<_>>(), [(0, 3), (1, 3), (2, 3)]);
        assert_eq!((lab.read("a.txt"), lab.read("b.txt")), ("a0\n".into(), "b0\n".into()));
        assert!(!lab.path("new/c.txt").exists(), "a file created in this turn is moved out of the workspace");

        // 再审查一遍：每个文件都已经是本轮开始前的样子，也就没有什么可恢复的了
        let again = lab.build(&Turn::Latest);
        assert!(
            again.files.iter().all(|f| f.state() == FileState::AlreadyBefore),
            "{:?}",
            again.files.iter().map(|f| f.state()).collect::<Vec<_>>()
        );
        let report = restore(&lab.harness, &again, &paths, &nothing(), |_, _, _| {}).unwrap();
        assert!(report.restored.is_empty() && report.is_ok());
    }

    #[tokio::test]
    async fn 两次修改之间被人改过就接不上_只给逐次差异也不能恢复() {
        let lab = Lab::new();
        lab.say("先写一版");
        lab.write("f.txt", "one\n").await;
        // 你在 Agent 两次修改之间自己改了这个文件
        lab.put("f.txt", "two\n");
        lab.edit("f.txt", "two", "three").await;

        let review = lab.build(&Turn::Latest);
        let file = lab.file(&review, "f.txt");
        assert!(!file.net, "versions that do not meet cannot be chained");
        assert_eq!(file.change, Change::Edited);
        assert_eq!(file.state(), FileState::Blocked(Block::Gap));
        assert_eq!(file.edits.len(), 2);
        // 逐次差异：两次修改各一段，加起来是各次增删之和
        assert_eq!((file.added, file.removed), (2, 1));
        assert_eq!(file.patch.matches("--- ").count(), 2, "{}", file.patch);
        assert!(file.patch.contains("+one\n") && file.patch.contains("-two\n") && file.patch.contains("+three\n"));

        let report = lab.restore(&review, &["f.txt"], &nothing()).unwrap();
        assert_eq!(report.refused.as_ref().map(|(path, _)| path.clone()), Some(lab.path("f.txt")));
        assert_eq!(lab.read("f.txt"), "three\n", "nothing was written");
    }

    #[tokio::test]
    async fn 本轮之后又被改过的文件不能恢复_整批一个都不写() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.put("b.txt", "b0\n");
        lab.say("改两个文件");
        lab.edit("a.txt", "a0", "a1").await;
        lab.edit("b.txt", "b0", "b1").await;
        // 轮结束后，你又改了 b.txt（多出一行）
        lab.put("b.txt", "b1\nmine\n");

        let review = lab.build(&Turn::Latest);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::Restorable);
        assert_eq!(lab.file(&review, "b.txt").state(), FileState::Blocked(Block::Changed(Some((1, 0)))));
        assert_eq!(lab.file(&review, "b.txt").disk, Disk::Changed(Some((1, 0))));

        // 两个一起选：b.txt 过不了预检，所以 a.txt 也不动
        let report = lab.restore(&review, &["a.txt", "b.txt"], &nothing()).unwrap();
        let (path, why) = report.refused.clone().expect("refused");
        assert_eq!(path, lab.path("b.txt"));
        assert!(why.contains("+1"), "{why}");
        assert!(report.restored.is_empty());
        assert_eq!((lab.read("a.txt"), lab.read("b.txt")), ("a1\n".into(), "b1\nmine\n".into()));
        // 只选能恢复的那个就可以
        let report = lab.restore(&review, &["a.txt"], &nothing()).unwrap();
        assert!(report.is_ok());
        assert_eq!(lab.read("a.txt"), "a0\n");
        assert_eq!(lab.read("b.txt"), "b1\nmine\n");
    }

    #[tokio::test]
    async fn 审查之后文件又变了_恢复时按此刻的磁盘重新判断() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.say("改一下");
        lab.edit("a.txt", "a0", "a1").await;
        let review = lab.build(&Turn::Latest);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::Restorable);

        // 审查结果还是「可以恢复」，但这时你又改了文件：恢复前重新核对，拒绝，文件不动
        lab.put("a.txt", "a1\nlater\n");
        let report = lab.restore(&review, &["a.txt"], &nothing()).unwrap();
        assert_eq!(report.refused.as_ref().map(|(_, why)| why.clone()), Some(Block::Changed(Some((1, 0))).reason()));
        assert_eq!(lab.read("a.txt"), "a1\nlater\n");

        // 你自己把它改回了本轮开始前的样子：没什么可恢复的，也不会写任何东西
        lab.put("a.txt", "a0\n");
        let report = lab.restore(&review, &["a.txt"], &nothing()).unwrap();
        assert!(report.is_ok() && report.restored.is_empty());
        assert_eq!(lab.read("a.txt"), "a0\n");
        let mut review = review;
        review.refresh(&nothing());
        assert_eq!(lab.file(&review, "a.txt").disk, Disk::AtBefore);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::AlreadyBefore);
        assert!(lab.restore(&review, &[], &nothing()).is_err(), "nothing selected is not a restore");
        assert!(restore(&lab.harness, &review, &[lab.path("never-edited.txt")], &nothing(), |_, _, _| {}).is_err());
    }

    #[tokio::test]
    async fn 编辑器里有未保存的草稿时不能恢复() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.say("改一下");
        lab.edit("a.txt", "a0", "a1").await;
        let mut review = lab.build(&Turn::Latest);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::Restorable);

        let drafts = HashSet::from([lab.path("a.txt")]);
        review.refresh(&drafts);
        assert!(lab.file(&review, "a.txt").draft);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::Blocked(Block::Draft));
        // 即使审查结果是旧的，恢复时也按此刻的草稿重新判断
        let report = lab.restore(&review, &["a.txt"], &drafts).unwrap();
        assert_eq!(report.refused.as_ref().map(|(_, why)| why.clone()), Some(Block::Draft.reason()));
        assert_eq!(lab.read("a.txt"), "a1\n");
        // 草稿处理掉以后可以恢复
        review.refresh(&nothing());
        assert!(lab.restore(&review, &["a.txt"], &nothing()).unwrap().is_ok());
        assert_eq!(lab.read("a.txt"), "a0\n");
    }

    #[tokio::test]
    async fn 改回原样的文件不用恢复() {
        let lab = Lab::new();
        lab.put("a.txt", "same\n");
        lab.say("试试再改回来");
        lab.edit("a.txt", "same", "other").await;
        lab.edit("a.txt", "other", "same").await;
        let review = lab.build(&Turn::Latest);
        let file = lab.file(&review, "a.txt");
        assert_eq!(file.change, Change::Reverted);
        assert!(file.net && file.patch.is_empty());
        assert_eq!((file.added, file.removed), (0, 0));
        assert_eq!(file.edits.len(), 2);
        assert_eq!(file.state(), FileState::AlreadyBefore);
    }

    #[tokio::test]
    async fn 没有恢复版本的修改只给逐次差异_说清为什么不能恢复() {
        let lab = Lab::new();
        let outside = lab.base.join("elsewhere.txt");
        lab.say("写到工作区外面");
        let out = lab
            .call(
                &lab.session.clone(),
                &WriteTool,
                "write",
                ToolKind::Edit,
                json!({"path": outside, "content": "hi\n"}),
            )
            .await;
        assert!(!out.is_error);
        lab.write("inside.txt", "ok\n").await;

        let review = lab.build(&Turn::Latest);
        assert_eq!(review.files.len(), 2);
        let elsewhere = review.files.iter().find(|f| f.path == outside).unwrap();
        assert_eq!(elsewhere.change, Change::Edited);
        assert!(!elsewhere.net && elsewhere.patch.contains("+hi\n"));
        assert_eq!(elsewhere.state(), FileState::Blocked(Block::NoPoint(RestoreForecast::Outside)));
        assert_eq!(elsewhere.edits[0].unprotected, Some(Block::NoPoint(RestoreForecast::Outside)));
        assert_eq!(elsewhere.disk, Disk::Unchecked);
        // 别的文件不受影响
        assert_eq!(lab.file(&review, "inside.txt").state(), FileState::Restorable);
        // 不能恢复的文件选进来，整批不动
        let report =
            restore(&lab.harness, &review, &[outside.clone(), lab.path("inside.txt")], &nothing(), |_, _, _| {})
                .unwrap();
        assert!(report.refused.is_some());
        assert!(lab.path("inside.txt").exists());
    }

    #[tokio::test]
    async fn 旧版本写下的修改没有恢复版本的记录_如实说没有记录() {
        let lab = Lab::new();
        lab.say("旧对话");
        lab.session.append(EventKind::ToolResult {
            call_id: "old".into(),
            name: "edit".into(),
            content: String::new(),
            is_error: false,
            status: None,
            display: Some(ToolDisplay::Diff {
                path: "old.txt".into(),
                diff: "--- a/old.txt\n+++ b/old.txt\n@@ -1 +1 @@\n-a\n+b\n".into(),
                added: 1,
                removed: 1,
                checkpoint: None,
                unprotected: None,
            }),
            duration_ms: 0,
            images: Vec::new(),
        });
        let review = lab.build(&Turn::Latest);
        let file = lab.file(&review, "old.txt");
        assert_eq!(file.state(), FileState::Blocked(Block::NoRecord));
        assert_eq!(file.patch, "--- a/old.txt\n+++ b/old.txt\n@@ -1 +1 @@\n-a\n+b\n");
        assert!(!file.truncated);
    }

    #[tokio::test]
    async fn 恢复版本被清理后说清是被清理了_并留下逐次差异() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.say("改一下");
        lab.edit("a.txt", "a0", "a1").await;
        checkpoint::prune(&lab.harness.artifact_dir(&lab.session.id), None).unwrap();
        let review = lab.build(&Turn::Latest);
        let file = lab.file(&review, "a.txt");
        assert_eq!(file.state(), FileState::Blocked(Block::Gone));
        assert_eq!(file.path, lab.path("a.txt"), "the path still comes from the tool result");
        assert!(file.patch.contains("-a0\n") && file.patch.contains("+a1\n"));
    }

    #[tokio::test]
    async fn 过长而被截短的差异标明被截短_且只留合法的差异行() {
        let (patch, cut) = event_patch(
            "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-a\n+b\n c\n\\ No newline at end of file\n… 还有 12 行未显示",
        );
        assert!(cut);
        assert_eq!(patch, "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n-a\n+b\n c\n\\ No newline at end of file\n");
        assert_eq!(
            event_patch("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n"),
            ("--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n".to_owned(), false)
        );
        // 差异头里的路径不带引号、制表符和换行
        assert_eq!(header_name("a \"b\"\tc.txt"), "a _b__c.txt");
        let (patch, added, removed) = net_patch("we ird\"name.txt", Some("x\n"), "y\n");
        assert_eq!((added, removed), (1, 1));
        assert!(patch.starts_with("--- a/we ird_name.txt\n+++ b/we ird_name.txt\n"), "{patch}");
        assert_eq!(net_patch("e.txt", None, ""), (String::new(), 0, 0), "an empty new file has no lines to show");
        assert_eq!(net_patch("e.txt", Some("same"), "same"), (String::new(), 0, 0));
    }

    #[tokio::test]
    async fn 子任务改的文件算进这一轮_并标出是哪个子任务() {
        let lab = Lab::new();
        lab.put("shared.txt", "s0\n");
        // 上一轮派出的子任务，改的文件不算这一轮的
        lab.say("上一轮");
        let earlier = lab.spawn(&lab.session.clone(), "上一轮的子任务");
        lab.write_in(&earlier, "earlier.txt", "e\n").await;

        lab.say("这一轮");
        lab.write("main.txt", "m\n").await;
        let child = lab.spawn(&lab.session.clone(), "查并修一处");
        lab.edit_in(&child, "shared.txt", "s0", "s1").await;
        lab.command(&child);
        // 子任务又派出的孙任务，跟着走
        let grandchild = lab.spawn(&child, "孙任务");
        lab.write_in(&grandchild, "deep.txt", "d\n").await;
        lab.command(&lab.session.clone());

        let review = lab.build(&Turn::Latest);
        let names: Vec<_> = review.files.iter().map(|f| f.shown.as_str()).collect();
        assert_eq!(names, ["deep.txt", "main.txt", "shared.txt"], "the earlier turn's sub-task is left out");
        assert_eq!(
            review.subtasks.iter().map(|s| (s.title.as_str(), s.files)).collect::<Vec<_>>(),
            [("查并修一处", 1), ("孙任务", 1)]
        );
        assert_eq!(lab.file(&review, "shared.txt").edits[0].subtask.as_deref(), Some("查并修一处"));
        assert_eq!(lab.file(&review, "main.txt").edits[0].subtask, None);
        assert_eq!(lab.file(&review, "deep.txt").edits[0].subtask.as_deref(), Some("孙任务"));
        assert_eq!(review.commands, 2, "commands of the main session and of the sub-task are counted, not interpreted");
        assert_eq!(review.turn.subtasks, 1);
        assert!(review.files.iter().all(|f| f.state() == FileState::Restorable));

        // 子任务的恢复版本放在它自己的附件目录里，整批恢复照样能用
        let paths: Vec<PathBuf> = review.files.iter().map(|f| f.path.clone()).collect();
        let report = restore(&lab.harness, &review, &paths, &nothing(), |_, _, _| {}).unwrap();
        assert!(report.is_ok(), "{:?}", report.error(&lab.workspace));
        assert_eq!(lab.read("shared.txt"), "s0\n");
        assert!(!lab.path("main.txt").exists() && !lab.path("deep.txt").exists());
        assert!(lab.path("earlier.txt").exists(), "the earlier turn is untouched");

        // 上一轮单独审查：只有它自己的子任务
        let first = lab.build(&Turn::Seq {
            from: 1,
            to: lab
                .session
                .events()
                .iter()
                .find(|e| matches!(&e.kind, EventKind::UserMessage { parts, .. } if parts == &[Part::text("这一轮")]))
                .unwrap()
                .seq
                - 1,
        });
        assert_eq!(first.files.iter().map(|f| f.shown.as_str()).collect::<Vec<_>>(), ["earlier.txt"]);
    }

    #[tokio::test]
    async fn 子任务的记录读不出来时在审查里留下提示_其余部分照常给出() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let open = || {
            let store = crate::store_jsonl::JsonlStore::new(base.join("sessions")).unwrap();
            Harness::builder(tokio::runtime::Handle::current()).store(Arc::new(store)).build()
        };
        let first = open();
        let parent = first.new_session(workspace.clone()).unwrap();
        parent.append(EventKind::UserMessage {
            parts: vec![Part::text("派一个子任务")],
            injected: false,
            queued_id: None,
            model: None,
        });
        let call_id = djg_core::new_id();
        parent.append(EventKind::ToolCall {
            call_id: call_id.clone(),
            name: "subagent".into(),
            arguments: json!({}),
            tool_kind: ToolKind::Agent,
            summary: String::new(),
        });
        let child = first
            .create_child_session(
                &parent.meta(),
                &call_id,
                "会读坏的子任务".into(),
                "general",
                PermissionMode::default(),
            )
            .unwrap();
        let (parent_id, child_id) = (parent.id.clone(), child.id.clone());
        drop((parent, child, first));

        // 重新打开：子会话不在内存里。先让列表读进缓存，再把它的元数据写坏，就像磁盘上的文件出了问题
        let second = open();
        second.list_sessions();
        std::fs::write(base.join("sessions").join(format!("{child_id}.meta.json")), "{broken").unwrap();
        let review = build(&second, &parent_id, &Turn::Latest).unwrap();
        assert!(review.files.is_empty() && review.subtasks.is_empty());
        assert_eq!(review.warnings.len(), 1, "{:?}", review.warnings);
        assert!(
            review.warnings[0].contains("会读坏的子任务") || review.warnings[0].contains("unreadable"),
            "{}",
            review.warnings[0]
        );
        std::fs::remove_dir_all(base).ok();
    }

    #[tokio::test]
    async fn 按序号范围选轮次_并列出每一轮的概况() {
        let lab = Lab::new();
        lab.say("第一轮：改 a");
        lab.write("a.txt", "a\n").await;
        let first_end = lab.session.events().last().unwrap().seq;
        lab.say(&format!("第二轮：改 b 和 c，{}", "很长".repeat(60)));
        lab.write("b.txt", "b\n").await;
        lab.write("c.txt", "c\n").await;
        lab.say("第三轮：只聊天");

        let turns = turns(&lab.harness, &lab.session.id).unwrap();
        assert_eq!(turns.iter().map(|t| t.edits).collect::<Vec<_>>(), [0, 2, 1], "newest first");
        assert_eq!(turns[2].prompt, "第一轮：改 a");
        assert!(turns[1].prompt.ends_with('…') && turns[1].prompt.chars().count() == PROMPT_CHARS + 1);
        assert_eq!(turns[2].last_seq, first_end, "a turn ends right before the next user message");
        assert_eq!(turns[0].last_seq, lab.session.events().last().unwrap().seq);

        // 最近一轮没改文件
        assert!(lab.build(&Turn::Latest).files.is_empty());
        // 明确的序号范围
        let first = lab.build(&Turn::Seq { from: turns[2].first_seq, to: turns[2].last_seq });
        assert_eq!(first.files.iter().map(|f| f.shown.as_str()).collect::<Vec<_>>(), ["a.txt"]);
        assert_eq!(first.turn.prompt, "第一轮：改 a");
        let second = lab.build(&Turn::Seq { from: turns[1].first_seq, to: turns[1].last_seq });
        assert_eq!(second.files.iter().map(|f| f.shown.as_str()).collect::<Vec<_>>(), ["b.txt", "c.txt"]);
        // 范围可以跨轮
        let both = lab.build(&Turn::Seq { from: turns[2].first_seq, to: turns[1].last_seq });
        assert_eq!(both.files.len(), 3);
        // 反着写的范围、不存在的运行编号，都说清楚
        assert!(build(&lab.harness, &lab.session.id, &Turn::Seq { from: 9, to: 3 }).is_err());
        let missing = build(&lab.harness, &lab.session.id, &Turn::Run(Uuid::new_v4())).unwrap_err();
        assert!(missing.contains("轮次编号") || missing.contains("round"), "{missing}");
        // 旧会话：用户消息上没有运行编号，只能按「最近一轮」或序号范围来
        assert!(turns.iter().all(|t| t.run_id.is_none()));
        let empty = Lab::new();
        assert!(build(&empty.harness, &empty.session.id, &Turn::Latest).is_err());
    }

    #[tokio::test]
    async fn 同一个会话里的先后顺序不看时钟_不同会话之间按时间排() {
        let mark = |seq: u64, minute: i64, shown: &str| Mark {
            seq,
            ts: DateTime::from_timestamp(1_700_000_000 + minute * 60, 0).unwrap(),
            tool: "edit".into(),
            shown: shown.into(),
            diff: String::new(),
            added: 0,
            removed: 0,
            checkpoint: None,
            unprotected: None,
        };
        let source = |session: &str, marks: Vec<Mark>| Source { session: session.into(), subtask: None, marks };
        // 主对话的时钟中途倒退过（第三条比第二条早）：它自己的顺序不能被打乱
        let order = merged(vec![
            source("main", vec![mark(1, 1, "m1"), mark(2, 5, "m2"), mark(3, 2, "m3")]),
            source("child", vec![mark(1, 3, "c1"), mark(2, 4, "c2")]),
        ])
        .into_iter()
        .map(|(_, _, m)| m.shown)
        .collect::<Vec<_>>();
        assert_eq!(order, ["m1", "c1", "c2", "m2", "m3"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 恢复中途失败时列清已恢复_失败和没处理的文件() {
        use std::os::unix::fs::PermissionsExt;
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.put("b-locked/x.txt", "x0\n");
        lab.put("c.txt", "c0\n");
        lab.say("改三个文件");
        lab.edit("a.txt", "a0", "a1").await;
        lab.edit("b-locked/x.txt", "x0", "x1").await;
        lab.edit("c.txt", "c0", "c1").await;
        let review = lab.build(&Turn::Latest);
        let locked = lab.path("b-locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(locked.join("probe"), "x").is_ok() {
            // 以管理员身份跑测试时目录权限拦不住，这个场景构造不出来
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let report = lab.restore(&review, &["a.txt", "b-locked/x.txt", "c.txt"], &nothing()).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(report.refused.is_none(), "reading is fine, so the pre-check passes");
        assert_eq!(report.restored, [lab.path("a.txt")]);
        assert_eq!(report.failed.as_ref().map(|(path, _)| path.clone()), Some(lab.path("b-locked/x.txt")));
        assert_eq!(report.waiting, [lab.path("c.txt")]);
        let message = report.error(&lab.workspace).unwrap();
        assert!(
            message.contains("b-locked/x.txt") && message.contains("a.txt") && message.contains("c.txt"),
            "{message}"
        );
        assert!(!message.contains("回滚") && !message.to_lowercase().contains("rolled back"));
        assert_eq!(
            (lab.read("a.txt"), lab.read("b-locked/x.txt"), lab.read("c.txt")),
            ("a0\n".into(), "x1\n".into(), "c1\n".into())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 文件被换成链接或目录被重定向到工作区之外就不能恢复() {
        let lab = Lab::new();
        lab.put("a.txt", "a0\n");
        lab.put("dir/b.txt", "b0\n");
        lab.say("改两个文件");
        lab.edit("a.txt", "a0", "a1").await;
        lab.edit("dir/b.txt", "b0", "b1").await;
        // a.txt 被换成指向别处的链接；dir 被换成指向工作区之外的链接，那边恰好有一模一样内容的文件
        let outside = lab.base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("b.txt"), "b1\n").unwrap();
        std::fs::write(lab.base.join("target.txt"), "a1\n").unwrap();
        std::fs::remove_file(lab.path("a.txt")).unwrap();
        std::os::unix::fs::symlink(lab.base.join("target.txt"), lab.path("a.txt")).unwrap();
        std::fs::remove_dir_all(lab.path("dir")).unwrap();
        std::os::unix::fs::symlink(&outside, lab.path("dir")).unwrap();

        let review = lab.build(&Turn::Latest);
        assert_eq!(lab.file(&review, "a.txt").state(), FileState::Blocked(Block::NotFile));
        assert_eq!(lab.file(&review, "dir/b.txt").state(), FileState::Blocked(Block::Outside));
        let report = lab.restore(&review, &["a.txt", "dir/b.txt"], &nothing()).unwrap();
        assert!(report.refused.is_some() && report.restored.is_empty());
        assert_eq!(
            std::fs::read_to_string(outside.join("b.txt")).unwrap(),
            "b1\n",
            "the file outside the workspace is untouched"
        );
    }

    #[tokio::test]
    async fn 文件已经不在了_改过的文件不能恢复_新建的文件算已是开始前的样子() {
        let lab = Lab::new();
        lab.put("old.txt", "o0\n");
        lab.say("改一个新建一个");
        lab.edit("old.txt", "o0", "o1").await;
        lab.write("fresh.txt", "f\n").await;
        std::fs::remove_file(lab.path("old.txt")).unwrap();
        std::fs::remove_file(lab.path("fresh.txt")).unwrap();
        let review = lab.build(&Turn::Latest);
        assert_eq!(lab.file(&review, "old.txt").state(), FileState::Blocked(Block::Missing));
        assert_eq!(lab.file(&review, "fresh.txt").state(), FileState::AlreadyBefore);
    }

    #[tokio::test]
    async fn 每种不能恢复的原因都有说明() {
        let blocks = [
            Block::NoPoint(RestoreForecast::TooLarge),
            Block::NoRecord,
            Block::Gone,
            Block::Damaged("x".into()),
            Block::Gap,
            Block::Outside,
            Block::Missing,
            Block::NotFile,
            Block::Changed(Some((3, 4))),
            Block::Changed(None),
            Block::Io("denied".into()),
            Block::Draft,
        ];
        for block in &blocks {
            assert!(!block.reason().is_empty() && !block.short().is_empty(), "{block:?}");
        }
        assert!(
            Block::Changed(Some((3, 4))).reason().contains("+3") && Block::Changed(Some((3, 4))).reason().contains('4')
        );
    }

    // ---- 用真的引擎跑一轮：运行编号是引擎写在用户消息上的 ----

    struct Scripted;

    impl ProviderDirectory for Scripted {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(
                    json!({"id":"test","name":"test","protocol":"local","base_url":"local","models":[{"id":"test"}]}),
                )
                .unwrap(),
            ]
        }
    }

    /// 最近一条用户消息每一行是一个步骤，模型每一步调一个工具，做完就收尾：
    /// `read 路径`、`write 路径 内容`、`edit 路径 旧 新`。
    #[async_trait]
    impl LlmAdapter for Scripted {
        fn protocol(&self) -> &str {
            "local"
        }

        async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> Result<ChunkStream, LlmError> {
            let last_user = r.messages.iter().rposition(|m| m.role == Role::User).unwrap();
            let script = r.messages[last_user].text();
            let done = r.messages[last_user..].iter().filter(|m| m.role == Role::Tool).count();
            if script.lines().nth(done) == Some("wait") {
                std::future::pending::<()>().await;
            }
            let chunks = match script.lines().nth(done).map(|line| line.split(' ').collect::<Vec<_>>()) {
                Some(step) => {
                    let (name, args) = match step[0] {
                        "read" => ("read", json!({"path": step[1]})),
                        "write" => ("write", json!({"path": step[1], "content": step[2]})),
                        _ => ("edit", json!({"path": step[1], "old_string": step[2], "new_string": step[3]})),
                    };
                    vec![
                        StreamChunk::ToolCallDelta {
                            index: 0,
                            id: Some(format!("c{done}")),
                            name: Some(name.into()),
                            arguments: args.to_string(),
                        },
                        StreamChunk::Finish(FinishReason::ToolCalls),
                    ]
                }
                None => vec![StreamChunk::Text("好了".into()), StreamChunk::Finish(FinishReason::Stop)],
            };
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn 真实的一轮带着运行编号_可以按编号审查() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let model = Arc::new(Scripted);
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .providers(model.clone())
            .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
        builder.adapter(model).tool(Arc::new(ReadTool)).tool(Arc::new(WriteTool)).tool(Arc::new(EditTool));
        let harness = builder.build();
        let session = harness.new_session(workspace.clone()).unwrap();
        let send = |text: &'static str| {
            let (harness, session) = (harness.clone(), session.clone());
            async move {
                harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
                tokio::time::timeout(std::time::Duration::from_secs(10), harness.agent(&session).wait_idle())
                    .await
                    .unwrap();
            }
        };
        send("write a.txt one").await;
        send("read a.txt\nedit a.txt one two\nwrite b.txt bee").await;
        send("read b.txt").await;

        let listed = turns(&harness, &session.id).unwrap();
        assert_eq!(listed.len(), 3);
        assert!(listed.iter().all(|t| t.run_id.is_some()), "the engine records a run id on every user message");
        assert_eq!(listed.iter().map(|t| t.edits).collect::<Vec<_>>(), [0, 2, 1]);

        let second = build(&harness, &session.id, &Turn::Run(listed[1].run_id.unwrap())).unwrap();
        assert_eq!(second.turn.run_id, listed[1].run_id);
        assert_eq!(second.files.iter().map(|f| f.shown.as_str()).collect::<Vec<_>>(), ["a.txt", "b.txt"]);
        assert_eq!(
            second.files[0].change,
            Change::Modified,
            "the second turn only changed a.txt, which the first turn created"
        );
        assert_eq!(second.files[1].change, Change::Created);
        assert!(second.files.iter().all(|f| f.state() == FileState::Restorable));
        // 第一轮新建的 a.txt，本轮把它从 one 改成 two：恢复回 one，而不是回到不存在
        let paths: Vec<PathBuf> = second.files.iter().map(|f| f.path.clone()).collect();
        let report = restore(&harness, &second, &paths, &nothing(), |_, _, _| {}).unwrap();
        assert!(report.is_ok(), "{:?}", report.error(&workspace));
        assert_eq!(std::fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        assert!(!workspace.join("b.txt").exists());

        let first = build(&harness, &session.id, &Turn::Run(listed[2].run_id.unwrap())).unwrap();
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.files[0].change, Change::Created);
        assert_eq!(first.files[0].state(), FileState::Restorable, "the file is exactly what the first turn wrote");

        // 对话还在忙的时候不恢复：此刻的磁盘随时可能被它改掉
        harness.send_message(&session.id, vec![Part::text("wait")], SendMode::Queue).unwrap();
        for _ in 0..200 {
            if harness.agent_status(&session.id).is_busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(harness.agent_status(&session.id).is_busy());
        let refused = restore(&harness, &first, &[first.files[0].path.clone()], &nothing(), |_, _, _| {}).unwrap_err();
        assert_eq!(refused, ::djg_l10n::t!("请等待当前任务结束。"));
        assert_eq!(std::fs::read_to_string(workspace.join("a.txt")).unwrap(), "one");
        harness.agent(&session).interrupt();
        tokio::time::timeout(std::time::Duration::from_secs(10), harness.agent(&session).wait_idle()).await.unwrap();
        std::fs::remove_dir_all(harness.artifact_dir(&session.id)).ok();
        std::fs::remove_dir_all(base).ok();
    }
}
