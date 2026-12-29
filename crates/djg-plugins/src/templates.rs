//! 工作流模板库（方案 P05）：内置的模板，加上用户自己建的和导入的。
//!
//! 模板只是「怎么建一个检查组」的配方：里面没有项目路径、权限、模型和凭据；建出来的检查组也不再引用它——
//! 之后模板改了、删了，已经建好的检查组一个字都不会变，只记着建的时候用的是哪个模板的哪一版，报告靠它追溯。
//! 用户自己的模板存在 `<数据目录>/workflow_templates.json`，原子写入；读不懂的文件另存一份再从空白开始，
//! 来自更新版本的文件原样不动（这时不能保存，免得把新版本的内容覆盖掉）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::template::{
    Code, MAX_NAME_CHARS, MAX_TEMPLATE_ID, OutputField, ParamType, Parameter, Problem, SCHEMA_VERSION, Step,
    WorkflowTemplate,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

/// 自己建的和导入的模板最多存这么多个。
pub const MAX_CUSTOM: usize = 30;

/// 库里的一个模板，和它是不是内置的（内置的只能复制，不能改、不能删）。
#[derive(Clone, Debug)]
pub struct Entry {
    pub template: WorkflowTemplate,
    pub builtin: bool,
}

#[derive(Serialize, Deserialize)]
struct FileData {
    schema_version: u32,
    /// 一项一项单独解析：一个写坏了的模板不会连累别的。
    #[serde(default)]
    templates: Vec<serde_json::Value>,
}

#[derive(Default)]
struct State {
    custom: Vec<WorkflowTemplate>,
    /// 打开时遇到的事（读不懂的文件、被丢掉的条目），给界面看一眼。
    notice: Option<String>,
    /// 不能保存的原因：文件来自更新的版本，或读不出来。
    locked: Option<String>,
}

pub struct TemplateStore {
    file: PathBuf,
    state: Mutex<State>,
    write_lock: Mutex<()>,
}

impl TemplateStore {
    pub fn open(paths: &AppPaths) -> Arc<Self> {
        Self::open_file(paths.templates_file())
    }

    pub fn open_file(file: PathBuf) -> Arc<Self> {
        let state = load(&file);
        Arc::new(Self { file, state: Mutex::new(state), write_lock: Mutex::new(()) })
    }

    /// 打开时遇到的事；没有就是一切正常。
    pub fn notice(&self) -> Option<String> {
        let state = self.state.lock();
        state.locked.clone().or_else(|| state.notice.clone())
    }

    /// 内置的在前，自己的按保存的先后。
    pub fn list(&self) -> Vec<Entry> {
        let mut entries: Vec<Entry> =
            builtin_templates().into_iter().map(|template| Entry { template, builtin: true }).collect();
        entries.extend(self.state.lock().custom.iter().cloned().map(|template| Entry { template, builtin: false }));
        entries
    }

    /// 从磁盘重读自建模板（供不经过本实例写盘的跨进程/同步场景先同步视图）。
    pub fn reload(&self) {
        let _writing = self.write_lock.lock();
        let mut state = self.state.lock();
        self.refresh_unlocked(&mut state);
    }

    pub fn get(&self, id: &str) -> Option<Entry> {
        self.list().into_iter().find(|entry| entry.template.template_id == id)
    }

    /// 一个还没被占用的标识：`base` 没人用就是它，否则在后面加 `-2`、`-3`……
    pub fn free_id(&self, base: &str) -> String {
        unique_id(&self.state.lock(), base)
    }

    /// 保存（新建或修改）。内容没变就什么都不做、版本不变；内容变了版本加一。
    /// 改了 `template_id` 就是另存为一个新模板。任何问题都在写盘之前挡下，文件原样不动。
    pub fn save(&self, template: WorkflowTemplate) -> Result<WorkflowTemplate, Vec<Problem>> {
        let _writing = self.write_lock.lock();
        let _lock = self.lock_disk().map_err(|e| vec![refusal("", Code::Invalid, e)])?;
        let mut state = self.state.lock();
        self.refresh_unlocked(&mut state);
        self.insert(&mut state, template)
    }

