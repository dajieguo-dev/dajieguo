//! 技能管理与多目录软链接同步：
//!
//! 1. 搜索本机常见 AI 工具（macOS 优先兼顾跨平台）与当前工作区的技能目录；
//! 2. 以用户选定的「统一技能目录」（默认 `~/.dajieguo/skills`）作为唯一真实源，
//!    通过目录软链接把技能同步到所有启用的目标目录；
//! 3. 同步前提供完整预览（迁移归集、新建软链、修复/更新软链、清理失效软链、冲突跳过），
//!    绝不静默覆盖同名实体目录或改动非技能文件。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use crate::config::SkillsSettings;
use crate::paths::AppPaths;
use crate::shell_env;
use crate::skills::{builtin_skill_entries, split_frontmatter};

/// 预览 `SKILL.md` 时允许读取的最大字节数，避免超大文件卡顿界面。
const MAX_PREVIEW_BYTES: u64 = 512 * 1024;

/// 技能目录的来源类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirKind {
    /// 统一目录（软链接同步的源目录）。
    Hub,
    /// 当前工作区的项目技能目录（不参与全局软链接同步）。
    Project,
    /// 本机常见 AI 工具的全局技能目录。
    KnownTool,
    /// 用户手动添加的自定义技能目录。
    Custom,
}

/// 一个被纳入管理的技能目录。
#[derive(Clone, Debug)]
pub struct ManagedDir {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    pub kind: DirKind,
    /// 磁盘上该 skills 目录当前是否存在。
    pub exists: bool,
    /// 对应工具是否已检测到（skills 目录存在，或工具主目录 / macOS App 存在）。
    pub detected: bool,
    /// 是否是当前统一目录（Hub）。
    pub is_hub: bool,
    /// 是否启用软链接同步。
    pub sync_enabled: bool,
    /// 是否纳入大结果 Agent 的自动加载范围。
    pub load_enabled: bool,
    /// 是否属于大结果默认加载的目录。
    pub default_loaded: bool,
    /// 目录内有效技能数（不含损坏软链）。
    pub skill_count: usize,
    /// 目录内指向统一目录的有效软链接数。
    pub linked_count: usize,
    /// 目录内损坏的软链接数。
    pub broken_link_count: usize,
}

/// 目录内单条技能项的磁盘形态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// 实体目录（含 `SKILL.md`）。
    Directory,
    /// 有效软链接。
    Symlink { target: PathBuf, resolved: PathBuf, points_to_hub: bool },
    /// 失效软链接（目标不存在）。
    BrokenSymlink { target: PathBuf, points_to_hub: bool },
}

/// 某技能在单个目录中的出现记录。
#[derive(Clone, Debug)]
pub struct SkillOccurrence {
    pub dir_id: String,
    pub dir_label: String,
    pub dir_path: PathBuf,
    pub dir_kind: DirKind,
    /// 文件夹 / 软链接名（同步使用的唯一标识）。
    pub slug: String,
    /// 该条目的完整路径（`<dir_path>/<slug>`）。
    pub entry_path: PathBuf,
    /// `SKILL.md` 路径。
    pub skill_file: PathBuf,
    pub name: String,
    pub description: String,
    pub entry_kind: EntryKind,
    pub file_count: usize,
}

/// 按技能归并后的总览条目（同一技能跨多个目录通过软链接同步时合并展示）。
#[derive(Clone, Debug)]
pub struct ManagedSkill {
    pub key: String,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub builtin: bool,
    pub project: bool,
    pub disabled: bool,
    /// 是否已存在于统一目录中（且为有效技能）。
    pub in_hub: bool,
    /// 统一目录中的条目路径（当 `in_hub` 为 true 时有值）。
    pub hub_entry: Option<PathBuf>,
    /// 供预览/编辑的主 `SKILL.md` 路径。
    pub primary_skill_file: Option<PathBuf>,
    /// 内置技能的正文内容（仅 `builtin == true`）。
    pub builtin_body: Option<String>,
    pub occurrences: Vec<SkillOccurrence>,
    /// 在已启用的同步目标目录中，已有多少个通过软链正确指向统一目录。
    pub synced_targets: usize,
    /// 已启用的有效同步目标目录总数。
    pub total_sync_targets: usize,
    pub has_conflict: bool,
    pub has_broken_link: bool,
    pub file_count: usize,
}

/// 一次软链接同步将要执行的单个动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncAction {
    /// 把外部目标目录中的实体技能移入统一目录，并在原位置建回软链接。
    MigrateToHub { slug: String, from: PathBuf, hub_dest: PathBuf, source_label: String },
    /// 在目标目录创建指向统一目录的软链接。
    CreateSymlink { slug: String, link: PathBuf, target: PathBuf, dir_label: String },
    /// 修复失效软链接，使其指向统一目录。
    RepairSymlink { slug: String, link: PathBuf, old_target: PathBuf, target: PathBuf, dir_label: String },
    /// 将指向其他位置的软链接改为指向统一目录。
    RelinkSymlink { slug: String, link: PathBuf, old_target: PathBuf, target: PathBuf, dir_label: String },
    /// 清理指向统一目录但源技能已不存在的失效软链接。
    PruneBrokenHubLink { slug: String, link: PathBuf, old_target: PathBuf, dir_label: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictReason {
    /// 统一目录与目标目录各有同名实体目录，未自动覆盖。
    BothRealDirs,
    /// 多个外部目标目录各有同名实体目录且统一目录还没有，无法自动判断保留哪份。
    MultipleExternalRealDirs,
    /// 目标路径存在但既不是目录也不是软链接（例如普通文件）。
    NonDirEntry,
    /// 目标目录与统一目录存在父子嵌套关系，为避免循环软链接已跳过。
    NestedWithHub,
    /// 统一目录中的同名条目本身是软链接且指回目标目录，直接建链会形成循环。
    HubSymlinkLoop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncConflict {
    pub slug: String,
    pub path: PathBuf,
    pub dir_label: String,
    pub hub_path: PathBuf,
    pub reason: ConflictReason,
}

/// 同步预览计划。
#[derive(Clone, Debug, Default)]
pub struct SyncPlan {
    pub hub_dir: PathBuf,
    pub actions: Vec<SyncAction>,
    pub conflicts: Vec<SyncConflict>,
    pub already_synced: usize,
    pub active_target_count: usize,
}

impl SyncPlan {
    pub fn migrate_count(&self) -> usize {
        self.actions.iter().filter(|a| matches!(a, SyncAction::MigrateToHub { .. })).count()
    }

    pub fn create_count(&self) -> usize {
        self.actions.iter().filter(|a| matches!(a, SyncAction::CreateSymlink { .. })).count()
    }

    pub fn repair_or_relink_count(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| matches!(a, SyncAction::RepairSymlink { .. } | SyncAction::RelinkSymlink { .. }))
            .count()
    }

    pub fn prune_count(&self) -> usize {
        self.actions.iter().filter(|a| matches!(a, SyncAction::PruneBrokenHubLink { .. })).count()
    }
}

/// 执行同步后的统计报告。
#[derive(Clone, Debug, Default)]
pub struct SyncReport {
    pub migrated: usize,
    pub created: usize,
    pub repaired: usize,
    pub relinked: usize,
    pub pruned: usize,
    pub skipped_conflicts: usize,
    pub errors: Vec<String>,
}

impl SyncReport {
    pub fn total_applied(&self) -> usize {
        self.migrated + self.created + self.repaired + self.relinked + self.pruned
    }
}

/// 冲突解决方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictResolution {
    /// 保留统一目录版本：删除目标目录中的冲突实体目录，改建指向统一目录的软链接。
    UseHub,
    /// 保留外部目录版本：用目标目录中的实体目录替换统一目录版本，并在外部原位置建回软链接。
    UseExternal,
}

/// 技能管理页一次扫描得到的完整快照。
#[derive(Clone, Debug)]
pub struct SkillOverview {
    pub hub_dir: PathBuf,
    pub dirs: Vec<ManagedDir>,
    pub skills: Vec<ManagedSkill>,
    pub sync_plan: SyncPlan,
}

