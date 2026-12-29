//! 设置里的「技能」页：
//! 1. 搜索与管理本机常见 AI 工具（macOS 优先兼顾跨平台）及当前工作区的技能目录；
//! 2. 配置「统一技能目录」，以软链接方式将所有技能同步到各个目标目录；
//! 3. 支持新建技能、归集外部技能、单目录软链开关、冲突解决、启停与 `SKILL.md` 内容预览。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;

use djg_plugins::skill_manager::{
    self, ConflictReason, ConflictResolution, DirKind, EntryKind, ManagedDir, ManagedSkill, SkillOccurrence,
    SkillOverview, SyncAction, SyncConflict, SyncReport,
};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use super::SettingsView;
use crate::kit::{self, Pick, Segmented, card, dropdown, field, hint, mono, note, section, setting_row, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

/// 技能管理页的内存状态。
pub(super) struct SkillsPanel {
    /// 0 技能清单，1 目录与软链接同步。
    pub(super) view: usize,
    /// 技能筛选：0 全部，1 统一目录，2 外部目录，3 项目，4 冲突/异常，5 内置。
    pub(super) filter: usize,
    /// 按目录 id 过滤（`None` 为全部目录）。
    pub(super) dir_filter: Option<String>,
    pub(super) search_input: Entity<InputState>,
    pub(super) query: String,
    pub(super) overview: Option<Rc<SkillOverview>>,
    pub(super) scanned_workspace: Option<PathBuf>,
    pub(super) working: bool,
    pub(super) generation: u64,
    pub(super) expanded: HashSet<String>,
    /// 已加载的 `SKILL.md` 预览文本缓存（key -> 内容或错误）。
    pub(super) previews: HashMap<String, Result<String, String>>,
    /// 目录页是否展开未检测到的工具。
    pub(super) show_undetected: bool,
    /// 同步预览是否展开逐条变更明细。
    pub(super) show_plan_details: bool,
    _subs: Vec<Subscription>,
}

impl SkillsPanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("搜索技能名称、目录标识、说明或路径…")));
        let sub = cx.subscribe_in(&search_input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.skills.query = this.skills.search_input.read(cx).value().to_string();
                cx.notify();
            }
        });
        Self {
            view: 0,
            filter: 0,
            dir_filter: None,
            search_input,
            query: String::new(),
            overview: None,
            scanned_workspace: None,
            working: false,
            generation: 0,
            expanded: HashSet::new(),
            previews: HashMap::new(),
            show_undetected: false,
            show_plan_details: false,
            _subs: vec![sub],
        }
    }
}

/// 新建技能弹窗表单。
struct CreateSkillForm {
    model: Entity<Model>,
    settings_view: Entity<SettingsView>,
    hub_dir: PathBuf,
    sync_targets: Vec<(String, PathBuf)>,
    slug: Entity<InputState>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    body: Entity<TextareaState>,
    sync_after_create: bool,
}

impl CreateSkillForm {
    fn new(
        model: Entity<Model>,
        settings_view: Entity<SettingsView>,
        hub_dir: PathBuf,
        sync_targets: Vec<(String, PathBuf)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let slug = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("例如 code-review")));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("留空则使用目录标识")));
        let description = cx.new(|cx| {
            InputState::new(window, cx).placeholder(::djg_l10n::t!("一句话说明何时使用该技能（模型据此判断是否加载）"))
        });
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(10)
                .placeholder(::djg_l10n::t!("写下步骤、规范或检查清单…"))
                .default_value(::djg_l10n::t!("## 使用时机\n\n当用户提出相关任务时遵循以下步骤：\n\n1. \n2. \n"))
        });
        slug.update(cx, |i, cx| i.focus(window, cx));
        Self {
            model,
            settings_view,
            hub_dir,
            sync_after_create: !sync_targets.is_empty(),
            sync_targets,
            slug,
            name,
            description,
            body,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let slug = self.slug.read(cx).value().trim().to_string();
        let name = self.name.read(cx).value().trim().to_string();
        let description = self.description.read(cx).value().trim().to_string();
        let body = self.body.read(cx).value().to_string();
        match skill_manager::create_skill(&self.hub_dir, &slug, &name, &description, &body) {
            Ok(_) => {
                let mut synced = 0;
                if self.sync_after_create && !self.sync_targets.is_empty() {
                    let report = skill_manager::sync_single_skill(&self.hub_dir, &slug, &self.sync_targets);
                    synced = report.total_applied();
                }
                self.model.read(cx).core.skills.invalidate();
                self.settings_view.update(cx, |view, cx| view.refresh_skills(window, cx));
                if synced > 0 {
                    kit::ok(
                        window,
                        cx,
                        ::djg_l10n::t!("已创建技能「{slug}」并同步到 {n} 个目录"; slug: slug, n: synced),
                    );
                } else {
                    kit::ok(window, cx, ::djg_l10n::t!("已创建技能「{slug}」"; slug: slug));
                }
                true
            }
            Err(e) => {
                kit::fail(window, cx, e);
                false
            }
        }
    }
}

impl Render for CreateSkillForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let target_count = self.sync_targets.len();
        v_flex()
            .gap_3()
            .child(note(
                ::djg_l10n::t!("将创建在统一目录下：{path}/<目录标识>/SKILL.md"; path: kit::tilde(&self.hub_dir)),
                cx,
            ))
            .child(
                h_flex()
                    .gap_3()
                    .child(div().flex_1().child(field(::djg_l10n::t!("目录标识"), Input::new(&self.slug))))
                    .child(div().flex_1().child(field(::djg_l10n::t!("显示名称"), Input::new(&self.name)))),
            )
            .child(field(::djg_l10n::t!("技能简介"), Input::new(&self.description)))
            .child(field(::djg_l10n::t!("指令正文（SKILL.md）"), Textarea::new(&self.body)))
            .when(target_count > 0, |form| {
                form.child(setting_row(
                    ::djg_l10n::t!("创建后立即软链接同步"),
                    ::djg_l10n::t!("自动在已启用的 {n} 个目标目录中创建软链接"; n: target_count),
                    Switch::new("create-skill-sync").checked(self.sync_after_create).on_change(move |on, _, cx| {
                        this.update(cx, |form, cx| {
                            form.sync_after_create = *on;
                            cx.notify();
                        });
                    }),
                    cx,
                ))
            })
    }
}