    /// 导入别人的模板：先校验结构和版本，通过了才存。标识和现有的重名就换一个，不会覆盖你自己的模板；版本从 1 开始。
    pub fn import(&self, text: &str) -> Result<WorkflowTemplate, Vec<Problem>> {
        let mut template = WorkflowTemplate::from_json(text)?;
        let _writing = self.write_lock.lock();
        let _lock = self.lock_disk().map_err(|e| vec![refusal("", Code::Invalid, e)])?;
        let mut state = self.state.lock();
        self.refresh_unlocked(&mut state);
        template.template_id = unique_id(&state, &template.template_id);
        self.insert(&mut state, template)
    }

    /// 复制成自己的（内置的也可以），拿到副本再去改。
    pub fn duplicate(&self, id: &str) -> Result<WorkflowTemplate, Vec<Problem>> {
        let _writing = self.write_lock.lock();
        let _lock = self.lock_disk().map_err(|e| vec![refusal("", Code::Invalid, e)])?;
        let mut state = self.state.lock();
        self.refresh_unlocked(&mut state);
        let template = builtin_templates()
            .into_iter()
            .find(|t| t.template_id == id)
            .or_else(|| state.custom.iter().find(|t| t.template_id == id).cloned())
            .ok_or_else(|| vec![refusal("template_id", Code::Missing, ::djg_l10n::t!("没有找到这个模板。"))])?;
        let mut copy = template;
        copy.template_id = unique_id(&state, &copy.template_id);
        let keep = MAX_NAME_CHARS.saturating_sub(::djg_l10n::t!("（副本）").chars().count());
        let name: String = copy.name.chars().take(keep).collect();
        copy.name = ::djg_l10n::t!("{name}（副本）"; name: name);
        copy.revision = 1;
        self.insert(&mut state, copy)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let _writing = self.write_lock.lock();
        let _lock = self.lock_disk()?;
        let mut state = self.state.lock();
        self.refresh_unlocked(&mut state);
        if let Some(reason) = &state.locked {
            return Err(reason.clone());
        }
        if builtin_templates().iter().any(|template| template.template_id == id) {
            return Err(::djg_l10n::t!("内置模板不能删除。").to_string());
        }
        let Some(ix) = state.custom.iter().position(|template| template.template_id == id) else {
            return Err(::djg_l10n::t!("没有找到这个模板。").to_string());
        };
        let mut draft = state.custom.clone();
        draft.remove(ix);
        self.persist(&draft)?;
        state.custom = draft;
        Ok(())
    }

    /// 导出成可以交给别人的 JSON。内置的也可以导出；导出的内容里没有本机路径、凭据、权限规则和历史消息，
    /// 因为模板里根本没有地方放这些。
    pub fn export(&self, id: &str) -> Option<String> {
        self.get(id).map(|entry| entry.template.to_json())
    }

    fn insert(&self, state: &mut State, mut template: WorkflowTemplate) -> Result<WorkflowTemplate, Vec<Problem>> {
        if let Some(reason) = &state.locked {
            return Err(vec![refusal("", Code::Invalid, reason.clone())]);
        }
        if builtin_templates().iter().any(|builtin| builtin.template_id == template.template_id) {
            return Err(vec![refusal(
                "template_id",
                Code::Duplicate,
                ::djg_l10n::t!("内置模板不能直接修改。先「复制为自己的」，再改副本。"),
            )]);
        }
        template.schema_version = SCHEMA_VERSION;
        let problems = template.check();
        if !problems.is_empty() {
            return Err(problems);
        }
        let mut draft = state.custom.clone();
        match draft.iter().position(|old| old.template_id == template.template_id) {
            Some(ix) => {
                if draft[ix].same_content(&template) {
                    return Ok(draft[ix].clone());
                }
                template.revision = draft[ix].revision + 1;
                draft[ix] = template.clone();
            }
            None => {
                if draft.len() >= MAX_CUSTOM {
                    return Err(vec![refusal(
                        "",
                        Code::Limit,
                        ::djg_l10n::t!("自己的模板最多存 {max} 个，请先删掉不用的。"; max: MAX_CUSTOM),
                    )]);
                }
                template.revision = 1;
                draft.push(template.clone());
            }
        }
        self.persist(&draft).map_err(|e| vec![refusal("", Code::Invalid, e)])?;
        state.custom = draft;
        Ok(template)
    }