struct KnownDirSpec {
    id: &'static str,
    label: &'static str,
    path: PathBuf,
    probes: Vec<PathBuf>,
    default_loaded: bool,
}

/// 计算当前生效的统一技能目录（配置了 `hub_dir` 用配置值，否则回退 `paths.skills_dir()`）。
pub fn effective_hub_dir(paths: &AppPaths, settings: &SkillsSettings) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    effective_hub_dir_with(paths, settings, &home)
}

pub fn effective_hub_dir_with(paths: &AppPaths, settings: &SkillsSettings, home: &Path) -> PathBuf {
    settings
        .hub_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| expand_path(raw, home))
        .unwrap_or_else(|| paths.skills_dir())
}

/// 把路径缩写为 `~` 开头，便于写进 `config.toml` 或展示给用户。
pub fn contract_tilde(path: &Path) -> String {
    match dirs::home_dir() {
        Some(home) => contract_tilde_with(path, &home),
        None => path.display().to_string(),
    }
}

pub fn contract_tilde_with(path: &Path, home: &Path) -> String {
    if same_path(path, home) {
        return "~".to_string();
    }
    if let Ok(rest) = path.strip_prefix(home) {
        return format!("~/{}", rest.display());
    }
    let norm = normalize_best_effort(path);
    let norm_home = normalize_best_effort(home);
    if let Ok(rest) = norm.strip_prefix(&norm_home) {
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

pub fn expand_path(raw: &str, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

/// 尽最大努力规范化路径：对最深已存在的祖先目录做 `canonicalize`（消除 macOS `/var` → `/private/var` 差异），
/// 其余尚未创建的后缀按词法拼接。
pub fn normalize_best_effort(path: &Path) -> PathBuf {
    let lexical = clean_lexical(path);
    if let Ok(c) = fs::canonicalize(&lexical) {
        return c;
    }
    let mut cur = lexical.as_path();
    let mut tail = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut base) = fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    lexical
}

fn clean_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    normalize_best_effort(a) == normalize_best_effort(b)
}

fn is_nested_with(a: &Path, b: &Path) -> bool {
    let na = normalize_best_effort(a);
    let nb = normalize_best_effort(b);
    na != nb && (na.starts_with(&nb) || nb.starts_with(&na))
}

fn resolve_symlink_target(link: &Path, raw_target: &Path) -> PathBuf {
    let joined = if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        link.parent().map(|p| p.join(raw_target)).unwrap_or_else(|| raw_target.to_path_buf())
    };
    normalize_best_effort(&joined)
}

fn path_points_into_hub(resolved_or_raw: &Path, hub_norm: &Path) -> bool {
    let norm = normalize_best_effort(resolved_or_raw);
    norm != *hub_norm && norm.starts_with(hub_norm)
}