fn open_create_skill_dialog(
    model: Entity<Model>,
    settings_view: Entity<SettingsView>,
    hub_dir: PathBuf,
    sync_targets: Vec<(String, PathBuf)>,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| CreateSkillForm::new(model, settings_view, hub_dir, sync_targets, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let form = form.clone();
        let submit_form = form.clone();
        dialog.title(::djg_l10n::t!("新建技能")).w(px(620.)).child(form.clone()).footer(
            h_flex()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("create-skill-cancel")
                        .label(::djg_l10n::t!("取消"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(Button::new("create-skill-ok").primary().label(::djg_l10n::t!("创建")).on_click(
                    move |_, window, cx| {
                        if submit_form.update(cx, |f, cx| f.submit(window, cx)) {
                            window.close_dialog(cx);
                        }
                    },
                )),
        )
    });
}

impl SettingsView {
    /// 切到技能页时扫描一次；后续靠操作完成后自动刷新与「重新扫描」。
    pub(super) fn open_skills(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.model.read(cx).workspace.clone();
        if (self.skills.overview.is_none() || self.skills.scanned_workspace.as_ref() != Some(&workspace))
            && !self.skills.working
        {
            self.refresh_skills(window, cx);
        }
    }

    pub(super) fn refresh_skills(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (paths, workspace, settings) = {
            let m = self.model.read(cx);
            (m.core.paths.clone(), Some(m.workspace.clone()), m.core.config.get().skills.clone())
        };
        self.skills.scanned_workspace = workspace.clone();
        self.skills.generation += 1;
        let ticket = self.skills.generation;
        self.skills.working = true;
        self.skills.previews.clear();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let overview = cx
                .background_executor()
                .spawn(async move { skill_manager::scan_overview(&paths, workspace.as_deref(), &settings) })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.skills.generation != ticket {
                    return;
                }
                this.skills.overview = Some(Rc::new(overview));
                this.skills.working = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// 后台执行一个技能文件操作，结束后使目录缓存失效、弹提示并重新扫描。
    fn run_skill_job(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        job: impl FnOnce() -> Result<String, String> + Send + 'static,
    ) {
        if self.skills.working {
            kit::info(window, cx, ::djg_l10n::t!("正在执行另一项技能操作，请稍候再试。"));
            return;
        }
        self.skills.generation += 1;
        self.skills.working = true;
        cx.notify();
        let catalog = self.model.read(cx).core.skills.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { job() }).await;
            catalog.invalidate();
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(msg) => kit::ok(window, cx, msg),
                    Err(err) => kit::fail(window, cx, err),
                }
                this.skills.working = false;
                this.refresh_skills(window, cx);
            });
        })
        .detach();
    }

    fn toggle_skill_expand(&mut self, skill: &ManagedSkill, window: &mut Window, cx: &mut Context<Self>) {
        let key = skill.key.clone();
        if !self.skills.expanded.remove(&key) {
            self.skills.expanded.insert(key.clone());
            if let std::collections::hash_map::Entry::Vacant(slot) = self.skills.previews.entry(key.clone()) {
                if let Some(body) = &skill.builtin_body {
                    slot.insert(Ok(body.clone()));
                } else if let Some(file) = skill.primary_skill_file.clone() {
                    let preview_key = key.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        let content = cx
                            .background_executor()
                            .spawn(async move { skill_manager::read_skill_markdown(&file) })
                            .await;
                        let _ = this.update_in(cx, |this, _, cx| {
                            this.skills.previews.insert(preview_key, content);
                            cx.notify();
                        });
                    })
                    .detach();
                }
            }
        }
        cx.notify();
    }

    fn toggle_skill_disabled(&mut self, skill_name: String, enable: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(window, cx, move |c| {
            if enable {
                c.skills.disabled.retain(|n| n != &skill_name);
            } else if !c.skills.disabled.contains(&skill_name) {
                c.skills.disabled.push(skill_name);
            }
        });
        self.model.read(cx).core.skills.invalidate();
        self.refresh_skills(window, cx);
    }

    fn set_hub_dir(&mut self, new_hub: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        let saved = new_hub.as_deref().map(skill_manager::contract_tilde);
        let new_norm = new_hub.as_deref().map(skill_manager::normalize_best_effort);
        self.edit(window, cx, move |c| {
            c.skills.hub_dir = saved;
            // 若新统一目录原本在同步目标列表里，把它移除（避免自身同步自身）
            if let Some(norm) = &new_norm {
                c.skills.sync_targets.retain(|raw| {
                    let expanded =
                        skill_manager::expand_path(raw, &dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")));
                    skill_manager::normalize_best_effort(&expanded) != *norm
                });
            }
        });
        self.model.read(cx).core.skills.invalidate();
        kit::ok(window, cx, ::djg_l10n::t!("已更新统一技能目录"));
        self.refresh_skills(window, cx);
    }

    fn pick_hub_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择统一技能目录").into()),
        });
        let this = cx.entity();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| this.set_hub_dir(Some(path), window, cx));
                });
            }
        })
        .detach();
    }

    fn pick_custom_skill_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("添加自定义技能目录").into()),
        });
        let this = cx.entity();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    this.update(cx, |this, cx| this.add_custom_skill_dir(path, window, cx));
                });
            }
        })
        .detach();
    }

    fn add_custom_skill_dir(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let norm = skill_manager::normalize_best_effort(&path);
        let contracted = skill_manager::contract_tilde(&path);
        self.edit(window, cx, move |c| {
            let exists = c
                .skills
                .custom_dirs
                .iter()
                .any(|raw| skill_manager::normalize_best_effort(&skill_manager::expand_path(raw, &home)) == norm);
            if !exists {
                c.skills.custom_dirs.push(contracted);
            }
        });
        kit::ok(window, cx, ::djg_l10n::t!("已添加自定义目录"));
        self.refresh_skills(window, cx);
    }

    fn remove_custom_skill_dir(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let norm = skill_manager::normalize_best_effort(&path);
        self.edit(window, cx, move |c| {
            let match_norm =
                |raw: &String| skill_manager::normalize_best_effort(&skill_manager::expand_path(raw, &home)) == norm;
            c.skills.custom_dirs.retain(|raw| !match_norm(raw));
            c.skills.sync_targets.retain(|raw| !match_norm(raw));
            c.skills.load_dirs.retain(|raw| !match_norm(raw));
        });
        self.model.read(cx).core.skills.invalidate();
        kit::ok(window, cx, ::djg_l10n::t!("已移除自定义目录"));
        self.refresh_skills(window, cx);
    }

    fn toggle_dir_sync(&mut self, path: PathBuf, enable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let norm = skill_manager::normalize_best_effort(&path);
        let contracted = skill_manager::contract_tilde(&path);
        self.edit(window, cx, move |c| {
            c.skills
                .sync_targets
                .retain(|raw| skill_manager::normalize_best_effort(&skill_manager::expand_path(raw, &home)) != norm);
            if enable {
                c.skills.sync_targets.push(contracted);
            }
        });
        self.refresh_skills(window, cx);
    }

    fn toggle_dir_load(&mut self, path: PathBuf, enable: bool, window: &mut Window, cx: &mut Context<Self>) {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let norm = skill_manager::normalize_best_effort(&path);
        let contracted = skill_manager::contract_tilde(&path);
        self.edit(window, cx, move |c| {
            c.skills
                .load_dirs
                .retain(|raw| skill_manager::normalize_best_effort(&skill_manager::expand_path(raw, &home)) != norm);
            if enable {
                c.skills.load_dirs.push(contracted);
            }
        });
        self.model.read(cx).core.skills.invalidate();
        self.refresh_skills(window, cx);
    }

    fn trigger_execute_sync(&mut self, overview: Rc<SkillOverview>, window: &mut Window, cx: &mut Context<Self>) {
        let plan = overview.sync_plan.clone();
        if plan.actions.is_empty() {
            kit::info(window, cx, ::djg_l10n::t!("所有目标目录均已同步，无需更改。"));
            return;
        }
        let migrate = plan.migrate_count();
        let create = plan.create_count();
        let repair = plan.repair_or_relink_count();
        let prune = plan.prune_count();
        let conflicts = plan.conflicts.len();

        let run_now = {
            let this = cx.entity();
            let plan = plan.clone();
            move |window: &mut Window, cx: &mut App| {
                let plan = plan.clone();
                this.update(cx, |this, cx| {
                    this.run_skill_job(window, cx, move || {
                        let report = skill_manager::execute_sync(&plan);
                        format_sync_report(&report)
                    });
                });
            }
        };

        // 涉及实体迁移或清理失效软链时先弹确认框，纯创建/修复软链直接执行
        if migrate > 0 || prune > 0 {
            let mut summary = vec![
                ::djg_l10n::t!("统一目录：{path}"; path: kit::tilde(&plan.hub_dir)),
                ::djg_l10n::t!(
                    "本次将执行：归集到统一目录 {migrate} 个 · 新建软链 {create} 个 · 修复/更新软链 {repair} 个 · 清理失效软链 {prune} 个。";
                    migrate: migrate, create: create, repair: repair, prune: prune
                ),
            ];
            if migrate > 0 {
                summary.push(
                    ::djg_l10n::t!(
                        "归集操作会把外部目录里的实体技能移入统一目录，并在原位置建回软链接，原工具仍可正常读取。"
                    )
                    .to_string(),
                );
            }
            if conflicts > 0 {
                summary.push(::djg_l10n::t!("另有 {n} 个同名实体目录冲突将自动跳过，不会被覆盖。"; n: conflicts));
            }
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("确认执行软链接同步？"),
                summary.join("\n\n"),
                ::djg_l10n::t!("开始同步"),
                false,
                run_now,
            );
        } else {
            run_now(window, cx);
        }
    }

    fn confirm_adopt_skill(
        &mut self,
        occ: &SkillOccurrence,
        hub_dir: PathBuf,
        move_and_link: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry_path = occ.entry_path.clone();
        let slug = occ.slug.clone();
        let this = cx.entity();
        let title = if move_and_link {
            ::djg_l10n::t!("把「{slug}」移入统一目录？"; slug: slug)
        } else {
            ::djg_l10n::t!("把「{slug}」复制到统一目录？"; slug: slug)
        };
        let message = if move_and_link {
            ::djg_l10n::t!(
                "将把 {from} 移动到 {to}，并在原位置留下指向统一目录的软链接。之后即可同步到其他工具目录。";
                from: kit::tilde(&entry_path), to: kit::tilde(&hub_dir.join(&slug))
            )
        } else {
            ::djg_l10n::t!(
                "将把 {from} 复制到 {to}，原目录保持不变。";
                from: kit::tilde(&entry_path), to: kit::tilde(&hub_dir.join(&slug))
            )
        };
        let ok_label = if move_and_link { ::djg_l10n::t!("移入并建软链") } else { ::djg_l10n::t!("复制") };
        kit::confirm(window, cx, title, message, ok_label, false, move |window, cx| {
            let (entry_path, hub_dir, slug) = (entry_path.clone(), hub_dir.clone(), slug.clone());
            this.update(cx, |this, cx| {
                this.run_skill_job(window, cx, move || {
                    skill_manager::adopt_skill_to_hub(&entry_path, &hub_dir, move_and_link)?;
                    Ok(if move_and_link {
                        ::djg_l10n::t!("已将「{slug}」移入统一目录并建立软链接"; slug: slug)
                    } else {
                        ::djg_l10n::t!("已将「{slug}」复制到统一目录"; slug: slug)
                    })
                });
            });
        });
    }

    fn confirm_resolve_conflict(
        &mut self,
        conflict: SyncConflict,
        resolution: ConflictResolution,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let (title, message, ok_label) = match resolution {
            ConflictResolution::UseHub => (
                ::djg_l10n::t!("用统一目录覆盖「{slug}」？"; slug: conflict.slug),
                ::djg_l10n::t!(
                    "将删除 {ext} 中的实体目录，并改为指向统一目录 {hub} 的软链接。被删除的外部目录内容无法找回。";
                    ext: kit::tilde(&conflict.path), hub: kit::tilde(&conflict.hub_path)
                ),
                ::djg_l10n::t!("保留统一目录"),
            ),
            ConflictResolution::UseExternal => (
                ::djg_l10n::t!("用外部目录覆盖统一目录中的「{slug}」？"; slug: conflict.slug),
                ::djg_l10n::t!(
                    "将用 {ext} 替换统一目录中的 {hub}，并在外部原位置改为软链接。原统一目录中的旧版本无法找回。";
                    ext: kit::tilde(&conflict.path), hub: kit::tilde(&conflict.hub_path)
                ),
                ::djg_l10n::t!("保留外部目录"),
            ),
        };
        kit::confirm(window, cx, title, message, ok_label, true, move |window, cx| {
            let conflict = conflict.clone();
            this.update(cx, |this, cx| {
                this.run_skill_job(window, cx, move || {
                    let slug = conflict.slug.clone();
                    skill_manager::resolve_conflict(&conflict, resolution)?;
                    Ok(::djg_l10n::t!("已解决「{slug}」的冲突并建立软链接"; slug: slug))
                });
            });
        });
    }

    fn confirm_delete_occurrence(
        &mut self,
        occ: &SkillOccurrence,
        hub_dir: PathBuf,
        sync_targets: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry_path = occ.entry_path.clone();
        let slug = occ.slug.clone();
        let is_symlink = !matches!(occ.entry_kind, EntryKind::Directory);
        let in_hub = occ.dir_kind == DirKind::Hub;
        let this = cx.entity();
        let (title, message, ok_label) = if is_symlink {
            (
                ::djg_l10n::t!("移除软链接「{slug}」？"; slug: slug),
                ::djg_l10n::t!("仅删除 {path} 处的软链接，不会删除统一目录中的源技能文件。"; path: kit::tilde(&entry_path)),
                ::djg_l10n::t!("移除软链接"),
            )
        } else if in_hub {
            (
                ::djg_l10n::t!("删除统一目录中的技能「{slug}」？"; slug: slug),
                ::djg_l10n::t!(
                    "将永久删除 {path} 及其内部全部文件，并顺手清理同步目标目录中指向它的软链接。无法找回。";
                    path: kit::tilde(&entry_path)
                ),
                ::djg_l10n::t!("永久删除"),
            )
        } else {
            (
                ::djg_l10n::t!("删除技能目录「{slug}」？"; slug: slug),
                ::djg_l10n::t!("将永久删除 {path} 及其内部全部文件，无法找回。"; path: kit::tilde(&entry_path)),
                ::djg_l10n::t!("永久删除"),
            )
        };
        kit::confirm(window, cx, title, message, ok_label, true, move |window, cx| {
            let (entry_path, hub_dir, sync_targets, slug) =
                (entry_path.clone(), hub_dir.clone(), sync_targets.clone(), slug.clone());
            this.update(cx, |this, cx| {
                this.run_skill_job(window, cx, move || {
                    let pruned = skill_manager::delete_skill_occurrence(&entry_path, &hub_dir, &sync_targets)?;
                    Ok(if is_symlink {
                        ::djg_l10n::t!("已移除软链接「{slug}」"; slug: slug)
                    } else if pruned > 0 {
                        ::djg_l10n::t!("已删除「{slug}」，并清理了 {n} 个失效软链接"; slug: slug, n: pruned)
                    } else {
                        ::djg_l10n::t!("已删除技能「{slug}」"; slug: slug)
                    })
                });
            });
        });
    }

    // ---- 渲染入口 ----------------------------------------------------------------------------

    pub(super) fn skills_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let working = self.skills.working;
        let overview = self.skills.overview.clone();

        let actions = h_flex()
            .gap_2()
            .child(
                Button::new("skills-create")
                    .small()
                    .primary()
                    .icon(IconName::Plus)
                    .label(::djg_l10n::t!("新建技能"))
                    .disabled(working || overview.is_none())
                    .on_click({
                        let this = this.clone();
                        let model = self.model.clone();
                        let overview = overview.clone();
                        move |_, window, cx| {
                            if let Some(ov) = &overview {
                                let targets: Vec<(String, PathBuf)> = ov
                                    .dirs
                                    .iter()
                                    .filter(|d| d.sync_enabled && !d.is_hub && d.kind != DirKind::Project)
                                    .map(|d| (d.label.clone(), d.path.clone()))
                                    .collect();
                                open_create_skill_dialog(
                                    model.clone(),
                                    this.clone(),
                                    ov.hub_dir.clone(),
                                    targets,
                                    window,
                                    cx,
                                );
                            }
                        }
                    }),
            )
            .child(
                Button::new("skills-refresh")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(::djg_l10n::t!("重新扫描"))
                    .disabled(working)
                    .on_click({
                        let this = this.clone();
                        move |_, window, cx| this.update(cx, |this, cx| this.refresh_skills(window, cx))
                    }),
            );

        let head = section(
            ::djg_l10n::t!("技能管理"),
            ::djg_l10n::t!("搜索并管理本机常见 AI 工具的技能目录，通过统一目录软链接保持各工具技能一致。"),
            actions,
            cx,
        );

        let Some(overview) = overview else {
            return v_flex()
                .gap_4()
                .child(head)
                .child(card(cx).child(note(::djg_l10n::t!("正在扫描本机技能目录…"), cx)))
                .into_any_element();
        };

        let non_builtin_count = overview.skills.iter().filter(|s| !s.builtin).count();
        let detected_dir_count = overview.dirs.iter().filter(|d| d.detected && d.kind != DirKind::Project).count();
        let pending_count = overview.sync_plan.actions.len();
        let conflict_count = overview.sync_plan.conflicts.len();

        let dir_tab_label = if pending_count > 0 || conflict_count > 0 {
            ::djg_l10n::t!(
                "目录与软链接同步（{dirs} · 待处理 {pending}）";
                dirs: detected_dir_count,
                pending: pending_count + conflict_count
            )
        } else {
            ::djg_l10n::t!("目录与软链接同步（{dirs}）"; dirs: detected_dir_count)
        };
        let switcher = Segmented::new(
            "skills-subview",
            [::djg_l10n::t!("技能清单（{n}）"; n: non_builtin_count), dir_tab_label],
            self.skills.view,
        )
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let ix = *ix;
                this.update(cx, |this, cx| {
                    this.skills.view = ix;
                    cx.notify();
                });
            }
        });

        let body = if self.skills.view == 0 {
            self.skills_list_view(&overview, cx)
        } else {
            self.skills_dirs_sync_view(&overview, cx)
        };

        v_flex().gap_4().child(head).child(h_flex().child(switcher)).child(body).into_any_element()
    }

    // ---- 子视图一：技能清单 --------------------------------------------------------------------

    fn skills_list_view(&mut self, overview: &Rc<SkillOverview>, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let working = self.skills.working;
        let plan = &overview.sync_plan;
        let pending = plan.actions.len();
        let conflicts = plan.conflicts.len();

        // 顶部同步状态条
        let banner = {
            let summary_text = if plan.active_target_count == 0 {
                ::djg_l10n::t!(
                    "统一目录：{hub} · 尚未勾选同步目标目录，切到「目录与软链接同步」可一键关联 Claude Code、Codex、Cursor 等目录。";
                    hub: kit::tilde(&overview.hub_dir)
                )
            } else if pending == 0 && conflicts == 0 {
                ::djg_l10n::t!(
                    "统一目录：{hub} · 已同步 {targets} 个目标目录（共 {links} 条有效软链接）。";
                    hub: kit::tilde(&overview.hub_dir),
                    targets: plan.active_target_count,
                    links: plan.already_synced
                )
            } else {
                ::djg_l10n::t!(
                    "统一目录：{hub} · {targets} 个目标目录有 {pending} 项待同步、{conflicts} 个冲突。";
                    hub: kit::tilde(&overview.hub_dir),
                    targets: plan.active_target_count,
                    pending: pending,
                    conflicts: conflicts
                )
            };
            card(cx).child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_2()
                            .items_center()
                            .child(if conflicts > 0 {
                                tag(Tone::Bad, ::djg_l10n::t!("有冲突"), cx)
                            } else if pending > 0 {
                                tag(Tone::Warn, ::djg_l10n::t!("待同步"), cx)
                            } else if plan.active_target_count > 0 {
                                tag(Tone::Good, ::djg_l10n::t!("已同步"), cx)
                            } else {
                                tag(Tone::Quiet, ::djg_l10n::t!("未配置同步"), cx)
                            })
                            .child(div().min_w_0().flex_1().text_sm().child(summary_text)),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .when(pending > 0, |row| {
                                let this = this.clone();
                                let ov = overview.clone();
                                row.child(
                                    Button::new("skills-quick-sync")
                                        .small()
                                        .primary()
                                        .label(::djg_l10n::t!("一键同步（{n}）"; n: pending))
                                        .disabled(working)
                                        .on_click(move |_, window, cx| {
                                            let ov = ov.clone();
                                            this.update(cx, |this, cx| this.trigger_execute_sync(ov, window, cx));
                                        }),
                                )
                            })
                            .child(
                                Button::new("skills-goto-sync")
                                    .small()
                                    .outline()
                                    .label(if plan.active_target_count == 0 {
                                        ::djg_l10n::t!("配置同步目录")
                                    } else {
                                        ::djg_l10n::t!("管理目录与同步")
                                    })
                                    .on_click({
                                        let this = this.clone();
                                        move |_, _, cx| {
                                            this.update(cx, |this, cx| {
                                                this.skills.view = 1;
                                                cx.notify();
                                            });
                                        }
                                    }),
                            ),
                    ),
            )
        };

        // 搜索栏 + 分类筛选 + 目录筛选
        let issue_count = overview.skills.iter().filter(|s| s.has_conflict || s.has_broken_link).count();
        let issue_label = if issue_count > 0 {
            ::djg_l10n::t!("异常 ({n})"; n: issue_count)
        } else {
            ::djg_l10n::t!("异常").to_string()
        };
        let filter_bar = Segmented::new(
            "skills-filter",
            [
                ::djg_l10n::t!("全部").to_string(),
                ::djg_l10n::t!("统一目录").to_string(),
                ::djg_l10n::t!("仅外部").to_string(),
                ::djg_l10n::t!("项目").to_string(),
                issue_label,
                ::djg_l10n::t!("内置").to_string(),
            ],
            self.skills.filter,
        )
        .compact()
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let ix = *ix;
                this.update(cx, |this, cx| {
                    this.skills.filter = ix;
                    cx.notify();
                });
            }
        });

        let dir_dropdown = {
            let current = self.skills.dir_filter.clone();
            let current_label = current
                .as_deref()
                .and_then(|id| overview.dirs.iter().find(|d| d.id == id))
                .map(|d| ::djg_l10n::t!("目录：{name}"; name: d.label))
                .unwrap_or_else(|| ::djg_l10n::t!("全部目录").to_string());
            let mut items: Vec<(String, bool, Pick)> = vec![(
                ::djg_l10n::t!("全部目录").to_string(),
                current.is_none(),
                Rc::new({
                    let this = this.clone();
                    move |_, cx| {
                        this.update(cx, |this, cx| {
                            this.skills.dir_filter = None;
                            cx.notify();
                        });
                    }
                }),
            )];
            for dir in overview.dirs.iter().filter(|d| d.exists && (d.skill_count > 0 || d.broken_link_count > 0)) {
                let dir_id = dir.id.clone();
                let this = this.clone();
                let label = format!("{} ({})", dir.label, dir.skill_count + dir.broken_link_count);
                let checked = current.as_deref() == Some(dir_id.as_str());
                items.push((
                    label,
                    checked,
                    Rc::new(move |_, cx| {
                        let dir_id = dir_id.clone();
                        this.update(cx, |this, cx| {
                            this.skills.dir_filter = Some(dir_id);
                            cx.notify();
                        });
                    }),
                ));
            }
            dropdown("skills-dir-filter", current_label, items)
        };

        let toolbar = v_flex()
            .gap_2p5()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w(px(240.)).child(Input::new(&self.skills.search_input).small()))
                    .child(dir_dropdown),
            )
            .child(h_flex().child(filter_bar));

        // 过滤后的技能列表
        let q = self.skills.query.trim().to_lowercase();
        let dir_filter = self.skills.dir_filter.as_deref();
        let filter = self.skills.filter;
        let filtered: Vec<&ManagedSkill> = overview
            .skills
            .iter()
            .filter(|s| match filter {
                1 => !s.builtin && !s.project && s.in_hub,
                2 => !s.builtin && !s.project && !s.in_hub,
                3 => s.project,
                4 => s.has_conflict || s.has_broken_link,
                5 => s.builtin,
                _ => true,
            })
            .filter(|s| match dir_filter {
                Some(id) => s.occurrences.iter().any(|o| o.dir_id == id),
                None => true,
            })
            .filter(|s| {
                if q.is_empty() {
                    return true;
                }
                s.name.to_lowercase().contains(&q)
                    || s.slug.to_lowercase().contains(&q)
                    || s.description.to_lowercase().contains(&q)
                    || s.occurrences.iter().any(|o| {
                        o.dir_label.to_lowercase().contains(&q)
                            || o.entry_path.to_string_lossy().to_lowercase().contains(&q)
                    })
            })
            .collect();

        let cards: Vec<AnyElement> =
            filtered.iter().enumerate().map(|(ix, skill)| self.skill_card(ix, skill, overview, cx)).collect();

        let defer_threshold = self.model.read(cx).core.config.get().skills.defer_threshold;
        let loading_card = {
            let segmented = Segmented::new(
                "skills-defer-mode",
                [::djg_l10n::t!("按需检索（推荐）"), ::djg_l10n::t!("全部列出")],
                if defer_threshold == Some(0) { 1 } else { 0 },
            )
            .compact()
            .on_select({
                let this = this.clone();
                move |ix, window, cx| {
                    let threshold = if *ix == 1 { Some(0) } else { None };
                    this.update(cx, |this, cx| {
                        this.edit(window, cx, move |c| c.skills.defer_threshold = threshold);
                        cx.notify();
                    });
                }
            });
            card(cx).child(setting_row(
                ::djg_l10n::t!("技能加载方式"),
                ::djg_l10n::t!(
                    "按需检索时，技能较多（默认超过 24 个或清单超 4000 字符）只内联项目技能，其余由 AI 通过 skill_search 按任务搜索后加载，节省上下文 Token；全部列出适合技能较少的场景。"
                ),
                segmented,
                cx,
            ))
        };

        v_flex()
            .gap_3()
            .child(banner)
            .child(loading_card)
            .child(toolbar)
            .children(cards)
            .when(filtered.is_empty(), |col| {
                col.child(card(cx).child(hint(::djg_l10n::t!("没有匹配当前搜索或筛选条件的技能。"), cx)))
            })
            .into_any_element()
    }

    fn skill_card(
        &mut self,
        ix: usize,
        skill: &ManagedSkill,
        overview: &Rc<SkillOverview>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let working = self.skills.working;
        let expanded = self.skills.expanded.contains(&skill.key);
        let hub_dir = overview.hub_dir.clone();
        let enabled_targets: Vec<(String, PathBuf)> = overview
            .dirs
            .iter()
            .filter(|d| d.sync_enabled && !d.is_hub && d.kind != DirKind::Project)
            .map(|d| (d.label.clone(), d.path.clone()))
            .collect();

        // 标题与状态标签
        let mut title_row = h_flex()
            .min_w_0()
            .flex_1()
            .gap_2()
            .items_center()
            .flex_wrap()
            .child(div().text_sm().font_semibold().child(skill.name.clone()))
            .when(skill.slug != skill.name && !skill.builtin, |row| {
                row.child(mono(skill.slug.clone(), cx).text_xs().text_color(theme.muted_foreground))
            })
            .child(if skill.builtin {
                tag(Tone::Good, ::djg_l10n::t!("内置"), cx)
            } else if skill.project {
                tag(Tone::Info, ::djg_l10n::t!("项目"), cx)
            } else if skill.in_hub {
                tag(Tone::Info, ::djg_l10n::t!("统一目录"), cx)
            } else {
                tag(Tone::Warn, ::djg_l10n::t!("仅外部"), cx)
            });

        if skill.has_conflict {
            title_row = title_row.child(tag(Tone::Bad, ::djg_l10n::t!("存在冲突"), cx));
        } else if skill.has_broken_link {
            title_row = title_row.child(tag(Tone::Bad, ::djg_l10n::t!("失效软链"), cx));
        } else if !skill.builtin && !skill.project && skill.in_hub && skill.total_sync_targets > 0 {
            let sync_tone = if skill.synced_targets == skill.total_sync_targets { Tone::Good } else { Tone::Warn };
            title_row = title_row.child(tag(
                sync_tone,
                ::djg_l10n::t!("软链 {synced}/{total}"; synced: skill.synced_targets, total: skill.total_sync_targets),
                cx,
            ));
        }
        if skill.disabled {
            title_row = title_row.child(tag(Tone::Quiet, ::djg_l10n::t!("已停用"), cx));
        }

        // 右侧快捷操作
        let adoptable_occ = (!skill.builtin && !skill.project && !skill.in_hub)
            .then(|| skill.occurrences.iter().find(|o| matches!(o.entry_kind, EntryKind::Directory)).cloned())
            .flatten();
        let can_quick_sync = !skill.builtin
            && !skill.project
            && skill.in_hub
            && skill.total_sync_targets > 0
            && skill.synced_targets < skill.total_sync_targets;

        let mut controls = h_flex().flex_shrink_0().gap_2().items_center();
        if let Some(occ) = adoptable_occ {
            let this = this.clone();
            let hub = hub_dir.clone();
            controls = controls.child(
                Button::new(("skill-adopt", ix))
                    .xsmall()
                    .outline()
                    .label(::djg_l10n::t!("归集到统一目录"))
                    .disabled(working)
                    .on_click(move |_, window, cx| {
                        let occ = occ.clone();
                        let hub = hub.clone();
                        this.update(cx, |this, cx| this.confirm_adopt_skill(&occ, hub, true, window, cx));
                    }),
            );
        } else if can_quick_sync {
            let this = this.clone();
            let hub = hub_dir.clone();
            let slug = skill.slug.clone();
            let targets = enabled_targets.clone();
            controls = controls.child(
                Button::new(("skill-sync-one", ix))
                    .xsmall()
                    .outline()
                    .label(::djg_l10n::t!("同步"))
                    .disabled(working)
                    .on_click(move |_, window, cx| {
                        let (hub, slug, targets) = (hub.clone(), slug.clone(), targets.clone());
                        this.update(cx, |this, cx| {
                            this.run_skill_job(window, cx, move || {
                                let report = skill_manager::sync_single_skill(&hub, &slug, &targets);
                                format_sync_report(&report)
                            });
                        });
                    }),
            );
        }

        let skill_for_expand = skill.clone();
        controls = controls
            .child(
                Button::new(("skill-expand", ix))
                    .xsmall()
                    .ghost()
                    .label(if expanded { ::djg_l10n::t!("收起") } else { ::djg_l10n::t!("详情") })
                    .on_click({
                        let this = this.clone();
                        move |_, window, cx| {
                            let s = skill_for_expand.clone();
                            this.update(cx, |this, cx| this.toggle_skill_expand(&s, window, cx));
                        }
                    }),
            )
            .child(Switch::new(("skill-enable", ix)).checked(!skill.disabled).on_change({
                let this = this.clone();
                let name = skill.name.clone();
                move |on, window, cx| {
                    let name = name.clone();
                    this.update(cx, |this, cx| this.toggle_skill_disabled(name, *on, window, cx));
                }
            }));

        // 出现目录芯片条
        let occ_chips = (!skill.occurrences.is_empty()).then(|| {
            h_flex().gap_1p5().flex_wrap().children(skill.occurrences.iter().map(|occ| {
                let (tone, kind_text) = match &occ.entry_kind {
                    EntryKind::Directory => {
                        if occ.dir_kind == DirKind::Hub {
                            (Tone::Info, ::djg_l10n::t!("源目录"))
                        } else if skill.in_hub {
                            (Tone::Bad, ::djg_l10n::t!("冲突实体"))
                        } else {
                            (Tone::Quiet, ::djg_l10n::t!("实体"))
                        }
                    }
                    EntryKind::Symlink { points_to_hub: true, .. } => (Tone::Good, ::djg_l10n::t!("软链")),
                    EntryKind::Symlink { points_to_hub: false, .. } => (Tone::Warn, ::djg_l10n::t!("他处软链")),
                    EntryKind::BrokenSymlink { .. } => (Tone::Bad, ::djg_l10n::t!("失效软链")),
                };
                tag(tone, format!("{} · {}", occ.dir_label, kind_text), cx)
            }))
        });

        let mut c = card(cx)
            .child(h_flex().gap_3().items_center().justify_between().child(title_row).child(controls))
            .when(!skill.description.is_empty(), |card| {
                card.child(div().text_sm().text_color(theme.foreground.opacity(0.85)).child(skill.description.clone()))
            })
            .when_some(occ_chips, |card, chips| card.child(chips));

        if expanded {
            c = c.child(self.skill_detail_drawer(ix, skill, overview, cx));
        }

        c.into_any_element()
    }

    fn skill_detail_drawer(
        &mut self,
        ix: usize,
        skill: &ManagedSkill,
        overview: &Rc<SkillOverview>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let working = self.skills.working;
        let hub_dir = overview.hub_dir.clone();
        let sync_target_paths: Vec<PathBuf> = overview
            .dirs
            .iter()
            .filter(|d| d.sync_enabled && !d.is_hub && d.kind != DirKind::Project)
            .map(|d| d.path.clone())
            .collect();

        // 1. 顶部文件操作栏（编辑 SKILL.md、在访达中显示、复制路径）
        let file_bar = skill.primary_skill_file.clone().map(|file| {
            let model = self.model.clone();
            let open_path = file.clone();
            let reveal_path = file.clone();
            let copy_path = kit::tilde(&file);
            h_flex()
                .gap_2()
                .items_center()
                .justify_between()
                .flex_wrap()
                .child(note(
                    ::djg_l10n::t!(
                        "{path} · 目录内 {n} 个文件";
                        path: kit::tilde(&file),
                        n: skill.file_count
                    ),
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(
                            Button::new(("skill-edit", ix))
                                .xsmall()
                                .outline()
                                .icon(IconName::Pencil)
                                .label(::djg_l10n::t!("编辑 SKILL.md"))
                                .on_click(move |_, window, cx| {
                                    let p = open_path.clone();
                                    model.update(cx, |m, cx| m.open_file(p, false, cx));
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new(("skill-reveal", ix))
                                .xsmall()
                                .outline()
                                .icon(IconName::FolderOpen)
                                .label(kit::reveal_label())
                                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
                        )
                        .child(
                            Button::new(("skill-copy", ix))
                                .xsmall()
                                .ghost()
                                .icon(IconName::Copy)
                                .tooltip(::djg_l10n::t!("复制路径"))
                                .on_click(move |_, window, cx| {
                                    kit::copy(window, cx, &copy_path, ::djg_l10n::t!("路径"));
                                }),
                        ),
                )
        });

        // 2. 各目录分布与单目录软链接控制
        let mut dir_rows: Vec<AnyElement> = Vec::new();
        for (oix, occ) in skill.occurrences.iter().enumerate() {
            let row_id = ix * 1000 + oix;
            let (tone, badge, link_note) = match &occ.entry_kind {
                EntryKind::Directory => {
                    if occ.dir_kind == DirKind::Hub {
                        (Tone::Info, ::djg_l10n::t!("统一目录实体"), None)
                    } else if skill.in_hub {
                        (Tone::Bad, ::djg_l10n::t!("实体冲突"), None)
                    } else {
                        (Tone::Quiet, ::djg_l10n::t!("实体目录"), None)
                    }
                }
                EntryKind::Symlink { target, points_to_hub: true, .. } => {
                    (Tone::Good, ::djg_l10n::t!("指向统一目录"), Some(format!("→ {}", kit::tilde(target))))
                }
                EntryKind::Symlink { target, points_to_hub: false, .. } => {
                    (Tone::Warn, ::djg_l10n::t!("指向他处"), Some(format!("→ {}", kit::tilde(target))))
                }
                EntryKind::BrokenSymlink { target, .. } => {
                    (Tone::Bad, ::djg_l10n::t!("失效软链"), Some(format!("✕ → {}", kit::tilde(target))))
                }
            };

            let mut row_actions = h_flex().flex_shrink_0().gap_1p5().items_center();

            // 按条目状态给出最安全直接的操作按钮
            match &occ.entry_kind {
                EntryKind::Directory if occ.dir_kind != DirKind::Hub && !skill.in_hub && !skill.project => {
                    let this_mv = this.clone();
                    let this_cp = this.clone();
                    let occ_mv = occ.clone();
                    let occ_cp = occ.clone();
                    let hub_mv = hub_dir.clone();
                    let hub_cp = hub_dir.clone();
                    row_actions = row_actions
                        .child(
                            Button::new(("occ-mv", row_id))
                                .xsmall()
                                .outline()
                                .label(::djg_l10n::t!("移入并建软链"))
                                .disabled(working)
                                .on_click(move |_, window, cx| {
                                    this_mv.update(cx, |this, cx| {
                                        this.confirm_adopt_skill(&occ_mv, hub_mv.clone(), true, window, cx)
                                    });
                                }),
                        )
                        .child(
                            Button::new(("occ-cp", row_id))
                                .xsmall()
                                .ghost()
                                .label(::djg_l10n::t!("复制进统一目录"))
                                .disabled(working)
                                .on_click(move |_, window, cx| {
                                    this_cp.update(cx, |this, cx| {
                                        this.confirm_adopt_skill(&occ_cp, hub_cp.clone(), false, window, cx)
                                    });
                                }),
                        );
                }
                EntryKind::Directory if occ.dir_kind != DirKind::Hub && skill.in_hub && !skill.project => {
                    if let Some(hub_entry) = &skill.hub_entry {
                        let conflict = SyncConflict {
                            slug: skill.slug.clone(),
                            path: occ.entry_path.clone(),
                            dir_label: occ.dir_label.clone(),
                            hub_path: hub_entry.clone(),
                            reason: ConflictReason::BothRealDirs,
                        };
                        let c1 = conflict.clone();
                        let c2 = conflict;
                        let this1 = this.clone();
                        let this2 = this.clone();
                        row_actions = row_actions
                            .child(
                                Button::new(("occ-use-hub", row_id))
                                    .xsmall()
                                    .outline()
                                    .label(::djg_l10n::t!("改用统一目录"))
                                    .disabled(working)
                                    .on_click(move |_, window, cx| {
                                        let c1 = c1.clone();
                                        this1.update(cx, |this, cx| {
                                            this.confirm_resolve_conflict(c1, ConflictResolution::UseHub, window, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("occ-use-ext", row_id))
                                    .xsmall()
                                    .ghost()
                                    .label(::djg_l10n::t!("覆盖统一目录"))
                                    .disabled(working)
                                    .on_click(move |_, window, cx| {
                                        let c2 = c2.clone();
                                        this2.update(cx, |this, cx| {
                                            this.confirm_resolve_conflict(
                                                c2,
                                                ConflictResolution::UseExternal,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            );
                    }
                }
                EntryKind::Symlink { points_to_hub: false, .. } | EntryKind::BrokenSymlink { .. }
                    if skill.in_hub && occ.dir_kind != DirKind::Hub =>
                {
                    let this_fix = this.clone();
                    let hub = hub_dir.clone();
                    let slug = skill.slug.clone();
                    let target_dir = occ.dir_path.clone();
                    row_actions = row_actions.child(
                        Button::new(("occ-fix", row_id))
                            .xsmall()
                            .outline()
                            .label(::djg_l10n::t!("指向统一目录"))
                            .disabled(working)
                            .on_click(move |_, window, cx| {
                                let (hub, slug, target_dir) = (hub.clone(), slug.clone(), target_dir.clone());
                                this_fix.update(cx, |this, cx| {
                                    this.run_skill_job(window, cx, move || {
                                        skill_manager::toggle_skill_link(&hub, &slug, &target_dir, true)?;
                                        Ok(::djg_l10n::t!("已更新「{slug}」软链接"; slug: slug))
                                    });
                                });
                            }),
                    );
                }
                _ => {}
            }

            let reveal_p = occ.entry_path.clone();
            let occ_del = occ.clone();
            let hub_del = hub_dir.clone();
            let targets_del = sync_target_paths.clone();
            let this_del = this.clone();
            row_actions = row_actions
                .child(
                    Button::new(("occ-open", row_id))
                        .xsmall()
                        .ghost()
                        .icon(IconName::FolderOpen)
                        .tooltip(kit::reveal_label())
                        .on_click(move |_, _, cx| cx.reveal_path(&reveal_p)),
                )
                .child(
                    Button::new(("occ-del", row_id))
                        .xsmall()
                        .ghost()
                        .icon(IconName::Trash)
                        .tooltip(if matches!(occ.entry_kind, EntryKind::Directory) {
                            ::djg_l10n::t!("删除目录")
                        } else {
                            ::djg_l10n::t!("移除软链接")
                        })
                        .disabled(working)
                        .on_click(move |_, window, cx| {
                            this_del.update(cx, |this, cx| {
                                this.confirm_delete_occurrence(
                                    &occ_del,
                                    hub_del.clone(),
                                    targets_del.clone(),
                                    window,
                                    cx,
                                )
                            });
                        }),
                );

            dir_rows.push(
                h_flex()
                    .gap_2()
                    .py_1p5()
                    .items_center()
                    .justify_between()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_xs().font_medium().child(occ.dir_label.clone()))
                                    .child(tag(tone, badge, cx))
                                    .child(
                                        mono(kit::tilde(&occ.entry_path), cx)
                                            .text_xs()
                                            .text_color(theme.muted_foreground),
                                    ),
                            )
                            .when_some(link_note, |col, txt| col.child(note(txt, cx))),
                    )
                    .child(row_actions)
                    .into_any_element(),
            );
        }

        // 对于已在统一目录的全局技能，补充列出「已启用同步但尚未建立软链」的目标目录，方便单点创建软链
        if skill.in_hub && !skill.project && !skill.builtin {
            let present_dirs: HashSet<PathBuf> =
                skill.occurrences.iter().map(|o| skill_manager::normalize_best_effort(&o.dir_path)).collect();
            for (tix, dir) in
                overview.dirs.iter().filter(|d| d.sync_enabled && !d.is_hub && d.kind != DirKind::Project).enumerate()
            {
                if present_dirs.contains(&skill_manager::normalize_best_effort(&dir.path)) {
                    continue;
                }
                let this_link = this.clone();
                let hub = hub_dir.clone();
                let slug = skill.slug.clone();
                let target_dir = dir.path.clone();
                let dir_label = dir.label.clone();
                dir_rows.push(
                    h_flex()
                        .gap_2()
                        .py_1p5()
                        .items_center()
                        .justify_between()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(
                            h_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_2()
                                .items_center()
                                .child(div().text_xs().font_medium().child(dir.label.clone()))
                                .child(tag(Tone::Quiet, ::djg_l10n::t!("尚未软链"), cx))
                                .child(mono(kit::tilde(&dir.path), cx).text_xs().text_color(theme.muted_foreground)),
                        )
                        .child(
                            Button::new(("occ-link", ix * 1000 + 500 + tix))
                                .xsmall()
                                .outline()
                                .label(::djg_l10n::t!("创建软链"))
                                .disabled(working)
                                .on_click(move |_, window, cx| {
                                    let (hub, slug, target_dir, dir_label) =
                                        (hub.clone(), slug.clone(), target_dir.clone(), dir_label.clone());
                                    this_link.update(cx, |this, cx| {
                                        this.run_skill_job(window, cx, move || {
                                            skill_manager::toggle_skill_link(&hub, &slug, &target_dir, true)?;
                                            Ok(::djg_l10n::t!(
                                                "已在 {dir} 创建「{slug}」软链接";
                                                dir: dir_label, slug: slug
                                            ))
                                        });
                                    });
                                }),
                        )
                        .into_any_element(),
                );
            }
        }

        // 3. SKILL.md 预览区
        let preview_box = match self.skills.previews.get(&skill.key) {
            Some(Ok(text)) => div()
                .id(("skill-preview", ix))
                .max_h(px(260.))
                .overflow_y_scrollbar()
                .p_3()
                .rounded(px(8.))
                .bg(theme.muted.opacity(0.45))
                .border_1()
                .border_color(theme.border.opacity(0.7))
                .child(mono(text.clone(), cx).text_xs().text_color(theme.foreground.opacity(0.9)))
                .into_any_element(),
            Some(Err(err)) => note(err.clone(), cx).into_any_element(),
            None if skill.primary_skill_file.is_some() || skill.builtin_body.is_some() => {
                note(::djg_l10n::t!("正在读取内容…"), cx).into_any_element()
            }
            None => note(::djg_l10n::t!("无法预览内容（软链接已失效）。"), cx).into_any_element(),
        };

        v_flex()
            .gap_2p5()
            .pt_2()
            .border_t_1()
            .border_color(theme.border)
            .when_some(file_bar, |col, bar| col.child(bar))
            .when(!dir_rows.is_empty(), |col| {
                col.child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child(::djg_l10n::t!("所在目录与软链接状态")),
                        )
                        .children(dir_rows),
                )
            })
            .child(
                v_flex()
                    .gap_1()
                    .child(div().text_xs().font_semibold().text_color(theme.muted_foreground).child("SKILL.md"))
                    .child(preview_box),
            )
            .into_any_element()
    }

    // ---- 子视图二：目录与软链接同步 --------------------------------------------------------------

    fn skills_dirs_sync_view(&mut self, overview: &Rc<SkillOverview>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let working = self.skills.working;
        let settings = self.model.read(cx).core.config.get().skills.clone();
        let default_hub = self.model.read(cx).core.paths.skills_dir();
        let is_default_hub = skill_manager::same_path(&overview.hub_dir, &default_hub);
        let agents_hub = dirs::home_dir().map(|h| h.join(".agents/skills"));
        let is_agents_hub = agents_hub.as_ref().is_some_and(|p| skill_manager::same_path(&overview.hub_dir, p));

        // 1. 统一技能目录卡片
        let hub_reveal = overview.hub_dir.clone();
        let hub_card = card(cx)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("统一技能目录（软链接源目录）")))
                            .child(note(
                                ::djg_l10n::t!("所有参与同步的 AI 工具目录都会通过目录软链接指向这里，维护一份技能即可全局生效。"),
                                cx,
                            )),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .child(
                                Button::new("skills-pick-hub")
                                    .small()
                                    .outline()
                                    .label(::djg_l10n::t!("更改目录…"))
                                    .disabled(working)
                                    .on_click({
                                        let this = this.clone();
                                        move |_, window, cx| {
                                            this.update(cx, |this, cx| this.pick_hub_dir(window, cx));
                                        }
                                    }),
                            )
                            .when(!is_agents_hub && agents_hub.is_some(), |row| {
                                let this = this.clone();
                                let agents = agents_hub.clone().unwrap();
                                row.child(
                                    Button::new("skills-hub-agents")
                                        .small()
                                        .ghost()
                                        .label(::djg_l10n::t!("设为 ~/.agents/skills"))
                                        .disabled(working)
                                        .on_click(move |_, window, cx| {
                                            let agents = agents.clone();
                                            this.update(cx, |this, cx| this.set_hub_dir(Some(agents), window, cx));
                                        }),
                                )
                            })
                            .when(!is_default_hub, |row| {
                                let this = this.clone();
                                row.child(
                                    Button::new("skills-hub-default")
                                        .small()
                                        .ghost()
                                        .label(::djg_l10n::t!("恢复默认"))
                                        .disabled(working)
                                        .on_click(move |_, window, cx| {
                                            this.update(cx, |this, cx| this.set_hub_dir(None, window, cx));
                                        }),
                                )
                            })
                            .child(
                                Button::new("skills-reveal-hub")
                                    .small()
                                    .ghost()
                                    .icon(IconName::FolderOpen)
                                    .tooltip(kit::reveal_label())
                                    .on_click(move |_, _, cx| {
                                        let _ = std::fs::create_dir_all(&hub_reveal);
                                        cx.reveal_path(&hub_reveal);
                                    }),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .rounded(px(8.))
                    .bg(theme.muted.opacity(0.45))
                    .items_center()
                    .justify_between()
                    .child(mono(kit::tilde(&overview.hub_dir), cx))
                    .child(tag(
                        if overview.hub_dir.is_dir() { Tone::Good } else { Tone::Quiet },
                        if overview.hub_dir.is_dir() {
                            ::djg_l10n::t!("目录已存在")
                        } else {
                            ::djg_l10n::t!("同步时自动创建")
                        },
                        cx,
                    )),
            )
            .child(setting_row(
                ::djg_l10n::t!("同步时自动归集外部实体技能"),
                ::djg_l10n::t!(
                    "开启后，已勾选的目标目录中尚未进入统一目录的实体技能会被移入统一目录，并在原位置建回软链接；关闭则仅从统一目录单向分发。"
                ),
                Switch::new("skills-collect-hub").checked(settings.collect_to_hub).on_change({
                    let this = this.clone();
                    move |on, window, cx| {
                        let on = *on;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.skills.collect_to_hub = on);
                            this.refresh_skills(window, cx);
                        });
                    }
                }),
                cx,
            ))
            .child(note(
                ::djg_l10n::t!("安全保障：同名实体目录冲突绝不静默覆盖；不含 SKILL.md 的文件与无关软链接不会被改动。"),
                cx,
            ));

        // 2. 同步预览与执行卡片
        let plan = &overview.sync_plan;
        let sync_card = {
            let pending = plan.actions.len();
            let migrate = plan.migrate_count();
            let create = plan.create_count();
            let repair = plan.repair_or_relink_count();
            let prune = plan.prune_count();
            let conflicts = plan.conflicts.len();
            let show_details = self.skills.show_plan_details;

            let mut badges = h_flex()
                .gap_2()
                .flex_wrap()
                .child(tag(Tone::Quiet, ::djg_l10n::t!("目标目录 {n}"; n: plan.active_target_count), cx))
                .child(tag(Tone::Good, ::djg_l10n::t!("已同步 {n}"; n: plan.already_synced), cx));
            if migrate > 0 {
                badges = badges.child(tag(Tone::Info, ::djg_l10n::t!("待归集 {n}"; n: migrate), cx));
            }
            if create > 0 {
                badges = badges.child(tag(Tone::Info, ::djg_l10n::t!("新建软链 {n}"; n: create), cx));
            }
            if repair > 0 {
                badges = badges.child(tag(Tone::Warn, ::djg_l10n::t!("修复/更新 {n}"; n: repair), cx));
            }
            if prune > 0 {
                badges = badges.child(tag(Tone::Warn, ::djg_l10n::t!("清理失效 {n}"; n: prune), cx));
            }
            if conflicts > 0 {
                badges = badges.child(tag(Tone::Bad, ::djg_l10n::t!("跳过冲突 {n}"; n: conflicts), cx));
            }

            let mut c = card(cx)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_0p5()
                                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("软链接同步预览")))
                                .child(note(
                                    if plan.active_target_count == 0 {
                                        ::djg_l10n::t!("请在下方目录清单中开启至少一个同步目标目录。")
                                    } else if pending == 0 && conflicts == 0 {
                                        ::djg_l10n::t!("当前所有已启用目标目录均与统一目录保持一致。")
                                    } else {
                                        ::djg_l10n::t!("执行同步前可展开明细核对每条软链接的源路径与目标路径。")
                                    },
                                    cx,
                                )),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_2()
                                .when(pending > 0, |row| {
                                    let this = this.clone();
                                    row.child(
                                        Button::new("skills-toggle-plan")
                                            .small()
                                            .outline()
                                            .label(if show_details {
                                                ::djg_l10n::t!("收起明细").to_string()
                                            } else {
                                                ::djg_l10n::t!("查看明细（{n}）"; n: pending)
                                            })
                                            .on_click(move |_, _, cx| {
                                                this.update(cx, |this, cx| {
                                                    this.skills.show_plan_details = !this.skills.show_plan_details;
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                })
                                .child(
                                    Button::new("skills-run-sync")
                                        .small()
                                        .primary()
                                        .label(::djg_l10n::t!("执行软链接同步"))
                                        .disabled(working || pending == 0)
                                        .on_click({
                                            let this = this.clone();
                                            let ov = overview.clone();
                                            move |_, window, cx| {
                                                let ov = ov.clone();
                                                this.update(cx, |this, cx| this.trigger_execute_sync(ov, window, cx));
                                            }
                                        }),
                                ),
                        ),
                )
                .child(badges);

            if show_details && !plan.actions.is_empty() {
                c = c.child(
                    div()
                        .id("skills-plan-list")
                        .max_h(px(260.))
                        .overflow_y_scrollbar()
                        .p_2()
                        .rounded(px(8.))
                        .bg(theme.muted.opacity(0.35))
                        .child(v_flex().gap_1p5().children(plan.actions.iter().map(|action| {
                            let (tone, kind_label, detail) = match action {
                                SyncAction::MigrateToHub { slug, from, hub_dest, source_label } => (
                                    Tone::Info,
                                    ::djg_l10n::t!("归集"),
                                    format!("{slug} ({source_label}): {} → {}", kit::tilde(from), kit::tilde(hub_dest)),
                                ),
                                SyncAction::CreateSymlink { slug, link, target, dir_label } => (
                                    Tone::Good,
                                    ::djg_l10n::t!("新建软链"),
                                    format!("{slug} ({dir_label}): {} → {}", kit::tilde(link), kit::tilde(target)),
                                ),
                                SyncAction::RepairSymlink { slug, link, target, dir_label, .. } => (
                                    Tone::Warn,
                                    ::djg_l10n::t!("修复软链"),
                                    format!("{slug} ({dir_label}): {} → {}", kit::tilde(link), kit::tilde(target)),
                                ),
                                SyncAction::RelinkSymlink { slug, link, target, dir_label, .. } => (
                                    Tone::Warn,
                                    ::djg_l10n::t!("更新软链"),
                                    format!("{slug} ({dir_label}): {} → {}", kit::tilde(link), kit::tilde(target)),
                                ),
                                SyncAction::PruneBrokenHubLink { slug, link, dir_label, .. } => (
                                    Tone::Warn,
                                    ::djg_l10n::t!("清理失效"),
                                    format!("{slug} ({dir_label}): {}", kit::tilde(link)),
                                ),
                            };
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(tag(tone, kind_label, cx))
                                .child(mono(detail, cx).text_xs())
                        }))),
                );
            }
            c
        };

        // 3. 冲突列表卡片（仅存在冲突时显示）
        let conflicts_card = (!plan.conflicts.is_empty()).then(|| {
            card(cx)
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("需要手动处理的冲突")))
                .child(note(
                    ::djg_l10n::t!("为避免覆盖未同步的修改，以下目录已自动跳过；你可以对比后决定保留哪一份。"),
                    cx,
                ))
                .children(plan.conflicts.iter().enumerate().map(|(cix, conflict)| {
                    let reason_text = match conflict.reason {
                        ConflictReason::BothRealDirs => ::djg_l10n::t!("统一目录与目标目录各有同名实体目录"),
                        ConflictReason::MultipleExternalRealDirs => {
                            ::djg_l10n::t!("多个外部目录均有同名实体目录，请在「技能清单」中选定一份移入统一目录")
                        }
                        ConflictReason::NonDirEntry => ::djg_l10n::t!("目标路径存在同名普通文件，无法创建目录软链"),
                        ConflictReason::NestedWithHub => {
                            ::djg_l10n::t!("该目录与统一目录存在父子嵌套，已跳过以防循环软链")
                        }
                        ConflictReason::HubSymlinkLoop => {
                            ::djg_l10n::t!("统一目录中的同名条目是软链接且指回该位置，已跳过以防循环软链")
                        }
                    };
                    let mut row_actions = h_flex().flex_shrink_0().gap_1p5().items_center();
                    if conflict.reason == ConflictReason::BothRealDirs {
                        let c1 = conflict.clone();
                        let c2 = conflict.clone();
                        let this1 = this.clone();
                        let this2 = this.clone();
                        row_actions = row_actions
                            .child(
                                Button::new(("conflict-hub", cix))
                                    .xsmall()
                                    .outline()
                                    .label(::djg_l10n::t!("保留统一目录"))
                                    .disabled(working)
                                    .on_click(move |_, window, cx| {
                                        let c1 = c1.clone();
                                        this1.update(cx, |this, cx| {
                                            this.confirm_resolve_conflict(c1, ConflictResolution::UseHub, window, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new(("conflict-ext", cix))
                                    .xsmall()
                                    .ghost()
                                    .label(::djg_l10n::t!("保留外部目录"))
                                    .disabled(working)
                                    .on_click(move |_, window, cx| {
                                        let c2 = c2.clone();
                                        this2.update(cx, |this, cx| {
                                            this.confirm_resolve_conflict(
                                                c2,
                                                ConflictResolution::UseExternal,
                                                window,
                                                cx,
                                            )
                                        });
                                    }),
                            );
                    }
                    let reveal_ext = conflict.path.clone();
                    row_actions = row_actions.child(
                        Button::new(("conflict-open", cix))
                            .xsmall()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .tooltip(kit::reveal_label())
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal_ext)),
                    );

                    h_flex()
                        .gap_3()
                        .py_2()
                        .items_center()
                        .justify_between()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(tag(Tone::Bad, conflict.dir_label.clone(), cx))
                                        .child(div().text_sm().font_medium().child(conflict.slug.clone())),
                                )
                                .child(note(reason_text, cx))
                                .child(
                                    mono(kit::tilde(&conflict.path), cx).text_xs().text_color(theme.muted_foreground),
                                ),
                        )
                        .child(row_actions)
                }))
        });

        // 4. 本机 AI 工具技能目录清单
        let global_dirs: Vec<&ManagedDir> = overview.dirs.iter().filter(|d| d.kind != DirKind::Project).collect();
        let undetected_count = global_dirs.iter().filter(|d| !d.detected && !d.sync_enabled && !d.load_enabled).count();
        let show_undetected = self.skills.show_undetected;
        let visible_dirs: Vec<&ManagedDir> = global_dirs
            .iter()
            .copied()
            .filter(|d| show_undetected || d.detected || d.sync_enabled || d.load_enabled)
            .collect();

        let dirs_card = card(cx)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("本机常见技能目录")))
                            .child(note(
                                ::djg_l10n::t!(
                                    "开启「软链同步」后，该目录会与统一目录保持同步；开启「大结果加载」可让大结果直接读取该目录的技能。"
                                ),
                                cx,
                            )),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .when(undetected_count > 0, |row| {
                                let this = this.clone();
                                row.child(
                                    Button::new("skills-toggle-undetected")
                                        .small()
                                        .ghost()
                                        .label(if show_undetected {
                                            ::djg_l10n::t!("隐藏未检测工具").to_string()
                                        } else {
                                            ::djg_l10n::t!("显示未检测工具（{n}）"; n: undetected_count)
                                        })
                                        .on_click(move |_, _, cx| {
                                            this.update(cx, |this, cx| {
                                                this.skills.show_undetected = !this.skills.show_undetected;
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new("skills-add-custom-dir")
                                    .small()
                                    .outline()
                                    .icon(IconName::FolderPlus)
                                    .label(::djg_l10n::t!("添加自定义目录…"))
                                    .disabled(working)
                                    .on_click({
                                        let this = this.clone();
                                        move |_, window, cx| {
                                            this.update(cx, |this, cx| this.pick_custom_skill_dir(window, cx));
                                        }
                                    }),
                            ),
                    ),
            )
            .children(visible_dirs.iter().enumerate().map(|(dix, dir)| self.managed_dir_row(dix, dir, cx)));

        // 5. 当前工作区项目技能目录（若存在）
        let project_dirs: Vec<&ManagedDir> = overview.dirs.iter().filter(|d| d.kind == DirKind::Project).collect();
        let project_card = (!project_dirs.is_empty()).then(|| {
            card(cx)
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("当前工作区的项目技能目录")))
                .child(note(
                    ::djg_l10n::t!("项目级技能仅对当前项目生效，优先级高于全局技能，不参与全局软链接同步。"),
                    cx,
                ))
                .children(project_dirs.iter().enumerate().map(|(pix, dir)| {
                    let reveal_path = dir.path.clone();
                    h_flex()
                        .gap_3()
                        .py_2()
                        .items_center()
                        .justify_between()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(
                            v_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().text_sm().font_medium().child(dir.label.clone()))
                                        .child(tag(Tone::Info, ::djg_l10n::t!("{n} 个技能"; n: dir.skill_count), cx))
                                        .when(dir.default_loaded, |row| {
                                            row.child(tag(Tone::Quiet, ::djg_l10n::t!("默认加载"), cx))
                                        })
                                        .when(!dir.default_loaded, |row| {
                                            row.child(tag(Tone::Quiet, ::djg_l10n::t!("未自动加载（仅供管理）"), cx))
                                        }),
                                )
                                .child(mono(kit::tilde(&dir.path), cx).text_xs().text_color(theme.muted_foreground)),
                        )
                        .child(
                            Button::new(("proj-dir-open", pix))
                                .xsmall()
                                .ghost()
                                .icon(IconName::FolderOpen)
                                .tooltip(kit::reveal_label())
                                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
                        )
                }))
        });

        v_flex()
            .gap_4()
            .child(hub_card)
            .child(sync_card)
            .when_some(conflicts_card, |col, c| col.child(c))
            .child(dirs_card)
            .when_some(project_card, |col, c| col.child(c))
            .into_any_element()
    }

    fn managed_dir_row(&self, dix: usize, dir: &ManagedDir, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let working = self.skills.working;
        let path_for_sync = dir.path.clone();
        let path_for_load = dir.path.clone();
        let path_for_hub = dir.path.clone();
        let path_for_open = dir.path.clone();
        let path_for_remove = dir.path.clone();

        let mut tags =
            h_flex().gap_1p5().items_center().flex_wrap().child(div().text_sm().font_medium().child(dir.label.clone()));
        if dir.is_hub {
            tags = tags.child(tag(Tone::Info, ::djg_l10n::t!("统一目录"), cx));
        } else if dir.kind == DirKind::Custom {
            tags = tags.child(tag(Tone::Quiet, ::djg_l10n::t!("自定义"), cx));
        }
        if dir.exists {
            tags = tags.child(tag(
                if dir.skill_count > 0 { Tone::Good } else { Tone::Quiet },
                ::djg_l10n::t!("{n} 个技能"; n: dir.skill_count),
                cx,
            ));
            if dir.linked_count > 0 && !dir.is_hub {
                tags = tags.child(tag(Tone::Info, ::djg_l10n::t!("{n} 条软链"; n: dir.linked_count), cx));
            }
        } else if dir.detected {
            tags = tags.child(tag(Tone::Quiet, ::djg_l10n::t!("已检测到工具（尚未建目录）"), cx));
        } else {
            tags = tags.child(tag(Tone::Quiet, ::djg_l10n::t!("未检测到"), cx));
        }
        if dir.broken_link_count > 0 {
            tags = tags.child(tag(Tone::Bad, ::djg_l10n::t!("{n} 条失效软链"; n: dir.broken_link_count), cx));
        }

        let mut right = h_flex().flex_shrink_0().gap_3().items_center();

        if dir.is_hub {
            right = right.child(note(::djg_l10n::t!("作为软链接源目录"), cx));
        } else {
            // 软链接同步开关
            right = right.child(h_flex().gap_1p5().items_center().child(note(::djg_l10n::t!("软链同步"), cx)).child(
                Switch::new(("dir-sync", dix)).checked(dir.sync_enabled).on_change({
                    let this = this.clone();
                    move |on, window, cx| {
                        let p = path_for_sync.clone();
                        this.update(cx, |this, cx| this.toggle_dir_sync(p, *on, window, cx));
                    }
                }),
            ));
            // 大结果直接加载开关（默认已加载的目录显示标签）
            if dir.default_loaded {
                right = right.child(tag(Tone::Quiet, ::djg_l10n::t!("默认加载"), cx));
            } else {
                right =
                    right.child(h_flex().gap_1p5().items_center().child(note(::djg_l10n::t!("大结果加载"), cx)).child(
                        Switch::new(("dir-load", dix)).checked(dir.load_enabled).on_change({
                            let this = this.clone();
                            move |on, window, cx| {
                                let p = path_for_load.clone();
                                this.update(cx, |this, cx| this.toggle_dir_load(p, *on, window, cx));
                            }
                        }),
                    ));
            }
            // 设为统一目录
            right = right.child(
                Button::new(("dir-make-hub", dix))
                    .xsmall()
                    .ghost()
                    .label(::djg_l10n::t!("设为统一目录"))
                    .disabled(working)
                    .on_click({
                        let this = this.clone();
                        move |_, window, cx| {
                            let p = path_for_hub.clone();
                            this.update(cx, |this, cx| this.set_hub_dir(Some(p), window, cx));
                        }
                    }),
            );
        }

        if dir.exists {
            right = right.child(
                Button::new(("dir-open", dix))
                    .xsmall()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .tooltip(kit::reveal_label())
                    .on_click(move |_, _, cx| cx.reveal_path(&path_for_open)),
            );
        }
        if dir.kind == DirKind::Custom {
            right = right.child(
                Button::new(("dir-remove", dix))
                    .xsmall()
                    .ghost()
                    .icon(IconName::Trash)
                    .tooltip(::djg_l10n::t!("移除自定义目录"))
                    .disabled(working)
                    .on_click({
                        let this = this.clone();
                        move |_, window, cx| {
                            let p = path_for_remove.clone();
                            this.update(cx, |this, cx| this.remove_custom_skill_dir(p, window, cx));
                        }
                    }),
            );
        }

        h_flex()
            .gap_3()
            .py_2p5()
            .items_center()
            .justify_between()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(tags)
                    .child(mono(kit::tilde(&dir.path), cx).text_xs().text_color(theme.muted_foreground)),
            )
            .child(right)
            .into_any_element()
    }
}