    fn lock_disk(&self) -> Result<std::fs::File, String> {
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ::djg_l10n::t!("保存模板失败：{e}"; e: e))?;
        }
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.file.with_extension("lock"))
            .map_err(|e| ::djg_l10n::t!("保存模板失败：{e}"; e: e))?;
        crate::atomic::lock_with_grace(&lock_file, std::time::Duration::from_millis(500))
            .map_err(|_| ::djg_l10n::t!("保存模板失败：{e}"; e: "templates file is locked by another process"))?;
        Ok(lock_file)
    }

    /// 写前在跨进程锁内同步最新磁盘内容，避免多窗口并发修改时静默丢失另一窗口的模板。
    fn refresh_unlocked(&self, state: &mut State) {
        if state.locked.is_some() {
            return;
        }
        let latest = load(&self.file);
        if latest.locked.is_none() && latest.notice.is_none() {
            state.custom = latest.custom;
        }
    }

    fn persist(&self, templates: &[WorkflowTemplate]) -> Result<(), String> {
        let data = FileData {
            schema_version: SCHEMA_VERSION,
            templates: templates.iter().filter_map(|template| serde_json::to_value(template).ok()).collect(),
        };
        let text = serde_json::to_vec_pretty(&data).map_err(|e| e.to_string())?;
        crate::atomic::write_atomic(&self.file, &text).map_err(|e| ::djg_l10n::t!("保存模板失败：{e}"; e: e))
    }
}

fn refusal(at: &str, code: Code, what: impl Into<String>) -> Problem {
    Problem { at: at.into(), code, what: what.into() }
}

/// 在 `base` 后面加 `-2`、`-3`……直到不和内置的、自己的撞上；总长不超过标识的上限。
fn unique_id(state: &State, base: &str) -> String {
    let builtin = builtin_templates();
    let taken = |id: &str| {
        builtin.iter().any(|template| template.template_id == id)
            || state.custom.iter().any(|template| template.template_id == id)
    };
    if !taken(base) {
        return base.to_owned();
    }
    for n in 2.. {
        let suffix = format!("-{n}");
        let keep = MAX_TEMPLATE_ID.saturating_sub(suffix.len());
        let id = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
        if !taken(&id) {
            return id;
        }
    }
    unreachable!("an unused suffix always exists")
}

fn load(file: &Path) -> State {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::default(),
        Err(e) => {
            return State {
                locked: Some(::djg_l10n::t!("读取模板库失败，这次不能保存模板：{e}"; e: e)),
                ..Default::default()
            };
        }
    };
    let data: FileData = match serde_json::from_str(&text) {
        Ok(data) => data,
        Err(e) => return set_aside(file, Damage::Unreadable(e.to_string())),
    };
    if data.schema_version > SCHEMA_VERSION {
        return State {
            locked: Some(::djg_l10n::t!(
                "模板库来自更新版本的大结果（格式版本 {n}）。请升级软件；在那之前不能保存模板，文件原样保留。";
                n: data.schema_version
            )),
            ..Default::default()
        };
    }
    let builtin = builtin_templates();
    let mut custom: Vec<WorkflowTemplate> = Vec::new();
    let mut dropped = 0;
    for value in data.templates {
        let template = serde_json::from_value::<WorkflowTemplate>(value).ok().filter(|template| {
            template.check().is_empty()
                && !builtin.iter().any(|b| b.template_id == template.template_id)
                && !custom.iter().any(|c| c.template_id == template.template_id)
        });
        match template {
            Some(template) => custom.push(template),
            None => dropped += 1,
        }
    }
    if dropped > 0 {
        let mut state = set_aside(file, Damage::Dropped(dropped));
        if state.locked.is_none() {
            state.custom = custom;
        }
        return state;
    }
    State { custom, ..Default::default() }
}