/// 列出 macOS（及通用平台）上常见的 AI 工具全局技能目录。
fn known_tool_specs(paths: &AppPaths, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<KnownDirSpec> {
    let env_dir = |name: &str| {
        env(name).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(|raw| expand_path(&raw, home))
    };
    let claude_root = env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
    let codex_root = env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
    let xdg_config = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    let opencode_root = xdg_config.join("opencode");
    let goose_root = xdg_config.join("goose");
    let amp_root = xdg_config.join("amp");

    #[allow(unused_mut)]
    let mut cursor_probes = vec![home.join(".cursor")];
    #[allow(unused_mut)]
    let mut windsurf_probes = vec![home.join(".codeium/windsurf"), home.join(".windsurf")];
    #[allow(unused_mut)]
    let mut trae_probes = vec![home.join(".trae")];
    #[allow(unused_mut)]
    let mut kiro_probes = vec![home.join(".kiro")];
    #[cfg(target_os = "macos")]
    {
        cursor_probes.push(PathBuf::from("/Applications/Cursor.app"));
        windsurf_probes.push(PathBuf::from("/Applications/Windsurf.app"));
        trae_probes.push(PathBuf::from("/Applications/Trae.app"));
        kiro_probes.push(PathBuf::from("/Applications/Kiro.app"));
    }

    vec![
        KnownDirSpec {
            id: "dajieguo",
            label: ::djg_l10n::t!("大结果"),
            path: paths.skills_dir(),
            probes: vec![paths.home.clone()],
            default_loaded: true,
        },
        KnownDirSpec {
            id: "agents",
            label: "Agent Skills (.agents)",
            path: home.join(".agents/skills"),
            probes: vec![home.join(".agents")],
            default_loaded: true,
        },
        KnownDirSpec {
            id: "claude",
            label: "Claude Code",
            path: claude_root.join("skills"),
            probes: vec![claude_root],
            default_loaded: true,
        },
        KnownDirSpec {
            id: "codex",
            label: "Codex",
            path: codex_root.join("skills"),
            probes: vec![codex_root],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "cursor",
            label: "Cursor",
            path: home.join(".cursor/skills"),
            probes: cursor_probes,
            default_loaded: false,
        },
        KnownDirSpec {
            id: "gemini",
            label: "Gemini CLI",
            path: home.join(".gemini/skills"),
            probes: vec![home.join(".gemini")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "gemini_config",
            label: "Gemini Config",
            path: home.join(".gemini/config/skills"),
            probes: vec![home.join(".gemini/config")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "antigravity",
            label: "Antigravity",
            path: home.join(".gemini/antigravity/skills"),
            probes: vec![home.join(".gemini/antigravity")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "windsurf",
            label: "Windsurf",
            path: home.join(".codeium/windsurf/skills"),
            probes: windsurf_probes,
            default_loaded: false,
        },
        KnownDirSpec {
            id: "opencode",
            label: "OpenCode",
            path: opencode_root.join("skills"),
            probes: vec![opencode_root],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "copilot",
            label: "GitHub Copilot",
            path: home.join(".copilot/skills"),
            probes: vec![home.join(".copilot")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "cline",
            label: "Cline",
            path: home.join(".cline/skills"),
            probes: vec![home.join(".cline")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "roo",
            label: "Roo Code",
            path: home.join(".roo/skills"),
            probes: vec![home.join(".roo")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "trae",
            label: "Trae",
            path: home.join(".trae/skills"),
            probes: trae_probes,
            default_loaded: false,
        },
        KnownDirSpec {
            id: "kiro",
            label: "Kiro",
            path: home.join(".kiro/skills"),
            probes: kiro_probes,
            default_loaded: false,
        },
        KnownDirSpec {
            id: "goose",
            label: "Goose",
            path: goose_root.join("skills"),
            probes: vec![goose_root],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "amp",
            label: "Amp",
            path: amp_root.join("skills"),
            probes: vec![amp_root],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "openclaw",
            label: "OpenClaw",
            path: home.join(".openclaw/skills"),
            probes: vec![home.join(".openclaw")],
            default_loaded: false,
        },
        KnownDirSpec {
            id: "continue",
            label: "Continue",
            path: home.join(".continue/skills"),
            probes: vec![home.join(".continue")],
            default_loaded: false,
        },
    ]
}

fn project_dir_specs(workspace: &Path) -> Vec<(&'static str, &'static str, PathBuf, bool)> {
    vec![
        ("project:dajieguo", ::djg_l10n::t!("项目 · 大结果"), workspace.join(".dajieguo/skills"), true),
        ("project:agents", ::djg_l10n::t!("项目 · .agents"), workspace.join(".agents/skills"), true),
        ("project:claude", ::djg_l10n::t!("项目 · Claude Code"), workspace.join(".claude/skills"), true),
        ("project:codex", ::djg_l10n::t!("项目 · Codex"), workspace.join(".codex/skills"), false),
        ("project:cursor", ::djg_l10n::t!("项目 · Cursor"), workspace.join(".cursor/skills"), false),
    ]
}

/// 扫描全部已知目录、自定义目录与项目目录，生成管理总览与实时同步预览计划。
pub fn scan_overview(paths: &AppPaths, workspace: Option<&Path>, settings: &SkillsSettings) -> SkillOverview {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    scan_overview_with(paths, workspace, settings, &home, &shell_env::get)
}

/// 可注入 `home` 与环境变量的版本，方便单元测试彻底隔离宿主目录。
pub fn scan_overview_with(
    paths: &AppPaths,
    workspace: Option<&Path>,
    settings: &SkillsSettings,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> SkillOverview {
    let hub_dir = effective_hub_dir_with(paths, settings, home);
    let hub_norm = normalize_best_effort(&hub_dir);

    let sync_set: HashSet<PathBuf> =
        settings.sync_targets.iter().map(|raw| normalize_best_effort(&expand_path(raw, home))).collect();
    let load_set: HashSet<PathBuf> =
        settings.load_dirs.iter().map(|raw| normalize_best_effort(&expand_path(raw, home))).collect();
    let disabled_set: HashSet<&str> = settings.disabled.iter().map(String::as_str).collect();

    let mut dirs: Vec<ManagedDir> = Vec::new();
    let mut seen_norm: HashSet<PathBuf> = HashSet::new();

    // 1. 已知 AI 工具目录
    for spec in known_tool_specs(paths, home, env) {
        let norm = normalize_best_effort(&spec.path);
        if !seen_norm.insert(norm.clone()) {
            continue;
        }
        let is_hub = norm == hub_norm;
        let exists = spec.path.is_dir();
        let detected = exists || is_hub || spec.probes.iter().any(|p| p.exists());
        let label =
            if spec.id == "dajieguo" { ::djg_l10n::t!("大结果").to_string() } else { spec.label.to_string() };
        dirs.push(ManagedDir {
            id: spec.id.to_string(),
            label,
            path: spec.path,
            kind: if is_hub { DirKind::Hub } else { DirKind::KnownTool },
            exists,
            detected,
            is_hub,
            sync_enabled: !is_hub && sync_set.contains(&norm),
            load_enabled: is_hub || spec.default_loaded || load_set.contains(&norm),
            default_loaded: is_hub || spec.default_loaded,
            skill_count: 0,
            linked_count: 0,
            broken_link_count: 0,
        });
    }

    // 2. 如果统一目录不在已知列表里（用户设成了自定义位置，如 ~/MySkills），插到最前面
    if seen_norm.insert(hub_norm.clone()) {
        dirs.insert(
            0,
            ManagedDir {
                id: "hub".to_string(),
                label: ::djg_l10n::t!("统一目录").to_string(),
                path: hub_dir.clone(),
                kind: DirKind::Hub,
                exists: hub_dir.is_dir(),
                detected: true,
                is_hub: true,
                sync_enabled: false,
                load_enabled: true,
                default_loaded: true,
                skill_count: 0,
                linked_count: 0,
                broken_link_count: 0,
            },
        );
    }

    // 3. 用户自定义目录
    for raw in &settings.custom_dirs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = expand_path(trimmed, home);
        let norm = normalize_best_effort(&path);
        if !seen_norm.insert(norm.clone()) {
            continue;
        }
        let label = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| ::djg_l10n::t!("自定义目录").to_string());
        dirs.push(ManagedDir {
            id: format!("custom:{}", contract_tilde_with(&path, home)),
            label,
            path: path.clone(),
            kind: DirKind::Custom,
            exists: path.is_dir(),
            detected: true,
            is_hub: false,
            sync_enabled: sync_set.contains(&norm),
            load_enabled: load_set.contains(&norm),
            default_loaded: false,
            skill_count: 0,
            linked_count: 0,
            broken_link_count: 0,
        });
    }

    // 4. 当前工作区的项目技能目录（只收磁盘上实际存在的）
    if let Some(ws) = workspace {
        for (id, raw_label, path, default_loaded) in project_dir_specs(ws) {
            if !path.is_dir() {
                continue;
            }
            let norm = normalize_best_effort(&path);
            if !seen_norm.insert(norm) {
                continue;
            }
            let label = match id {
                "project:dajieguo" => ::djg_l10n::t!("项目 · 大结果").to_string(),
                "project:agents" => ::djg_l10n::t!("项目 · .agents").to_string(),
                "project:claude" => ::djg_l10n::t!("项目 · Claude Code").to_string(),
                "project:codex" => ::djg_l10n::t!("项目 · Codex").to_string(),
                "project:cursor" => ::djg_l10n::t!("项目 · Cursor").to_string(),
                _ => raw_label.to_string(),
            };
            dirs.push(ManagedDir {
                id: id.to_string(),
                label,
                path,
                kind: DirKind::Project,
                exists: true,
                detected: true,
                is_hub: false,
                sync_enabled: false,
                load_enabled: default_loaded,
                default_loaded,
                skill_count: 0,
                linked_count: 0,
                broken_link_count: 0,
            });
        }
    }

    // 5. 逐目录扫描技能
    let mut all_occurrences: Vec<SkillOccurrence> = Vec::new();
    for dir in &mut dirs {
        if !dir.exists {
            continue;
        }
        let found = scan_dir_occurrences(dir, &hub_norm);
        for occ in &found {
            match &occ.entry_kind {
                EntryKind::Directory => dir.skill_count += 1,
                EntryKind::Symlink { points_to_hub, .. } => {
                    dir.skill_count += 1;
                    if *points_to_hub {
                        dir.linked_count += 1;
                    }
                }
                EntryKind::BrokenSymlink { .. } => dir.broken_link_count += 1,
            }
        }
        all_occurrences.extend(found);
    }

    // 6. 规划同步（仅包含勾选了 sync_enabled 的非项目、非 Hub 目录）
    let sync_targets: Vec<(String, PathBuf)> = dirs
        .iter()
        .filter(|d| d.sync_enabled && !d.is_hub && d.kind != DirKind::Project)
        .map(|d| (d.label.clone(), d.path.clone()))
        .collect();
    let sync_plan = plan_sync(&hub_dir, &sync_targets, settings.collect_to_hub);

    // 7. 聚合展示清单
    let conflict_slugs: HashSet<&str> = sync_plan.conflicts.iter().map(|c| c.slug.as_str()).collect();
    let enabled_target_norms: HashSet<PathBuf> = sync_targets.iter().map(|(_, p)| normalize_best_effort(p)).collect();
    let active_target_count = sync_plan.active_target_count;

    let mut global_groups: BTreeMap<String, Vec<SkillOccurrence>> = BTreeMap::new();
    let mut project_groups: Vec<SkillOccurrence> = Vec::new();
    for occ in all_occurrences {
        if occ.dir_kind == DirKind::Project {
            project_groups.push(occ);
        } else {
            global_groups.entry(occ.slug.clone()).or_default().push(occ);
        }
    }

    let mut skills: Vec<ManagedSkill> = Vec::new();

    // 全局技能（按 slug 归并）
    for (slug, mut occs) in global_groups {
        // 统一目录优先排在最前
        occs.sort_by_key(|o| (!matches!(o.dir_kind, DirKind::Hub), o.dir_label.clone()));
        let hub_occ = occs
            .iter()
            .find(|o| o.dir_kind == DirKind::Hub && !matches!(o.entry_kind, EntryKind::BrokenSymlink { .. }));
        let valid_occ =
            hub_occ.or_else(|| occs.iter().find(|o| !matches!(o.entry_kind, EntryKind::BrokenSymlink { .. })));

        let name = valid_occ.map(|o| o.name.clone()).unwrap_or_else(|| slug.clone());
        let description = valid_occ.map(|o| o.description.clone()).unwrap_or_default();
        let file_count = valid_occ.map(|o| o.file_count).unwrap_or(0);
        let in_hub = hub_occ.is_some();
        let hub_entry = hub_occ.map(|o| o.entry_path.clone());
        let primary_skill_file = valid_occ.map(|o| o.skill_file.clone());
        let synced_targets = occs
            .iter()
            .filter(|o| {
                o.dir_kind != DirKind::Hub
                    && enabled_target_norms.contains(&normalize_best_effort(&o.dir_path))
                    && matches!(o.entry_kind, EntryKind::Symlink { points_to_hub: true, .. })
            })
            .count();
        let has_broken_link = occs.iter().any(|o| matches!(o.entry_kind, EntryKind::BrokenSymlink { .. }));
        let has_conflict = conflict_slugs.contains(slug.as_str());
        let disabled = disabled_set.contains(name.as_str());

        skills.push(ManagedSkill {
            key: format!("global:{slug}"),
            slug,
            name,
            description,
            builtin: false,
            project: false,
            disabled,
            in_hub,
            hub_entry,
            primary_skill_file,
            builtin_body: None,
            occurrences: occs,
            synced_targets,
            total_sync_targets: active_target_count,
            has_conflict,
            has_broken_link,
            file_count,
        });
    }

    // 项目技能
    for occ in project_groups {
        let disabled = disabled_set.contains(occ.name.as_str());
        let has_broken_link = matches!(occ.entry_kind, EntryKind::BrokenSymlink { .. });
        let key = format!("project:{}:{}", occ.dir_id, occ.slug);
        skills.push(ManagedSkill {
            key,
            slug: occ.slug.clone(),
            name: occ.name.clone(),
            description: occ.description.clone(),
            builtin: false,
            project: true,
            disabled,
            in_hub: false,
            hub_entry: None,
            primary_skill_file: (!has_broken_link).then(|| occ.skill_file.clone()),
            builtin_body: None,
            file_count: occ.file_count,
            occurrences: vec![occ],
            synced_targets: 0,
            total_sync_targets: 0,
            has_conflict: false,
            has_broken_link,
        });
    }

    // 内置技能
    for (info, body) in builtin_skill_entries() {
        let disabled = disabled_set.contains(info.name.as_str());
        skills.push(ManagedSkill {
            key: format!("builtin:{}", info.name),
            slug: info.name.clone(),
            name: info.name,
            description: info.description,
            builtin: true,
            project: false,
            disabled,
            in_hub: false,
            hub_entry: None,
            primary_skill_file: None,
            builtin_body: Some(body),
            occurrences: Vec::new(),
            synced_targets: 0,
            total_sync_targets: 0,
            has_conflict: false,
            has_broken_link: false,
            file_count: 1,
        });
    }

    // 排序：存在冲突/异常优先，其次统一目录/外部技能按名称，再次项目，最后内置
    skills.sort_by(|a, b| {
        let bucket = |s: &ManagedSkill| -> u8 {
            if s.has_conflict || s.has_broken_link {
                0
            } else if !s.project && !s.builtin && s.in_hub {
                1
            } else if !s.project && !s.builtin {
                2
            } else if s.project {
                3
            } else {
                4
            }
        };
        bucket(a).cmp(&bucket(b)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    SkillOverview { hub_dir, dirs, skills, sync_plan }
}

fn scan_dir_occurrences(dir: &ManagedDir, hub_norm: &Path) -> Vec<SkillOccurrence> {
    let Ok(rd) = fs::read_dir(&dir.path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let entry_path = entry.path();
        let Some(slug) = entry_path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            continue;
        };
        if slug.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        let is_symlink = meta.file_type().is_symlink();
        let skill_file = entry_path.join("SKILL.md");

        if is_symlink {
            let raw_target = fs::read_link(&entry_path).unwrap_or_default();
            let resolved = resolve_symlink_target(&entry_path, &raw_target);
            let points_to_hub = path_points_into_hub(&resolved, hub_norm);
            if !entry_path.exists() {
                // 失效软链接统一列出并标为异常，方便用户在详情中查看目标或移除（同步仅自动清理指向统一目录的）
                out.push(SkillOccurrence {
                    dir_id: dir.id.clone(),
                    dir_label: dir.label.clone(),
                    dir_path: dir.path.clone(),
                    dir_kind: dir.kind,
                    slug: slug.clone(),
                    entry_path,
                    skill_file,
                    name: slug,
                    description: String::new(),
                    entry_kind: EntryKind::BrokenSymlink { target: raw_target, points_to_hub },
                    file_count: 0,
                });
                continue;
            }
            if !skill_file.is_file() {
                continue;
            }
            let (name, description) = read_skill_meta(&skill_file, &slug);
            let file_count = count_files_shallow(&entry_path);
            out.push(SkillOccurrence {
                dir_id: dir.id.clone(),
                dir_label: dir.label.clone(),
                dir_path: dir.path.clone(),
                dir_kind: dir.kind,
                slug,
                entry_path,
                skill_file,
                name,
                description,
                entry_kind: EntryKind::Symlink { target: raw_target, resolved, points_to_hub },
                file_count,
            });
        } else if meta.is_dir() && skill_file.is_file() {
            let (name, description) = read_skill_meta(&skill_file, &slug);
            let file_count = count_files_shallow(&entry_path);
            out.push(SkillOccurrence {
                dir_id: dir.id.clone(),
                dir_label: dir.label.clone(),
                dir_path: dir.path.clone(),
                dir_kind: dir.kind,
                slug,
                entry_path,
                skill_file,
                name,
                description,
                entry_kind: EntryKind::Directory,
                file_count,
            });
        }
    }
    out.sort_by(|a, b| a.slug.cmp(&b.slug));
    out
}

fn read_skill_meta(skill_file: &Path, fallback_slug: &str) -> (String, String) {
    let Ok(text) = fs::read_to_string(skill_file) else {
        return (fallback_slug.to_string(), String::new());
    };
    let (meta, _) = split_frontmatter(&text);
    let name = meta.get("name").cloned().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| fallback_slug.to_string());
    let description =
        meta.get("description").map(|d| d.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default();
    (name, description)
}

fn count_files_shallow(dir: &Path) -> usize {
    fn walk(dir: &Path, depth: usize, count: &mut usize) {
        if depth > 4 || *count >= 200 {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if meta.is_file() {
                *count += 1;
            } else if meta.is_dir() && !meta.file_type().is_symlink() {
                walk(&path, depth + 1, count);
            }
        }
    }
    let mut count = 0;
    walk(dir, 0, &mut count);
    count
}

// ---- 软链接同步规划与执行 --------------------------------------------------------------------

/// 计算从统一目录到所有目标目录的软链接同步计划（纯只读预览，不写磁盘）。
pub fn plan_sync(hub_dir: &Path, targets: &[(String, PathBuf)], collect_to_hub: bool) -> SyncPlan {
    let hub_norm = normalize_best_effort(hub_dir);
    let mut plan = SyncPlan { hub_dir: hub_norm.clone(), ..Default::default() };

    // 1. 过滤目标目录：去重、排除自身、拦截与统一目录嵌套的路径（防止循环软链）
    let mut valid_targets: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_targets: HashSet<PathBuf> = HashSet::new();
    for (label, raw_path) in targets {
        let norm = normalize_best_effort(raw_path);
        if norm == hub_norm {
            continue;
        }
        if is_nested_with(&norm, &hub_norm) {
            plan.conflicts.push(SyncConflict {
                slug: "*".to_string(),
                path: norm,
                dir_label: label.clone(),
                hub_path: hub_norm.clone(),
                reason: ConflictReason::NestedWithHub,
            });
            continue;
        }
        if seen_targets.insert(norm.clone()) {
            valid_targets.push((label.clone(), norm));
        }
    }
    plan.active_target_count = valid_targets.len();
    if valid_targets.is_empty() {
        return plan;
    }

    // 2. 扫描统一目录内已有的有效技能
    let mut hub_skills: BTreeSet<String> = BTreeSet::new();
    // 记录 hub 中本身是软链接的条目所指向的规范化目标，避免反向建环
    let mut hub_symlink_targets: HashMap<String, PathBuf> = HashMap::new();
    if let Ok(rd) = fs::read_dir(&hub_norm) {
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(slug) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            if slug.starts_with('.') || !path.join("SKILL.md").is_file() {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(&path)
                && meta.file_type().is_symlink()
                && let Ok(raw) = fs::read_link(&path)
            {
                hub_symlink_targets.insert(slug.clone(), resolve_symlink_target(&path, &raw));
            }
            hub_skills.insert(slug);
        }
    }

    // 3. 阶段一：如果开启自动归集，找出外部目标目录中尚未进统一目录的实体技能
    let mut migrated_from: HashSet<(PathBuf, String)> = HashSet::new();
    if collect_to_hub {
        let mut external_real: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
        for (label, target_dir) in &valid_targets {
            let Ok(rd) = fs::read_dir(target_dir) else { continue };
            for entry in rd.flatten() {
                let path = entry.path();
                let Some(slug) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
                    continue;
                };
                if slug.starts_with('.') || hub_skills.contains(&slug) {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                if !meta.file_type().is_symlink() && meta.is_dir() && path.join("SKILL.md").is_file() {
                    external_real.entry(slug).or_default().push((label.clone(), path));
                }
            }
        }
        for (slug, sources) in external_real {
            if sources.len() == 1 {
                let (source_label, from) = sources.into_iter().next().unwrap();
                let hub_dest = hub_norm.join(&slug);
                migrated_from.insert((from.clone(), slug.clone()));
                hub_skills.insert(slug.clone());
                plan.actions.push(SyncAction::MigrateToHub { slug, from, hub_dest, source_label });
            } else {
                let hub_dest = hub_norm.join(&slug);
                for (dir_label, path) in sources {
                    plan.conflicts.push(SyncConflict {
                        slug: slug.clone(),
                        path,
                        dir_label,
                        hub_path: hub_dest.clone(),
                        reason: ConflictReason::MultipleExternalRealDirs,
                    });
                }
            }
        }
    }

    // 4. 阶段二：把统一目录中的全部技能（含刚计划归集的）通过软链接分发到每个目标目录
    for (dir_label, target_dir) in &valid_targets {
        for slug in &hub_skills {
            let link = target_dir.join(slug);
            let hub_entry = hub_norm.join(slug);

            // 该位置已在阶段一计划移入统一目录并原地建软链，不重复生成 CreateSymlink
            if migrated_from.contains(&(link.clone(), slug.clone())) {
                continue;
            }

            // 如果统一目录里的这一项本身就是指回当前目标路径的软链，避免循环
            if let Some(hub_resolved) = hub_symlink_targets.get(slug)
                && normalize_best_effort(&link) == *hub_resolved
            {
                plan.conflicts.push(SyncConflict {
                    slug: slug.clone(),
                    path: link,
                    dir_label: dir_label.clone(),
                    hub_path: hub_entry,
                    reason: ConflictReason::HubSymlinkLoop,
                });
                continue;
            }

            match fs::symlink_metadata(&link) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    plan.actions.push(SyncAction::CreateSymlink {
                        slug: slug.clone(),
                        link,
                        target: hub_entry,
                        dir_label: dir_label.clone(),
                    });
                }
                Err(_) => continue,
                Ok(meta) if meta.file_type().is_symlink() => {
                    let old_target = fs::read_link(&link).unwrap_or_default();
                    let resolved = resolve_symlink_target(&link, &old_target);
                    if !link.exists() {
                        plan.actions.push(SyncAction::RepairSymlink {
                            slug: slug.clone(),
                            link,
                            old_target,
                            target: hub_entry,
                            dir_label: dir_label.clone(),
                        });
                    } else if resolved == normalize_best_effort(&hub_entry) {
                        plan.already_synced += 1;
                    } else {
                        plan.actions.push(SyncAction::RelinkSymlink {
                            slug: slug.clone(),
                            link,
                            old_target,
                            target: hub_entry,
                            dir_label: dir_label.clone(),
                        });
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    plan.conflicts.push(SyncConflict {
                        slug: slug.clone(),
                        path: link,
                        dir_label: dir_label.clone(),
                        hub_path: hub_entry,
                        reason: ConflictReason::BothRealDirs,
                    });
                }
                Ok(_) => {
                    plan.conflicts.push(SyncConflict {
                        slug: slug.clone(),
                        path: link,
                        dir_label: dir_label.clone(),
                        hub_path: hub_entry,
                        reason: ConflictReason::NonDirEntry,
                    });
                }
            }
        }
    }

    // 5. 阶段三：清理目标目录中「指向统一目录且目标已不存在」的失效软链接
    for (dir_label, target_dir) in &valid_targets {
        let Ok(rd) = fs::read_dir(target_dir) else { continue };
        for entry in rd.flatten() {
            let link = entry.path();
            let Some(slug) = link.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            if hub_skills.contains(&slug) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&link) else { continue };
            if meta.file_type().is_symlink() && !link.exists() {
                let old_target = fs::read_link(&link).unwrap_or_default();
                let resolved = resolve_symlink_target(&link, &old_target);
                if path_points_into_hub(&resolved, &hub_norm) {
                    plan.actions.push(SyncAction::PruneBrokenHubLink {
                        slug,
                        link,
                        old_target,
                        dir_label: dir_label.clone(),
                    });
                }
            }
        }
    }

    plan
}

/// 按计划执行软链接同步；单项出错会记录并继续处理其余项，绝不破坏无关文件。
pub fn execute_sync(plan: &SyncPlan) -> SyncReport {
    let mut report = SyncReport { skipped_conflicts: plan.conflicts.len(), ..Default::default() };
    if let Err(e) = fs::create_dir_all(&plan.hub_dir) {
        report.errors.push(::djg_l10n::t!("无法创建统一技能目录：{e}"; e: e));
        return report;
    }

    // 先执行归集，再执行软链创建/修复/清理，保证依赖顺序
    for action in &plan.actions {
        if let SyncAction::MigrateToHub { slug, from, hub_dest, .. } = action {
            match migrate_entry_to_hub(from, hub_dest) {
                Ok(()) => report.migrated += 1,
                Err(e) => report.errors.push(::djg_l10n::t!("归集「{slug}」失败：{e}"; slug: slug, e: e)),
            }
        }
    }

    for action in &plan.actions {
        match action {
            SyncAction::MigrateToHub { .. } => {}
            SyncAction::CreateSymlink { slug, link, target, .. } => {
                if !target.exists() {
                    report.errors.push(::djg_l10n::t!("跳过「{slug}」：统一目录中的源目录不存在"; slug: slug));
                    continue;
                }
                match create_dir_symlink(target, link) {
                    Ok(()) => report.created += 1,
                    Err(e) => report.errors.push(::djg_l10n::t!("为「{slug}」创建软链接失败：{e}"; slug: slug, e: e)),
                }
            }
            SyncAction::RepairSymlink { slug, link, target, .. } => {
                if !target.exists() {
                    report.errors.push(::djg_l10n::t!("跳过「{slug}」：统一目录中的源目录不存在"; slug: slug));
                    continue;
                }
                match replace_symlink(link, target) {
                    Ok(()) => report.repaired += 1,
                    Err(e) => report.errors.push(::djg_l10n::t!("修复「{slug}」软链接失败：{e}"; slug: slug, e: e)),
                }
            }
            SyncAction::RelinkSymlink { slug, link, target, .. } => {
                if !target.exists() {
                    report.errors.push(::djg_l10n::t!("跳过「{slug}」：统一目录中的源目录不存在"; slug: slug));
                    continue;
                }
                match replace_symlink(link, target) {
                    Ok(()) => report.relinked += 1,
                    Err(e) => report.errors.push(::djg_l10n::t!("更新「{slug}」软链接失败：{e}"; slug: slug, e: e)),
                }
            }
            SyncAction::PruneBrokenHubLink { slug, link, .. } => match remove_broken_symlink(link) {
                Ok(()) => report.pruned += 1,
                Err(e) => report.errors.push(::djg_l10n::t!("清理「{slug}」失效软链接失败：{e}"; slug: slug, e: e)),
            },
        }
    }

    report
}

/// 仅同步统一目录里的单个技能到所有启用目标目录。
pub fn sync_single_skill(hub_dir: &Path, slug: &str, targets: &[(String, PathBuf)]) -> SyncReport {
    let hub_norm = normalize_best_effort(hub_dir);
    let hub_entry = hub_norm.join(slug);
    let mut plan = SyncPlan { hub_dir: hub_norm.clone(), ..Default::default() };
    if !hub_entry.join("SKILL.md").is_file() {
        return SyncReport {
            errors: vec![::djg_l10n::t!("统一目录中找不到技能「{slug}」"; slug: slug)],
            ..Default::default()
        };
    }

    let mut seen = HashSet::new();
    for (dir_label, raw_target) in targets {
        let target_dir = normalize_best_effort(raw_target);
        if target_dir == hub_norm || is_nested_with(&target_dir, &hub_norm) || !seen.insert(target_dir.clone()) {
            continue;
        }
        let link = target_dir.join(slug);
        match fs::symlink_metadata(&link) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                plan.actions.push(SyncAction::CreateSymlink {
                    slug: slug.to_string(),
                    link,
                    target: hub_entry.clone(),
                    dir_label: dir_label.clone(),
                });
            }
            Err(_) => {}
            Ok(meta) if meta.file_type().is_symlink() => {
                let old_target = fs::read_link(&link).unwrap_or_default();
                let resolved = resolve_symlink_target(&link, &old_target);
                if !link.exists() {
                    plan.actions.push(SyncAction::RepairSymlink {
                        slug: slug.to_string(),
                        link,
                        old_target,
                        target: hub_entry.clone(),
                        dir_label: dir_label.clone(),
                    });
                } else if resolved != normalize_best_effort(&hub_entry) {
                    plan.actions.push(SyncAction::RelinkSymlink {
                        slug: slug.to_string(),
                        link,
                        old_target,
                        target: hub_entry.clone(),
                        dir_label: dir_label.clone(),
                    });
                }
            }
            Ok(meta) if meta.is_dir() => {
                plan.conflicts.push(SyncConflict {
                    slug: slug.to_string(),
                    path: link,
                    dir_label: dir_label.clone(),
                    hub_path: hub_entry.clone(),
                    reason: ConflictReason::BothRealDirs,
                });
            }
            Ok(_) => {
                plan.conflicts.push(SyncConflict {
                    slug: slug.to_string(),
                    path: link,
                    dir_label: dir_label.clone(),
                    hub_path: hub_entry.clone(),
                    reason: ConflictReason::NonDirEntry,
                });
            }
        }
    }
    execute_sync(&plan)
}

/// 单独在某个目标目录为统一目录中的技能创建或取消软链接。
pub fn toggle_skill_link(hub_dir: &Path, slug: &str, target_dir: &Path, enable: bool) -> Result<(), String> {
    let hub_norm = normalize_best_effort(hub_dir);
    let target_norm = normalize_best_effort(target_dir);
    if target_norm == hub_norm || is_nested_with(&target_norm, &hub_norm) {
        return Err(::djg_l10n::t!("目标目录与统一目录重合或嵌套，无法建立软链接").to_string());
    }
    let hub_entry = hub_norm.join(slug);
    let link = target_norm.join(slug);

    if enable {
        if !hub_entry.join("SKILL.md").is_file() {
            return Err(::djg_l10n::t!("统一目录中不存在该技能").to_string());
        }
        match fs::symlink_metadata(&link) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                create_dir_symlink(&hub_entry, &link).map_err(|e| format!("{e}"))
            }
            Ok(meta) if meta.file_type().is_symlink() => replace_symlink(&link, &hub_entry).map_err(|e| format!("{e}")),
            Ok(_) => Err(::djg_l10n::t!("目标目录已有同名实体文件或目录，请先处理冲突").to_string()),
            Err(e) => Err(format!("{e}")),
        }
    } else {
        remove_symlink(&link).map_err(|e| format!("{e}"))
    }
}

/// 把外部目录里的单个实体技能归集到统一目录：
/// - `move_and_link = true`：移入统一目录，并在原位置留下指向统一目录的软链接；
/// - `move_and_link = false`：复制到统一目录，原目录保持不变。
pub fn adopt_skill_to_hub(entry_path: &Path, hub_dir: &Path, move_and_link: bool) -> Result<PathBuf, String> {
    let meta = fs::symlink_metadata(entry_path).map_err(|e| format!("{e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(::djg_l10n::t!("只能归集实体技能目录").to_string());
    }
    if !entry_path.join("SKILL.md").is_file() {
        return Err(::djg_l10n::t!("目录中未找到 SKILL.md").to_string());
    }
    let slug = entry_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| valid_slug(s))
        .ok_or_else(|| ::djg_l10n::t!("技能目录名无效").to_string())?;
    let hub_norm = normalize_best_effort(hub_dir);
    fs::create_dir_all(&hub_norm).map_err(|e| format!("{e}"))?;
    let dest = hub_norm.join(&slug);
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(::djg_l10n::t!("统一目录中已存在同名技能「{slug}」"; slug: slug));
    }

    if move_and_link {
        migrate_entry_to_hub(entry_path, &dest).map_err(|e| format!("{e}"))?;
    } else {
        copy_dir_recursive(entry_path, &dest).map_err(|e| format!("{e}"))?;
    }
    Ok(dest)
}

/// 手动解决一个同名实体目录冲突。
pub fn resolve_conflict(conflict: &SyncConflict, resolution: ConflictResolution) -> Result<(), String> {
    if conflict.reason != ConflictReason::BothRealDirs {
        return Err(::djg_l10n::t!("该冲突类型需要手动调整目录后再同步").to_string());
    }
    let target_meta = fs::symlink_metadata(&conflict.path).map_err(|e| format!("{e}"))?;
    if target_meta.file_type().is_symlink() || !target_meta.is_dir() {
        return Err(::djg_l10n::t!("目标路径状态已变化，请重新扫描").to_string());
    }
    let hub_meta = fs::symlink_metadata(&conflict.hub_path).map_err(|e| format!("{e}"))?;
    if !hub_meta.is_dir() {
        return Err(::djg_l10n::t!("统一目录中的技能状态已变化，请重新扫描").to_string());
    }

    match resolution {
        ConflictResolution::UseHub => {
            fs::remove_dir_all(&conflict.path).map_err(|e| format!("{e}"))?;
            create_dir_symlink(&conflict.hub_path, &conflict.path).map_err(|e| format!("{e}"))
        }
        ConflictResolution::UseExternal => {
            let parent = conflict.hub_path.parent().ok_or_else(|| ::djg_l10n::t!("无法定位统一目录").to_string())?;
            let backup = parent.join(format!(".{}.bak-{}", conflict.slug, djg_core::new_id()));
            move_dir_safely(&conflict.hub_path, &backup).map_err(|e| format!("{e}"))?;
            if let Err(e) = migrate_entry_to_hub(&conflict.path, &conflict.hub_path) {
                let _ = move_dir_safely(&backup, &conflict.hub_path);
                return Err(format!("{e}"));
            }
            let _ = fs::remove_dir_all(&backup);
            Ok(())
        }
    }
}

/// 删除单个技能条目：
/// - 如果是软链接：仅移除该软链接，不动源目录，返回清理数 0；
/// - 如果是实体目录：删除该目录；若位于统一目录内，顺手清理所有同步目标里指向它的失效软链，返回清理的软链数。
pub fn delete_skill_occurrence(entry_path: &Path, hub_dir: &Path, sync_targets: &[PathBuf]) -> Result<usize, String> {
    let meta = fs::symlink_metadata(entry_path).map_err(|e| format!("{e}"))?;
    if meta.file_type().is_symlink() {
        remove_symlink(entry_path).map_err(|e| format!("{e}"))?;
        return Ok(0);
    }
    if !meta.is_dir() {
        return Err(::djg_l10n::t!("该路径不是技能目录").to_string());
    }

    let entry_norm = normalize_best_effort(entry_path);
    let hub_norm = normalize_best_effort(hub_dir);
    let in_hub = entry_norm.parent().is_some_and(|p| p == hub_norm);
    let slug = entry_path.file_name().map(|n| n.to_string_lossy().to_string());

    fs::remove_dir_all(entry_path).map_err(|e| format!("{e}"))?;

    let mut pruned = 0;
    if in_hub && let Some(slug) = slug {
        for target_dir in sync_targets {
            let link = normalize_best_effort(target_dir).join(&slug);
            let Ok(lmeta) = fs::symlink_metadata(&link) else { continue };
            if lmeta.file_type().is_symlink() && !link.exists() {
                let raw = fs::read_link(&link).unwrap_or_default();
                let resolved = resolve_symlink_target(&link, &raw);
                if resolved == entry_norm && remove_symlink(&link).is_ok() {
                    pruned += 1;
                }
            }
        }
    }
    Ok(pruned)
}

/// 在统一目录中创建新技能（生成 `<hub_dir>/<slug>/SKILL.md`）。
pub fn create_skill(hub_dir: &Path, slug: &str, name: &str, description: &str, body: &str) -> Result<PathBuf, String> {
    let slug = slug.trim();
    if !valid_slug(slug) {
        return Err(
            ::djg_l10n::t!("目录标识不能包含路径分隔符或以点开头，请使用字母、数字、连字符或下划线").to_string()
        );
    }
    let name = if name.trim().is_empty() { slug } else { name.trim() };
    let description = description.trim();
    if description.is_empty() {
        return Err(::djg_l10n::t!("请填写技能简介（模型根据简介决定何时加载该技能）").to_string());
    }
    let hub_norm = normalize_best_effort(hub_dir);
    fs::create_dir_all(&hub_norm).map_err(|e| format!("{e}"))?;
    let skill_dir = hub_norm.join(slug);
    if fs::symlink_metadata(&skill_dir).is_ok() {
        return Err(::djg_l10n::t!("统一目录中已存在「{slug}」"; slug: slug));
    }
    fs::create_dir_all(&skill_dir).map_err(|e| format!("{e}"))?;
    let skill_file = skill_dir.join("SKILL.md");
    let content = format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        yaml_scalar(name),
        yaml_scalar(description),
        body.trim(),
    );
    fs::write(&skill_file, content).map_err(|e| format!("{e}"))?;
    Ok(skill_file)
}