fn format_sync_report(report: &SyncReport) -> Result<String, String> {
    if !report.errors.is_empty() && report.total_applied() == 0 {
        return Err(report.errors.join("\n"));
    }
    if report.total_applied() == 0 && report.skipped_conflicts > 0 {
        return Err(
            ::djg_l10n::t!("未做任何更改：{n} 项同名冲突或路径冲突已跳过，请先在冲突列表中手动处理。"; n: report.skipped_conflicts),
        );
    }
    let mut parts = Vec::new();
    if report.migrated > 0 {
        parts.push(::djg_l10n::t!("归集 {n} 个"; n: report.migrated));
    }
    if report.created > 0 {
        parts.push(::djg_l10n::t!("新建软链 {n} 个"; n: report.created));
    }
    if report.repaired + report.relinked > 0 {
        parts.push(::djg_l10n::t!("修复/更新 {n} 个"; n: report.repaired + report.relinked));
    }
    if report.pruned > 0 {
        parts.push(::djg_l10n::t!("清理失效 {n} 个"; n: report.pruned));
    }
    if report.skipped_conflicts > 0 {
        parts.push(::djg_l10n::t!("跳过冲突 {n} 个"; n: report.skipped_conflicts));
    }
    if !report.errors.is_empty() {
        parts.push(::djg_l10n::t!("失败 {n} 项"; n: report.errors.len()));
    }
    if parts.is_empty() {
        Ok(::djg_l10n::t!("同步完成，没有需要修改的目录").to_string())
    } else {
        Ok(::djg_l10n::t!("同步完成：{summary}"; summary: parts.join(::djg_l10n::t!("、"))))
    }
}