enum Damage {
    /// 整个文件读不懂。
    Unreadable(String),
    /// 文件本身没问题，但有几个模板不能用（写坏了、标识重复、占了内置的标识）。
    Dropped(usize),
}

/// 文件有问题：原文件另存一份（`.bad`），本次只载入没问题的部分。另存不成就不让保存，免得把唯一的一份覆盖掉。
fn set_aside(file: &Path, damage: Damage) -> State {
    let backup = file.with_extension("json.bad");
    let copied = std::fs::read(file).and_then(|bytes| crate::atomic::write_atomic(&backup, &bytes));
    match copied {
        Ok(()) => {
            let name = backup.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let notice = match damage {
                Damage::Unreadable(e) => {
                    ::djg_l10n::t!("模板库文件读不懂（{e}），已另存为「{name}」，这次从空白开始。"; e: e, name: name)
                }
                Damage::Dropped(n) => {
                    ::djg_l10n::t!("模板库文件里有 {n} 个模板写得不对，没有载入；原文件已另存为「{name}」。"; n: n, name: name)
                }
            };
            State { notice: Some(notice), ..Default::default() }
        }
        Err(copy_error) => {
            let locked = match damage {
                Damage::Unreadable(e) => ::djg_l10n::t!(
                    "模板库文件读不懂（{e}），而且没能另存一份：{copy}。这次不能保存模板。";
                    e: e, copy: copy_error
                ),
                Damage::Dropped(n) => ::djg_l10n::t!(
                    "模板库文件里有 {n} 个模板写得不对，而且没能另存一份：{copy}。这次不能保存模板。";
                    n: n, copy: copy_error
                ),
            };
            State { locked: Some(locked), ..Default::default() }
        }
    }
}

// ---- 内置模板 -----------------------------------------------------------------------------------

/// 内置的模板。**改了内容就要把 `revision` 加一**：报告靠版本号追溯「当时用的是哪一版」，
/// 版本号不变而内容变了，历史就对不上了。文字跟着界面语言走，标识、参数和步骤的编号不变。
pub fn builtin_templates() -> Vec<WorkflowTemplate> {
    vec![daily_changes(), morning_check()]
}

fn project(id: &str, label: &str) -> Parameter {
    Parameter {
        id: id.into(),
        label: label.into(),
        kind: ParamType::Project,
        required: true,
        default: None,
        options: Vec::new(),
        max_chars: None,
    }
}

/// 「新建模板」的起点：一个项目、一项检查、一份汇总，改改文字就能用。
pub fn blank_template(id: &str) -> WorkflowTemplate {
    WorkflowTemplate {
        template_id: id.into(),
        schema_version: SCHEMA_VERSION,
        revision: 1,
        name: ::djg_l10n::t!("我的检查").into(),
        description: ::djg_l10n::t!("写一句话说明这个模板做什么。").into(),
        parameters: vec![project("project", ::djg_l10n::t!("项目"))],
        steps: vec![
            Step::Check {
                step_id: "check".into(),
                project: "project".into(),
                prompt: ::djg_l10n::t!(
                    "检查项目「{project}」。\n\n这是只读检查，不要修改任何文件。把要检查的事写在这里。\n最后用几句话回答结果。"
                )
                .into(),
                token_budget: None,
            },
            Step::Summary { step_id: "report".into(), inputs: vec!["check".into()] },
        ],
        output_fields: vec![OutputField::Summary],
    }
}