/// 读取 `SKILL.md` 原文供设置页预览（限制最大 512 KB）。
pub fn read_skill_markdown(skill_file: &Path) -> Result<String, String> {
    let meta = fs::metadata(skill_file).map_err(|e| format!("{e}"))?;
    if meta.len() > MAX_PREVIEW_BYTES {
        return Err(::djg_l10n::t!("文件超过 512 KB，请点击上方「编辑 SKILL.md」查看").to_string());
    }
    fs::read_to_string(skill_file).map_err(|e| format!("{e}"))
}

pub fn valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.starts_with('.') || slug.len() > 120 {
        return false;
    }
    !slug.contains('/') && !slug.contains('\\') && !slug.contains('\0') && slug != "." && slug != ".."
}

fn yaml_scalar(s: &str) -> String {
    let single_line = s.replace(['\r', '\n'], " ");
    let lower = single_line.to_ascii_lowercase();
    let yaml_keyword = matches!(lower.as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~");
    let needs_quote = yaml_keyword
        || single_line.contains(':')
        || single_line.contains('#')
        || single_line
            .starts_with(['"', '\'', '-', '[', '{', '>', '|', ' ', '@', '`', '%', '&', '*', '!', '?', ':', ',', ']'])
        || single_line.ends_with(' ');
    if needs_quote { format!("\"{}\"", single_line.replace('\\', "\\\\").replace('"', "\\\"")) } else { single_line }
}

// ---- 文件系统原子/安全原语 --------------------------------------------------------------------

fn migrate_entry_to_hub(from: &Path, hub_dest: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "source is not a real directory"));
    }
    if fs::symlink_metadata(hub_dest).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "destination already exists in hub"));
    }
    move_dir_safely(from, hub_dest)?;
    if let Err(e) = create_dir_symlink(hub_dest, from) {
        // 建软链失败时尽量把目录移回原位，避免半成品状态
        let _ = move_dir_safely(hub_dest, from);
        return Err(e);
    }
    Ok(())
}

