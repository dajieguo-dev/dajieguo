use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// SKILL.md 的路径。
    pub path: PathBuf,
    /// 来自用户目录还是项目目录。
    pub project: bool,
    /// 应用内置技能：不对应磁盘上的 SKILL.md。
    pub builtin: bool,
}

#[derive(Clone, Debug)]
pub struct SkillContent {
    pub info: SkillInfo,
    pub body: String,
}

pub trait SkillCatalog: Send + Sync {
    fn list(&self, workspace: &Path) -> Vec<SkillInfo>;
    fn load(&self, workspace: &Path, name: &str) -> Option<SkillContent>;
}

/// 技能正文与所在目录的摘要：目录变化（如同名覆盖来源切换）也会触发重新加载。
pub fn skill_body_digest(base_dir: Option<&str>, body: &str) -> String {
    crate::tool::content_digest(format!("{}\n{body}", base_dir.unwrap_or("")).as_bytes())
}

/// 生成 `skill` 工具的正文加载结果：首行内嵌正文与目录摘要，即使输出超长被截断，去重判断也不受影响。
pub fn format_skill_loaded_output(name: &str, base_dir: Option<&str>, body: &str) -> String {
    let digest = skill_body_digest(base_dir, body);
    match base_dir {
        Some(dir) => format!("Skill `{name}` loaded [body:{digest}]. Base directory for this skill: {dir}\n\n{body}"),
        None => format!("Skill `{name}` loaded [body:{digest}].\n\n{body}"),
    }
}

/// 从库存的 `skill` 工具输出解析 `(技能名, 正文摘要)`（只读首行，兼容末尾被追加截断提示的情况）。
pub(crate) fn parse_skill_loaded_output(content: &str) -> Option<(&str, &str)> {
    let rest = content.strip_prefix("Skill `")?;
    let (name, tail) = rest.split_once("` loaded [body:")?;
    let (digest, _) = tail.split_once("].")?;
    if name.is_empty() || digest.is_empty() {
        return None;
    }
    Some((name, digest))
}