fn daily_changes() -> WorkflowTemplate {
    let scopes: Vec<String> = [
        ::djg_l10n::t!("全部改动"),
        ::djg_l10n::t!("只看源代码"),
        ::djg_l10n::t!("只看测试"),
        ::djg_l10n::t!("只看文档"),
    ]
    .iter()
    .map(|scope| scope.to_string())
    .collect();
    WorkflowTemplate {
        template_id: "daily-changes".into(),
        schema_version: SCHEMA_VERSION,
        revision: 1,
        name: ::djg_l10n::t!("每日改动检查").into(),
        description: ::djg_l10n::t!("每天看一眼项目最近的改动：改了什么、有什么风险、哪里值得人工再看一遍。").into(),
        parameters: vec![
            project("project", ::djg_l10n::t!("项目")),
            Parameter {
                id: "scope".into(),
                label: ::djg_l10n::t!("检查范围").into(),
                kind: ParamType::Choice,
                required: true,
                default: scopes.first().cloned(),
                options: scopes,
                max_chars: None,
            },
            Parameter {
                id: "since".into(),
                label: ::djg_l10n::t!("起始日期（可选）").into(),
                kind: ParamType::Date,
                required: false,
                default: None,
                options: Vec::new(),
                max_chars: None,
            },
            Parameter {
                id: "focus".into(),
                label: ::djg_l10n::t!("额外关注（可选）").into(),
                kind: ParamType::Text,
                required: false,
                default: None,
                options: Vec::new(),
                max_chars: Some(100),
            },
        ],
        steps: vec![
            Step::Check {
                step_id: "scan".into(),
                project: "project".into(),
                prompt: ::djg_l10n::t!(
                    "检查项目「{project}」最近的改动，范围：{scope}。\n起始日期：{since}（没有填就看最近一天）。\n额外关注：{focus}\n\n这是只读检查，不要修改任何文件。可以读文件、搜索代码；如果能执行命令，只用 git 的只读命令（log、diff、status）查看提交和改动。\n最后用几句话回答：改了什么、有什么风险或可疑的地方、哪里值得人工再看一遍。没有改动就直接说没有。"
                )
                .into(),
                token_budget: None,
            },
            Step::Summary { step_id: "report".into(), inputs: vec!["scan".into()] },
            Step::Confirm {
                step_id: "ack".into(),
                after: "report".into(),
                message: ::djg_l10n::t!("看过今天的报告了吗？确认之后这一批就算处理完。").into(),
            },
        ],
        output_fields: vec![OutputField::Summary, OutputField::Duration],
    }
}