fn move_dir_safely(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // 跨文件系统时先复制到目标旁边的临时目录，确认完整后再就位并删源目录
    let parent = to.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent dir"))?;
    let stage = parent.join(format!(".djg-skill-stage-{}", djg_core::new_id()));
    if let Err(e) = copy_dir_recursive(from, &stage) {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }
    if let Err(e) = fs::rename(&stage, to) {
        let _ = fs::remove_dir_all(&stage);
        return Err(e);
    }
    fs::remove_dir_all(from)
}

fn copy_dir_recursive(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let meta = fs::symlink_metadata(&src)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&src)?;
            create_any_symlink(&link_target, &dst, src.is_dir())?;
        } else if meta.is_dir() {
            copy_dir_recursive(&src, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn create_dir_symlink(target: &Path, link: &Path) -> io::Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(target, link)
    }
}

fn create_any_symlink(target: &Path, link: &Path, is_dir: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        let _ = is_dir;
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        if is_dir {
            std::os::windows::fs::symlink_dir(target, link)
        } else {
            std::os::windows::fs::symlink_file(target, link)
        }
    }
}

fn remove_symlink(link: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(link)?;
    if !meta.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is not a symlink"));
    }
    #[cfg(windows)]
    {
        fs::remove_dir(link).or_else(|_| fs::remove_file(link))
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(link)
    }
}

