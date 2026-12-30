//! 技能：目录里的 `SKILL.md`（YAML 头里写 name/description，正文是指令）。
//!
//! 同时兼容 `.agents/skills` 与 `.claude/skills`，已有的技能可以直接用；另附 5 个内置办公技能，同名用户技能优先。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use djg_core::skill::{SkillCatalog, SkillContent, SkillInfo};
use parking_lot::Mutex;

use crate::config::{ConfigStore, SkillsSettings};
use crate::paths::AppPaths;
use crate::text_search::bm25_scores;

const CACHE_TTL: Duration = Duration::from_secs(3);

/// 默认超过该技能数量时，系统提示改为检索指引而不再全量列出（项目技能仍少量内联）。
pub const DEFAULT_SKILL_DEFER_THRESHOLD: usize = 24;
/// 默认技能清单正文超过该字符数时也触发折叠，避免少量超长 description 撑爆系统提示。
pub const MAX_INLINE_SKILL_CHARS: usize = 4_000;
/// 系统提示内联清单里单条技能描述的字符上限。
pub const MAX_SKILL_DESC_CHARS: usize = 200;

/// 检索索引文本：名字与目录 slug 重复一次增强权重，主体是完整 description（不参与截断）。
fn skill_document(sk: &SkillInfo) -> String {
    let slug = sk.path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("");
    let name_spaced = sk.name.replace(['-', '_'], " ");
    if slug.is_empty() || slug.starts_with(".builtin-skill-") {
        format!("{} {} {}", sk.name, name_spaced, sk.description)
    } else {
        let slug_spaced = slug.replace(['-', '_'], " ");
        format!("{} {} {} {} {}", sk.name, name_spaced, slug, slug_spaced, sk.description)
    }
}

/// 在调用方已过滤好的技能列表内做本地 BM25 + 名称加权检索；`query` 为空或 `*` 时按列表顺序返回前 `limit` 个。
pub(crate) fn rank_skills<'a>(skills: &'a [SkillInfo], query: &str, limit: usize) -> Vec<&'a SkillInfo> {
    if limit == 0 {
        return Vec::new();
    }
    let query_trimmed = query.trim();
    if query_trimmed.is_empty() || query_trimmed == "*" {
        return skills.iter().take(limit).collect();
    }
    let docs: Vec<String> = skills.iter().map(skill_document).collect();
    let bm25 = bm25_scores(&docs, query_trimmed);
    let query_lower = query_trimmed.to_lowercase();
    let regex_matcher =
        regex::RegexBuilder::new(query_trimmed).case_insensitive(true).size_limit(64 * 1024).build().ok();

    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (idx, sk) in skills.iter().enumerate() {
        let name_lower = sk.name.to_lowercase();
        let desc_lower = sk.description.to_lowercase();
        let mut score = bm25[idx];
        if name_lower == query_lower {
            score += 50.0;
        } else if name_lower.starts_with(&query_lower) {
            score += 20.0;
        } else if name_lower.contains(&query_lower) {
            score += 12.0;
        }
        if desc_lower.contains(&query_lower) {
            score += 6.0;
        }
        if let Some(re) = &regex_matcher
            && (re.is_match(&sk.name) || re.is_match(&docs[idx]))
        {
            score += 8.0;
        }
        if score > 0.0 {
            scored.push((score, idx));
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| skills[a.1].name.cmp(&skills[b.1].name)));
    scored.into_iter().take(limit).map(|(_, idx)| &skills[idx]).collect()
}

/// 是否应把技能目录折叠成检索模式：`Some(0)` 强制全量列出，`Some(n)` 超过 n 个折叠，`None` 用默认阈值。
pub(crate) fn should_defer_skills(settings: &SkillsSettings, skills: &[SkillInfo]) -> bool {
    match settings.defer_threshold {
        Some(0) => false,
        Some(n) => skills.len() > n as usize,
        None => {
            skills.len() > DEFAULT_SKILL_DEFER_THRESHOLD
                || skills
                    .iter()
                    .map(|sk| sk.name.chars().count() + sk.description.chars().count().min(MAX_SKILL_DESC_CHARS) + 4)
                    .sum::<usize>()
                    > MAX_INLINE_SKILL_CHARS
        }
    }
}

