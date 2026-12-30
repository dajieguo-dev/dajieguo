//! `djg run --profile` 与 `--preview-profile` 辅助逻辑（T23）。
//!
//! 仅收窄权限与限额，不写回用户默认配置。

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use djg_core::HarnessProfile;
use djg_plugins::permission::ToolRules;

/// 解析内置名称（`minimal` / `reviewer` / `plan-execute-verify`）或显式 JSON Profile 文件。
pub fn load_profile(spec: &str) -> Result<HarnessProfile> {
    let profile = match spec {
        "minimal" => HarnessProfile::builtin_minimal(),
        "reviewer" => HarnessProfile::builtin_reviewer(),
        "plan-execute-verify" => HarnessProfile::builtin_plan_execute_verify(),
        other => {
            let path = Path::new(other);
            if !path.is_file() {
                bail!("unknown profile or missing file: {other}");
            }
            let text = std::fs::read_to_string(path).with_context(|| format!("read profile {other}"))?;
            serde_json::from_str::<HarnessProfile>(&text).with_context(|| format!("parse profile json {other}"))?
        }
    };
    profile.validate(&["default"]).map_err(|e| anyhow::anyhow!("invalid profile: {e}"))?;
    Ok(profile)
}

/// 将 Profile 与 CLI `--allow-tool` / `--deny-tool` / `--confirm-tool` 合并：
/// - `allow` 取交集（双方都指定且交集为空时返回 `Some(空集)`，禁用全部工具）；
/// - `deny` 与 `confirm` 取并集。
pub fn merge_tool_rules(profile: &HarnessProfile, allow: &[String], deny: &[String], confirm: &[String]) -> ToolRules {
    let cli_allow: BTreeSet<String> = allow.iter().cloned().collect();
    let only = match (profile.allow_tools.is_empty(), cli_allow.is_empty()) {
        (true, true) => None,
        (false, true) => Some(profile.allow_tools.iter().cloned().collect()),
        (true, false) => Some(cli_allow.into_iter().collect()),
        (false, false) => Some(profile.allow_tools.intersection(&cli_allow).cloned().collect()),
    };
    let mut merged_deny = profile.deny_tools.clone();
    merged_deny.extend(deny.iter().cloned());
    let mut merged_confirm = profile.confirm_tools.clone();
    merged_confirm.extend(confirm.iter().cloned());

    ToolRules { only, deny: merged_deny.into_iter().collect(), confirm: merged_confirm.into_iter().collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_builtin_profiles_and_rejects_unknown() {
        assert_eq!(load_profile("minimal").unwrap().name, "minimal");
        assert_eq!(load_profile("reviewer").unwrap().name, "reviewer");
        assert_eq!(load_profile("plan-execute-verify").unwrap().name, "plan-execute-verify");
        assert!(load_profile("does-not-exist").is_err());
    }

    #[test]
    fn merge_tool_rules_intersects_allow_and_unions_deny_confirm() {
        let rev = load_profile("reviewer").unwrap();
        // 交集为空 -> Some(空集)，禁用全部工具
        let rules = merge_tool_rules(&rev, &["bash".into()], &[], &[]);
        assert_eq!(rules.only, Some(Default::default()));

        // 有交集 + 合并 deny/confirm
        let rules = merge_tool_rules(&rev, &["read".into(), "edit".into()], &["mcp".into()], &["read".into()]);
        assert_eq!(rules.only.unwrap(), ["read".to_string()].into_iter().collect());
        assert!(rules.deny.contains("mcp"));
        assert!(rules.deny.contains("edit"));
        assert!(rules.confirm.contains("read"));
    }
}