fn remove_broken_symlink(link: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(link)?;
    if !meta.file_type().is_symlink() || link.exists() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path is not a broken symlink"));
    }
    remove_symlink(link)
}

fn replace_symlink(link: &Path, target: &Path) -> io::Result<()> {
    remove_symlink(link)?;
    create_dir_symlink(target, link)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigStore;
    use crate::skills::FsSkillCatalog;
    use djg_core::skill::SkillCatalog;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("djg-skill-mgr-{}", djg_core::new_id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_skill(root: &Path, slug: &str, name: &str, desc: &str, body: &str) -> PathBuf {
        let dir = root.join(slug);
        fs::create_dir_all(&dir).expect("create skill dir");
        fs::write(dir.join("SKILL.md"), format!("---\nname: {name}\ndescription: {desc}\n---\n\n{body}\n"))
            .expect("write SKILL.md");
        dir
    }

    #[test]
    fn 扫描常见目录并归并同名软链接技能() {
        let tmp = TempDir::new();
        let home = tmp.0.join("home");
        let app_paths = AppPaths::at(home.join(".dajieguo"));
        let hub = app_paths.skills_dir();
        let claude = home.join(".claude/skills");
        let cursor = home.join(".cursor/skills");
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&cursor).unwrap();

        let alpha_hub = write_skill(&hub, "alpha", "Alpha", "统一目录中的技能", "Alpha 正文");
        create_dir_symlink(&alpha_hub, &claude.join("alpha")).unwrap();
        write_skill(&cursor, "beta", "Beta", "仅在 Cursor 的技能", "Beta 正文");

        let settings = SkillsSettings {
            sync_targets: vec!["~/.claude/skills".to_string(), "~/.cursor/skills".to_string()],
            collect_to_hub: true,
            ..Default::default()
        };
        let overview = scan_overview_with(&app_paths, None, &settings, &home, &|_| None);

        let alpha = overview.skills.iter().find(|s| s.slug == "alpha").expect("alpha found");
        assert!(alpha.in_hub);
        assert_eq!(alpha.occurrences.len(), 2);
        assert_eq!(alpha.synced_targets, 1);
        assert_eq!(alpha.total_sync_targets, 2);

        let beta = overview.skills.iter().find(|s| s.slug == "beta").expect("beta found");
        assert!(!beta.in_hub);
        assert_eq!(beta.occurrences.len(), 1);

        // 同步计划应包含：归集 beta 到统一目录、为 cursor 建 alpha 软链、为 claude 建 beta 软链
        assert_eq!(overview.sync_plan.migrate_count(), 1);
        assert_eq!(overview.sync_plan.create_count(), 2);
        assert_eq!(overview.sync_plan.already_synced, 1);
        assert!(overview.sync_plan.conflicts.is_empty());
    }

    #[test]
    fn 双向归集与软链接同步全流程() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("hub");
        let claude = tmp.0.join("claude/skills");
        let cursor = tmp.0.join("cursor/skills");
        let codex = tmp.0.join("codex/skills"); // 尚未创建，应自动建目录

        write_skill(&hub, "from-hub", "From Hub", "来自统一目录", "正文 1");
        write_skill(&claude, "from-claude", "From Claude", "来自 Claude", "正文 2");
        fs::write(claude.join("README.txt"), "keep me").unwrap();

        let targets = vec![
            ("Claude Code".to_string(), claude.clone()),
            ("Cursor".to_string(), cursor.clone()),
            ("Codex".to_string(), codex.clone()),
        ];

        let plan = plan_sync(&hub, &targets, true);
        assert_eq!(plan.migrate_count(), 1);
        assert_eq!(plan.create_count(), 5); // from-hub -> 3 个目标，from-claude -> cursor & codex
        assert!(plan.conflicts.is_empty());

        let report = execute_sync(&plan);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.migrated, 1);
        assert_eq!(report.created, 5);

        // 非技能文件原封不动
        assert_eq!(fs::read_to_string(claude.join("README.txt")).unwrap(), "keep me");

        // 统一目录里有两份实体，三个目标目录全是指向统一目录的有效软链接
        for slug in ["from-hub", "from-claude"] {
            assert!(hub.join(slug).join("SKILL.md").is_file());
            assert!(!fs::symlink_metadata(hub.join(slug)).unwrap().file_type().is_symlink());
            for dir in [&claude, &cursor, &codex] {
                let link = dir.join(slug);
                assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
                assert!(link.join("SKILL.md").is_file());
                assert_eq!(fs::canonicalize(&link).unwrap(), fs::canonicalize(hub.join(slug)).unwrap());
            }
        }

        // 再次规划应全部已同步、0 动作
        let plan2 = plan_sync(&hub, &targets, true);
        assert!(plan2.actions.is_empty());
        assert!(plan2.conflicts.is_empty());
        assert_eq!(plan2.already_synced, 6);
    }

    #[test]
    fn 同名实体目录冲突不静默覆盖并支持手动解决() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("hub");
        let claude = tmp.0.join("claude/skills");
        write_skill(&hub, "dup", "Dup Hub", "统一目录版", "hub body");
        write_skill(&claude, "dup", "Dup Claude", "外部目录版", "claude body");

        let targets = vec![("Claude Code".to_string(), claude.clone())];
        let plan = plan_sync(&hub, &targets, true);
        assert!(plan.actions.is_empty());
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].reason, ConflictReason::BothRealDirs);

        // 执行同步不会覆盖冲突目录
        let report = execute_sync(&plan);
        assert_eq!(report.skipped_conflicts, 1);
        assert!(!fs::symlink_metadata(claude.join("dup")).unwrap().file_type().is_symlink());
        assert!(fs::read_to_string(claude.join("dup/SKILL.md")).unwrap().contains("claude body"));

        // 手动选择「保留外部目录版本」
        resolve_conflict(&plan.conflicts[0], ConflictResolution::UseExternal).unwrap();
        assert!(fs::read_to_string(hub.join("dup/SKILL.md")).unwrap().contains("claude body"));
        assert!(fs::symlink_metadata(claude.join("dup")).unwrap().file_type().is_symlink());
        assert_eq!(fs::canonicalize(claude.join("dup")).unwrap(), fs::canonicalize(hub.join("dup")).unwrap());
    }

    #[test]
    fn 修复与清理失效的统一目录软链接但不动第三方软链() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("hub");
        let claude = tmp.0.join("claude/skills");
        fs::create_dir_all(&hub).unwrap();
        fs::create_dir_all(&claude).unwrap();

        write_skill(&hub, "alive", "Alive", "有效技能", "alive");
        // 指向统一目录但已删除的技能 -> 应被清理
        create_dir_symlink(&hub.join("deleted"), &claude.join("deleted")).unwrap();
        // 指向完全无关目录的失效软链 -> 不应被清理
        create_dir_symlink(&tmp.0.join("elsewhere/other"), &claude.join("unrelated")).unwrap();
        // 失效但同名技能在统一目录里存在 -> 应修复
        create_dir_symlink(&tmp.0.join("broken-old"), &claude.join("alive")).unwrap();

        let targets = vec![("Claude Code".to_string(), claude.clone())];
        let plan = plan_sync(&hub, &targets, false);
        assert_eq!(plan.repair_or_relink_count(), 1);
        assert_eq!(plan.prune_count(), 1);

        let report = execute_sync(&plan);
        assert!(report.errors.is_empty());
        assert_eq!(report.repaired, 1);
        assert_eq!(report.pruned, 1);

        assert!(claude.join("alive/SKILL.md").is_file());
        assert!(fs::symlink_metadata(claude.join("deleted")).is_err());
        assert!(fs::symlink_metadata(claude.join("unrelated")).is_ok());
    }

    #[test]
    fn 创建删除与目录加载停用联动() {
        let tmp = TempDir::new();
        let app_home = tmp.0.join("app");
        let workspace = tmp.0.join("ws");
        let extra = tmp.0.join("extra-skills");
        fs::create_dir_all(&workspace).unwrap();

        let paths = AppPaths::at(app_home);
        paths.ensure().unwrap();
        let config = ConfigStore::open(paths.clone());

        // 创建技能并同步到 extra 目录
        let created = create_skill(&paths.skills_dir(), "my-tool", "My Tool", "自定义测试技能", "执行步骤").unwrap();
        assert!(created.is_file());
        let rep = sync_single_skill(&paths.skills_dir(), "my-tool", &[("Extra".to_string(), extra.clone())]);
        assert_eq!(rep.created, 1);
        assert!(extra.join("my-tool/SKILL.md").is_file());

        // Catalog 读取并响应停用配置
        let catalog = FsSkillCatalog::with_config(paths.clone(), config.clone());
        assert!(catalog.list(&workspace).iter().any(|s| s.name == "My Tool"));

        config.update(|c| c.skills.disabled.push("My Tool".to_string())).unwrap();
        assert!(!catalog.list(&workspace).iter().any(|s| s.name == "My Tool"));

        // 删除统一目录中的技能会级联清理 extra 中的失效软链接
        let pruned = delete_skill_occurrence(
            &paths.skills_dir().join("my-tool"),
            &paths.skills_dir(),
            std::slice::from_ref(&extra),
        )
        .unwrap();
        assert_eq!(pruned, 1);
        assert!(fs::symlink_metadata(extra.join("my-tool")).is_err());
    }

    #[test]
    fn 嵌套目录被识别为冲突以防循环软链() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("skills");
        let nested = hub.join("sub");
        fs::create_dir_all(&nested).unwrap();

        let plan = plan_sync(&hub, &[("Nested".to_string(), nested)], true);
        assert!(plan.actions.is_empty());
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].reason, ConflictReason::NestedWithHub);
    }

    #[test]
    fn hub软链回环单独标为循环冲突且不可覆盖() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("hub");
        let claude = tmp.0.join("claude/skills");
        let real = write_skill(&claude, "loop-skill", "Loop Skill", "外部实体目录", "keep me");
        fs::create_dir_all(&hub).unwrap();
        create_dir_symlink(&real, &hub.join("loop-skill")).unwrap();

        let plan = plan_sync(&hub, &[("Claude".to_string(), claude.clone())], true);
        assert!(plan.actions.is_empty());
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].reason, ConflictReason::HubSymlinkLoop);
        assert!(resolve_conflict(&plan.conflicts[0], ConflictResolution::UseHub).is_err());
        assert!(resolve_conflict(&plan.conflicts[0], ConflictResolution::UseExternal).is_err());
        assert!(!fs::symlink_metadata(&real).unwrap().file_type().is_symlink());
        assert!(fs::read_to_string(real.join("SKILL.md")).unwrap().contains("keep me"));
    }

    #[test]
    fn 创建技能的yaml标量与目录安全校验() {
        let tmp = TempDir::new();
        let hub = tmp.0.join("hub");

        assert!(create_skill(&hub, "../escape", "Bad", "desc", "body").is_err());
        assert!(create_skill(&hub, ".hidden", "Bad", "desc", "body").is_err());
        assert!(create_skill(&hub, "a/b", "Bad", "desc", "body").is_err());
        assert!(create_skill(&hub, "ok-skill", "Ok", "", "body").is_err());
        assert!(!tmp.0.join("escape").exists());

        let file = create_skill(&hub, "yaml-check", "*anchor: test", "true", "正文内容").unwrap();
        let text = fs::read_to_string(file).unwrap();
        let (meta, body) = split_frontmatter(&text);
        assert_eq!(meta.get("name").map(String::as_str), Some("*anchor: test"));
        assert_eq!(meta.get("description").map(String::as_str), Some("true"));
        assert_eq!(body.trim(), "正文内容");

        assert!(create_skill(&hub, "yaml-check", "Other", "desc", "new").is_err());
        assert!(fs::read_to_string(hub.join("yaml-check/SKILL.md")).unwrap().contains("正文内容"));
    }
}