pub struct FsSkillCatalog {
    paths: AppPaths,
    config: Option<Arc<ConfigStore>>,
    cache: Mutex<HashMap<PathBuf, (Instant, Vec<SkillInfo>)>>,
}

impl FsSkillCatalog {
    pub fn new(paths: AppPaths) -> Self {
        Self { paths, config: None, cache: Mutex::new(HashMap::new()) }
    }

    pub fn with_config(paths: AppPaths, config: Arc<ConfigStore>) -> Self {
        Self { paths, config: Some(config), cache: Mutex::new(HashMap::new()) }
    }

    /// 技能目录或同步状态变化后立即清空目录扫描缓存。
    pub fn invalidate(&self) {
        self.cache.lock().clear();
    }

    fn settings(&self) -> SkillsSettings {
        self.config.as_ref().map(|c| c.get().skills.clone()).unwrap_or_default()
    }

    fn roots(&self, workspace: &Path, settings: &SkillsSettings) -> Vec<(PathBuf, bool)> {
        let mut raw = vec![
            (workspace.join(".dajieguo/skills"), true),
            (workspace.join(".agents/skills"), true),
            (workspace.join(".claude/skills"), true),
        ];
        if let Some(hub) = settings.hub_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            raw.push((crate::tools::expand_tilde(hub), false));
        }
        raw.push((self.paths.skills_dir(), false));
        if let Some(home) = dirs::home_dir() {
            raw.push((home.join(".agents/skills"), false));
            raw.push((home.join(".claude/skills"), false));
        }
        for extra in &settings.load_dirs {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                raw.push((crate::tools::expand_tilde(trimmed), false));
            }
        }
        let mut seen = HashSet::new();
        let mut roots = Vec::with_capacity(raw.len());
        for (path, project) in raw {
            let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.insert(key) {
                roots.push((path, project));
            }
        }
        roots
    }

    fn scan_cached(&self, root: &Path, project: bool) -> Vec<SkillInfo> {
        if let Some((at, v)) = self.cache.lock().get(root)
            && at.elapsed() < CACHE_TTL
        {
            return v.clone();
        }
        let v = scan_dir(root, project);
        let mut cache = self.cache.lock();
        // 顺手驱逐过期条目，避免临时 worktree 路径无限累积。
        if cache.len() >= 32 {
            cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        }
        cache.insert(root.to_path_buf(), (Instant::now(), v.clone()));
        v
    }
}