fn morning_check() -> WorkflowTemplate {
    let depths: Vec<String> =
        [::djg_l10n::t!("快速浏览"), ::djg_l10n::t!("仔细检查")].iter().map(|depth| depth.to_string()).collect();
    WorkflowTemplate {
        template_id: "morning-check".into(),
        schema_version: SCHEMA_VERSION,
        revision: 1,
        name: ::djg_l10n::t!("晨间双项目检查").into(),
        description: ::djg_l10n::t!("每天早上同时看两个项目的状态，各出一份报告，再合成一份汇总。").into(),
        parameters: vec![
            project("first", ::djg_l10n::t!("项目一")),
            project("second", ::djg_l10n::t!("项目二")),
            Parameter {
                id: "depth".into(),
                label: ::djg_l10n::t!("检查深度").into(),
                kind: ParamType::Choice,
                required: true,
                default: depths.first().cloned(),
                options: depths,
                max_chars: None,
            },
        ],
        steps: vec![
            Step::Check {
                step_id: "check_first".into(),
                project: "first".into(),
                prompt: ::djg_l10n::t!(
                    "对项目「{first}」做一次晨间检查，深度：{depth}。\n\n这是只读检查，不要修改任何文件。看这几件事：工作区里有没有没提交的改动，最近的提交有没有明显的问题，有没有留下来的待办标记或调试代码。\n最后用几句话回答；一切正常就直接说正常。"
                )
                .into(),
                token_budget: None,
            },
            Step::Check {
                step_id: "check_second".into(),
                project: "second".into(),
                prompt: ::djg_l10n::t!(
                    "对项目「{second}」做一次晨间检查，深度：{depth}。\n\n这是只读检查，不要修改任何文件。看这几件事：工作区里有没有没提交的改动，最近的提交有没有明显的问题，有没有留下来的待办标记或调试代码。\n最后用几句话回答；一切正常就直接说正常。"
                )
                .into(),
                token_budget: None,
            },
            Step::Summary { step_id: "report".into(), inputs: vec!["check_first".into(), "check_second".into()] },
        ],
        output_fields: vec![OutputField::Summary, OutputField::Duration, OutputField::Commands],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn mine(id: &str) -> WorkflowTemplate {
        let mut template = builtin_templates().remove(1);
        template.template_id = id.into();
        template.name = "mine".into();
        template
    }

    #[test]
    fn 内置模板都合格_标识不重复_能直接展开() {
        let all = builtin_templates();
        assert_eq!(all.iter().map(|t| t.template_id.as_str()).collect::<Vec<_>>(), ["daily-changes", "morning-check"]);
        for template in &all {
            assert_eq!(template.check(), vec![], "{} must pass its own validation", template.template_id);
            assert_eq!(template.revision, 1);
            let bindings: BTreeMap<String, String> = template
                .parameters
                .iter()
                .filter(|p| p.kind == ParamType::Project)
                .map(|p| (p.id.clone(), format!("/work/{}", p.id)))
                .collect();
            let expansion = template.expand(&bindings).expect("expands with only the projects filled in");
            assert_eq!(expansion.template.id, template.template_id);
            assert!(!expansion.checks.is_empty());
            assert!(expansion.checks.iter().all(|check| !check.prompt.contains('{')), "no placeholder is left behind");
        }
        // 导出再导入，内容原样
        for template in &all {
            let again = WorkflowTemplate::from_json(&template.to_json()).unwrap();
            assert!(again.same_content(template));
        }
    }

    #[test]
    fn 保存_内容不变版本不变_内容变了版本加一_重新打开还在() {
        let dir = dir();
        let file = dir.join("workflow_templates.json");
        let store = TemplateStore::open_file(file.clone());
        assert!(store.notice().is_none());
        let first = store.save(mine("mine")).unwrap();
        assert_eq!(first.revision, 1);
        // 一样的内容再存一次，不加版本
        assert_eq!(store.save(first.clone()).unwrap().revision, 1);
        // 改了提示词，版本加一
        let mut edited = first.clone();
        if let Step::Check { prompt, .. } = &mut edited.steps[0] {
            prompt.push_str(" 多看一眼。");
        }
        edited.revision = 77; // 界面传来的版本号不算数，由库来数
        let second = store.save(edited).unwrap();
        assert_eq!(second.revision, 2);
        // 重新打开：模板和版本都还在
        let reopened = TemplateStore::open_file(file.clone());
        let found = reopened.get("mine").unwrap();
        assert!(!found.builtin);
        assert_eq!((found.template.revision, found.template == second), (2, true));
        assert_eq!(reopened.list().iter().filter(|e| e.builtin).count(), 2, "built-ins are always listed first");
        assert!(reopened.list()[0].builtin);
        // 改标识就是另存为新模板，原来的不动
        let mut renamed = second.clone();
        renamed.template_id = "other".into();
        assert_eq!(store.save(renamed).unwrap().revision, 1);
        assert_eq!(store.get("mine").unwrap().template.revision, 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 不合格的模板在写盘之前就挡下_文件原样不动() {
        let dir = dir();
        let file = dir.join("workflow_templates.json");
        let store = TemplateStore::open_file(file.clone());
        store.save(mine("keep")).unwrap();
        let before = std::fs::read(&file).unwrap();

        let mut bad = mine("bad");
        if let Step::Check { project, .. } = &mut bad.steps[0] {
            *project = "ghost".into();
        }
        let problems = store.save(bad).unwrap_err();
        assert!(problems.iter().any(|p| p.code == Code::Reference));
        // 内置的标识不能占用
        let mut clash = mine("daily-changes");
        clash.template_id = "daily-changes".into();
        assert_eq!(store.save(clash).unwrap_err()[0].code, Code::Duplicate);
        assert_eq!(std::fs::read(&file).unwrap(), before, "refused saves leave the file as it was");
        assert!(store.get("bad").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 自己的模板有数量上限_内置的不占名额() {
        let dir = dir();
        let store = TemplateStore::open_file(dir.join("workflow_templates.json"));
        for n in 0..MAX_CUSTOM {
            store.save(mine(&format!("t{n}"))).unwrap();
        }
        let refused = store.save(mine("one_too_many")).unwrap_err();
        assert_eq!(refused[0].code, Code::Limit);
        // 已有的照样能改
        let mut edited = store.get("t0").unwrap().template;
        edited.description = "changed".into();
        assert_eq!(store.save(edited).unwrap().revision, 2);
        // 删掉一个就能再存
        store.delete("t1").unwrap();
        store.save(mine("one_too_many")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 删除_内置的不能删_删掉的模板不影响别的() {
        let dir = dir();
        let store = TemplateStore::open_file(dir.join("workflow_templates.json"));
        store.save(mine("a")).unwrap();
        store.save(mine("b")).unwrap();
        // 内置的和根本没有的都删不掉，但说法不一样：前者是「内置的不能删」，后者是「没找到」
        let builtin = store.delete("daily-changes").unwrap_err();
        let missing = store.delete("ghost").unwrap_err();
        assert_ne!(builtin, missing);
        store.delete("a").unwrap();
        assert!(store.get("a").is_none() && store.get("b").is_some());
        assert!(TemplateStore::open_file(dir.join("workflow_templates.json")).get("a").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 导入_重名换标识_不覆盖自己的_版本从一开始_越权的整份拒绝() {
        let dir = dir();
        let file = dir.join("workflow_templates.json");
        let store = TemplateStore::open_file(file.clone());
        let mut original = store.save(mine("shared")).unwrap();
        if let Step::Check { prompt, .. } = &mut original.steps[0] {
            prompt.push_str(" v2");
        }
        let original = store.save(original).unwrap();
        assert_eq!(original.revision, 2);

        // 别人导出的同名模板（带着它自己的版本号 9）导进来：另起标识，版本从 1 开始，我的不变
        let mut theirs = original.clone();
        theirs.revision = 9;
        theirs.name = "theirs".into();
        let imported = store.import(&theirs.to_json()).unwrap();
        assert_eq!((imported.template_id.as_str(), imported.revision), ("shared-2", 1));
        assert_eq!(store.get("shared").unwrap().template, original);
        // 再导一次：继续往后排
        assert_eq!(store.import(&theirs.to_json()).unwrap().template_id, "shared-3");
        // 和内置的标识重名也一样
        let builtin_clone = builtin_templates().remove(0);
        assert_eq!(store.import(&builtin_clone.to_json()).unwrap().template_id, "daily-changes-2");

        // 带着权限设置的、不认识的步骤、更新版本的格式：整份拒绝，库不变
        let before = std::fs::read(&file).unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&theirs.to_json()).unwrap();
        value["permission_mode"] = serde_json::json!("auto");
        assert_eq!(store.import(&value.to_string()).unwrap_err()[0].code, Code::Privileged);
        let mut value: serde_json::Value = serde_json::from_str(&theirs.to_json()).unwrap();
        value["steps"][0]["kind"] = serde_json::json!("run_script");
        assert!(store.import(&value.to_string()).is_err());
        let mut value: serde_json::Value = serde_json::from_str(&theirs.to_json()).unwrap();
        value["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
        assert_eq!(store.import(&value.to_string()).unwrap_err()[0].code, Code::Version);
        assert!(store.import("not json").is_err());
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 重名很长的标识也能排下去_总长不超过上限() {
        let dir = dir();
        let store = TemplateStore::open_file(dir.join("workflow_templates.json"));
        let long = "a".repeat(40);
        let mut long_named = mine(&long);
        long_named.name = "n".repeat(MAX_NAME_CHARS);
        let first = store.save(long_named).unwrap();
        let copy = store.duplicate(&first.template_id).unwrap();
        assert_eq!(copy.template_id.chars().count(), 40);
        assert!(copy.template_id.ends_with("-2") && copy.template_id != long);
        assert_eq!(copy.revision, 1);
        assert!(copy.name.chars().count() <= MAX_NAME_CHARS);
        // 内置的也能复制，副本是自己的、可以改
        let mut mine = store.duplicate("daily-changes").unwrap();
        assert_eq!(mine.template_id, "daily-changes-2");
        mine.description = "edited".into();
        assert_eq!(store.save(mine).unwrap().revision, 2);
        assert!(store.get("daily-changes").unwrap().builtin);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 新建模板的起点是合格的_空闲标识按占用情况往后排() {
        let dir = dir();
        let store = TemplateStore::open_file(dir.join("workflow_templates.json"));
        let blank = blank_template(&store.free_id("my-check"));
        assert_eq!(blank.check(), vec![], "the starting point can be saved as it is");
        assert_eq!(store.save(blank).unwrap().template_id, "my-check");
        assert_eq!(store.free_id("my-check"), "my-check-2");
        assert_eq!(store.free_id("daily-changes"), "daily-changes-2", "built-in ids are taken too");
        assert_eq!(store.free_id("brand-new"), "brand-new");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 导出的内容没有本机路径和凭据_内置的也能导出() {
        let dir = dir();
        let store = TemplateStore::open_file(dir.join("workflow_templates.json"));
        store.save(mine("exported")).unwrap();
        for id in ["exported", "daily-changes"] {
            let text = store.export(id).unwrap();
            assert!(!text.contains("/Users/") && !text.contains("\"workspace\"") && !text.contains("\"api_key\""));
            let back = WorkflowTemplate::from_json(&text).unwrap();
            assert_eq!(back.template_id, id);
        }
        assert!(store.export("ghost").is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 文件读不懂_另存一份再从空白开始_来自新版本的文件原样不动() {
        let dir = dir();
        let file = dir.join("workflow_templates.json");

        std::fs::write(&file, "{ not json").unwrap();
        let store = TemplateStore::open_file(file.clone());
        assert!(store.notice().is_some());
        assert_eq!(std::fs::read_to_string(file.with_extension("json.bad")).unwrap(), "{ not json");
        store.save(mine("fresh")).unwrap();
        assert!(TemplateStore::open_file(file.clone()).get("fresh").is_some());

        let future = format!(r#"{{"schema_version": {}, "templates": [{{"anything": 1}}]}}"#, SCHEMA_VERSION + 1);
        std::fs::write(&file, &future).unwrap();
        let store = TemplateStore::open_file(file.clone());
        assert!(store.notice().is_some());
        assert!(store.save(mine("blocked")).is_err());
        // 锁住的原因原样告诉用户（和打开时的提示是同一句），不是笼统的「没找到」
        assert_eq!(store.delete("fresh"), Err(store.notice().unwrap()));
        assert_eq!(store.delete("daily-changes"), Err(store.notice().unwrap()));
        assert!(store.import(&mine("blocked").to_json()).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), future, "a file from a newer version is never overwritten");
        assert!(!store.list().is_empty(), "built-ins still work");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 文件里有写坏的条目_好的照常载入_原文件另存() {
        let dir = dir();
        let file = dir.join("workflow_templates.json");
        let good = mine("good");
        let mut broken = serde_json::to_value(mine("broken")).unwrap();
        broken["steps"][0]["project"] = serde_json::json!("ghost");
        let clash = serde_json::to_value(builtin_templates().remove(0)).unwrap();
        let data = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "templates": [serde_json::to_value(&good).unwrap(), broken, clash, {"junk": true}],
        });
        let text = serde_json::to_string_pretty(&data).unwrap();
        std::fs::write(&file, &text).unwrap();
        let store = TemplateStore::open_file(file.clone());
        assert!(store.get("good").is_some() && store.get("broken").is_none());
        assert_eq!(store.list().iter().filter(|e| !e.builtin).count(), 1);
        assert!(store.notice().is_some());
        assert_eq!(std::fs::read_to_string(file.with_extension("json.bad")).unwrap(), text, "the original is kept");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