fn scan_dir(root: &Path, project: bool) -> Vec<SkillInfo> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        let file = dir.join("SKILL.md");
        if !file.is_file() {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let (meta, _) = split_frontmatter(&text);
        let fallback = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let name = meta.get("name").cloned().filter(|n| !n.is_empty()).unwrap_or(fallback);
        let description = meta.get("description").cloned().unwrap_or_default();
        out.push(SkillInfo {
            name,
            description: description.split_whitespace().collect::<Vec<_>>().join(" "),
            path: file,
            project,
            builtin: false,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// 返回 (头部键值, 正文)。头部只支持单行值与 `>` / `|` 折叠块。
pub(crate) fn split_frontmatter(text: &str) -> (HashMap<String, String>, &str) {
    let mut meta = HashMap::new();
    let trimmed = text.trim_start_matches('\u{feff}');
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (meta, trimmed);
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let Some(end) = rest.find("\n---") else {
        return (meta, trimmed);
    };
    let head = &rest[..end];
    // 只去掉闭合分隔线后的换行，不能剥掉正文首行的 Markdown 列表符号或水平线
    let body = rest[end + 4..].trim_start_matches(['\r', '\n']);

    let mut key: Option<String> = None;
    for line in head.lines() {
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if indented {
            if let Some(k) = &key {
                let entry: &mut String = meta.entry(k.clone()).or_default();
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(line.trim());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_string();
            let v = v.trim();
            let v = if matches!(v, ">" | "|" | ">-" | "|-") {
                String::new()
            } else {
                v.trim_matches(['"', '\'']).to_string()
            };
            meta.insert(k.clone(), v);
            key = Some(k);
        }
    }
    (meta, body)
}

struct BuiltinSkill {
    info: SkillInfo,
    body: String,
}

const BUILTIN_SOURCES: [(&str, &str); 5] = [
    ("office-documents", include_str!("builtin_skills/office-documents.md")),
    ("spreadsheet-analysis", include_str!("builtin_skills/spreadsheet-analysis.md")),
    ("meeting-notes", include_str!("builtin_skills/meeting-notes.md")),
    ("research-report", include_str!("builtin_skills/research-report.md")),
    ("file-organization", include_str!("builtin_skills/file-organization.md")),
];

/// 内置技能用单段合成文件名：parent 为空，避免 `skill` 工具把假目录当作 Base directory 展示给模型去读。
fn builtin_skills() -> &'static [BuiltinSkill] {
    static BUILTINS: OnceLock<Vec<BuiltinSkill>> = OnceLock::new();
    BUILTINS.get_or_init(|| {
        BUILTIN_SOURCES
            .iter()
            .map(|(file_stem, raw)| {
                let (meta, body) = split_frontmatter(raw);
                let name = meta.get("name").cloned().filter(|n| !n.is_empty()).unwrap_or_else(|| file_stem.to_string());
                let description = meta.get("description").cloned().unwrap_or_default();
                BuiltinSkill {
                    info: SkillInfo {
                        path: PathBuf::from(format!(".builtin-skill-{file_stem}.md")),
                        name,
                        description: description.split_whitespace().collect::<Vec<_>>().join(" "),
                        project: false,
                        builtin: true,
                    },
                    body: body.trim().to_string(),
                }
            })
            .collect()
    })
}

/// 返回所有内置技能的信息与正文，供技能管理页展示与预览。
pub(crate) fn builtin_skill_entries() -> Vec<(SkillInfo, String)> {
    builtin_skills().iter().map(|b| (b.info.clone(), b.body.clone())).collect()
}

impl SkillCatalog for FsSkillCatalog {
    fn list(&self, workspace: &Path) -> Vec<SkillInfo> {
        let settings = self.settings();
        let disabled: HashSet<&str> = settings.disabled.iter().map(String::as_str).collect();
        let mut seen: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for (root, project) in self.roots(workspace, &settings) {
            for s in self.scan_cached(&root, project) {
                if !seen.contains(&s.name) {
                    seen.push(s.name.clone());
                    if !disabled.contains(s.name.as_str()) {
                        out.push(s);
                    }
                }
            }
        }
        for b in builtin_skills() {
            if !seen.contains(&b.info.name) && !disabled.contains(b.info.name.as_str()) {
                out.push(b.info.clone());
            }
        }
        out
    }

    fn load(&self, workspace: &Path, name: &str) -> Option<SkillContent> {
        let info = self.list(workspace).into_iter().find(|s| s.name == name)?;
        if let Some(b) = builtin_skills().iter().find(|b| b.info.name == info.name && b.info.path == info.path) {
            return Some(SkillContent { info, body: b.body.clone() });
        }
        let text = std::fs::read_to_string(&info.path).ok()?;
        let (_, body) = split_frontmatter(&text);
        Some(SkillContent { info, body: body.trim().to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("djg-skills-{}", djg_core::new_id()));
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn builtin_skills_listed_and_loadable() {
        let tmp = TempDir::new();
        let workspace = tmp.0.join("workspace");
        let home = tmp.0.join("home");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let catalog = FsSkillCatalog::new(AppPaths::at(home));
        let listed = catalog.list(&workspace);

        for (file_stem, raw) in BUILTIN_SOURCES {
            let (meta, body) = split_frontmatter(raw);
            assert_eq!(meta.get("name").map(String::as_str), Some(file_stem));
            assert!(meta.get("description").is_some_and(|d| !d.trim().is_empty()));
            assert!(body.trim().len() > 200);

            let matches: Vec<_> = listed.iter().filter(|s| s.name == file_stem).collect();
            assert_eq!(matches.len(), 1, "内置技能应在清单中出现一次: {file_stem}");
            let info = matches[0];
            assert_eq!(info.description, meta["description"]);
            assert!(info.description.chars().count() <= 200);
            assert!(!info.project);
            // 合成路径为不存在的单段相对路径，parent 为空，skill 工具不会给出误导性的 Base directory。
            assert!(!info.path.is_absolute());
            assert!(info.path.parent().is_some_and(|p| p.as_os_str().is_empty()));
            assert!(!info.path.exists());

            let loaded = catalog.load(&workspace, file_stem).expect("load builtin skill");
            assert_eq!(loaded.info.name, file_stem);
            assert_eq!(loaded.body, body.trim());
            assert!(!loaded.body.is_empty());
        }
    }

    #[test]
    fn user_skill_overrides_builtin() {
        let tmp = TempDir::new();
        let workspace = tmp.0.join("workspace");
        let skill_dir = workspace.join(".dajieguo/skills/office-documents");
        std::fs::create_dir_all(&skill_dir).expect("create user skill dir");
        let skill_file = skill_dir.join("SKILL.md");
        std::fs::write(
            &skill_file,
            "---\nname: office-documents\ndescription: 用户自己的办公文档技能\n---\n\n用户自定义正文\n",
        )
        .expect("write user skill");

        let catalog = FsSkillCatalog::new(AppPaths::at(tmp.0.join("home")));
        let listed = catalog.list(&workspace);
        let matches: Vec<_> = listed.iter().filter(|s| s.name == "office-documents").collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, skill_file);
        assert_eq!(matches[0].description, "用户自己的办公文档技能");

        let loaded = catalog.load(&workspace, "office-documents").expect("load user override");
        assert_eq!(loaded.body, "用户自定义正文");
        assert_eq!(loaded.info.path, skill_file);

        let other = catalog.load(&workspace, "spreadsheet-analysis").expect("other builtin still available");
        assert!(other.body.contains("office_write"));
    }

    #[test]
    fn directory_scanning_unaffected() {
        let tmp = TempDir::new();
        let workspace = tmp.0.join("workspace");
        let root = workspace.join(".agents/skills");
        std::fs::create_dir_all(root.join("alpha")).expect("create alpha dir");
        std::fs::create_dir_all(root.join("beta")).expect("create beta dir");
        std::fs::create_dir_all(root.join("no-skill-md")).expect("create empty skill dir");
        std::fs::write(
            root.join("alpha/SKILL.md"),
            "---\nname: alpha-skill\ndescription: 测试目录扫描\n---\n\nAlpha 正文\n",
        )
        .expect("write alpha");
        std::fs::write(root.join("beta/SKILL.md"), "---\ndescription: 无 name 回退目录名\n---\n\nBeta 正文\n")
            .expect("write beta");

        let scanned = scan_dir(&root, true);
        assert_eq!(scanned.len(), 2);
        assert_eq!(scanned[0].name, "alpha-skill");
        assert_eq!(scanned[1].name, "beta");
        assert!(scanned.iter().all(|s| s.project && s.path.is_file()));

        let catalog = FsSkillCatalog::new(AppPaths::at(tmp.0.join("home")));
        let listed = catalog.list(&workspace);
        for name in ["alpha-skill", "beta"] {
            let info = listed.iter().find(|s| s.name == name).expect("directory skill listed");
            assert!(info.path.starts_with(&root));
            assert!(catalog.load(&workspace, name).is_some());
        }
    }

    #[test]
    fn custom_hub_load_dirs_and_disabled() {
        let tmp = TempDir::new();
        let workspace = tmp.0.join("workspace");
        let app_home = tmp.0.join("app");
        let hub = tmp.0.join("custom-hub");
        let extra = tmp.0.join("extra-load");
        for (root, slug, name) in
            [(&hub, "hub-only", "djg-test-hub-only"), (&extra, "extra-only", "djg-test-extra-only")]
        {
            let dir = root.join(slug);
            std::fs::create_dir_all(&dir).expect("create skill dir");
            std::fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: 自定义目录测试\n---\n\n正文 {name}\n"),
            )
            .expect("write SKILL.md");
        }
        std::fs::create_dir_all(&workspace).expect("create workspace");

        let paths = AppPaths::at(app_home);
        paths.ensure().expect("ensure app paths");
        let config = ConfigStore::open(paths.clone());
        config
            .update(|c| {
                c.skills.hub_dir = Some(hub.display().to_string());
                c.skills.load_dirs = vec![extra.display().to_string()];
            })
            .expect("update skills config");

        let catalog = FsSkillCatalog::with_config(paths, config.clone());
        assert!(catalog.list(&workspace).iter().any(|s| s.name == "djg-test-hub-only"));
        assert!(
            catalog.load(&workspace, "djg-test-extra-only").is_some_and(|s| s.body.contains("djg-test-extra-only"))
        );

        config.update(|c| c.skills.disabled.push("djg-test-extra-only".to_string())).expect("disable skill");
        catalog.invalidate();
        assert!(!catalog.list(&workspace).iter().any(|s| s.name == "djg-test-extra-only"));
        assert!(catalog.load(&workspace, "djg-test-extra-only").is_none());
    }

    fn info(name: &str, description: &str) -> SkillInfo {
        SkillInfo {
            name: name.to_string(),
            description: description.to_string(),
            path: PathBuf::from(format!("/tmp/skills/{name}/SKILL.md")),
            project: false,
            builtin: false,
        }
    }

    #[test]
    fn rank_skills_prefers_exact_name_and_matches_keywords() {
        let skills = vec![
            info("pdf-tools", "Merge, split and extract text from PDF files"),
            info("pdf", "Read and summarize PDF documents"),
            info("meeting-notes", "Turn transcripts into meeting minutes and action items"),
        ];
        let exact = rank_skills(&skills, "pdf", 8);
        assert_eq!(exact.first().map(|s| s.name.as_str()), Some("pdf"));

        let by_desc = rank_skills(&skills, "action items transcript", 8);
        assert_eq!(by_desc.first().map(|s| s.name.as_str()), Some("meeting-notes"));

        let cjk = vec![info("weekly-report", "生成团队周报与数据汇总"), info("other", "unrelated cooking recipes")];
        assert_eq!(rank_skills(&cjk, "周报", 5).first().map(|s| s.name.as_str()), Some("weekly-report"));

        assert_eq!(rank_skills(&skills, "*", 2).len(), 2);
        assert!(rank_skills(&skills, "zzzznonexistentterm", 5).is_empty());
        assert!(rank_skills(&skills, "pdf", 0).is_empty());
    }

    #[test]
    fn should_defer_skills_respects_threshold_modes() {
        let few: Vec<SkillInfo> = (0..24).map(|i| info(&format!("s-{i}"), "short desc")).collect();
        let many: Vec<SkillInfo> = (0..25).map(|i| info(&format!("s-{i}"), "short desc")).collect();
        let auto = SkillsSettings::default();
        assert!(!should_defer_skills(&auto, &few));
        assert!(should_defer_skills(&auto, &many));

        let off = SkillsSettings { defer_threshold: Some(0), ..Default::default() };
        let huge: Vec<SkillInfo> = (0..500).map(|i| info(&format!("s-{i}"), "desc")).collect();
        assert!(!should_defer_skills(&off, &huge));

        let custom = SkillsSettings { defer_threshold: Some(3), ..Default::default() };
        assert!(!should_defer_skills(&custom, &few[..3]));
        assert!(should_defer_skills(&custom, &few[..4]));

        let long_desc = "x".repeat(600);
        // 内联时单条描述按 MAX_SKILL_DESC_CHARS(200) 截断：8 条约 1.6k 字不超 4k，20 条约 4.1k 字触发折叠
        let narrow_wide: Vec<SkillInfo> = (0..8).map(|i| info(&format!("s-{i}"), &long_desc)).collect();
        assert!(!should_defer_skills(&auto, &narrow_wide));
        let wide: Vec<SkillInfo> = (0..20).map(|i| info(&format!("s-{i}"), &long_desc)).collect();
        assert!(should_defer_skills(&auto, &wide));
    }
}
