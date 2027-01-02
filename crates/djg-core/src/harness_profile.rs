//! Harness Profile 最小格式（T22）：与 `ModelProfile` 和工作流模板完全分开。
//!
//! 只允许声明式地**收窄**本机授权与限额：
//! - 支持版本、名称、已注册驱动 ID、工具限制、最大步数、最大并发工具数；
//! - 拒绝未知字段（`deny_unknown_fields`）、未知版本、未知驱动与非法限额（如 `0`）；
//! - 不能通过配置安装代码、提供密钥、放宽沙箱或启动服务。

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// 首版唯一支持的 Profile 格式版本。
pub const HARNESS_PROFILE_VERSION: u32 = 1;

/// 默认最大步数上限（防呆校验用）。
pub const MAX_PROFILE_STEPS: usize = 500;
/// 默认最大并发工具数上限。
pub const MAX_PROFILE_PARALLEL_TOOLS: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessProfile {
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    /// 省略表示不额外限制；显式空集合表示禁止全部工具。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_tools: Option<BTreeSet<String>>,
    /// 禁止的工具名集合（优先于 `allow_tools`）。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub deny_tools: BTreeSet<String>,
    /// 每次都必须人工确认的工具名集合。
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub confirm_tools: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_tools: Option<usize>,
}

/// Profile 校验失败的带字段名错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileError {
    pub field: &'static str,
    pub message: String,
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ProfileError {}

impl HarnessProfile {
    /// 内置 `minimal` 配置：最小工具集与保守并发。
    pub fn builtin_minimal() -> Self {
        Self {
            version: HARNESS_PROFILE_VERSION,
            name: "minimal".into(),
            driver: None,
            allow_tools: Some(["read", "ls", "grep"].into_iter().map(str::to_owned).collect()),
            deny_tools: BTreeSet::new(),
            confirm_tools: BTreeSet::new(),
            max_steps: Some(20),
            max_parallel_tools: Some(2),
        }
    }

    /// 内置 `reviewer` 配置：只读审查，禁用写入与命令执行。
    pub fn builtin_reviewer() -> Self {
        Self {
            version: HARNESS_PROFILE_VERSION,
            name: "reviewer".into(),
            driver: Some("reviewer".into()),
            allow_tools: Some(["read", "ls", "grep"].into_iter().map(str::to_owned).collect()),
            deny_tools: ["edit", "write", "bash", "delete"].into_iter().map(str::to_owned).collect(),
            confirm_tools: BTreeSet::new(),
            max_steps: Some(30),
            max_parallel_tools: Some(4),
        }
    }

    /// 内置 `plan-execute-verify` 配置：写操作与命令需确认，限制步数与并发（本身不附带独立验证器）。
    pub fn builtin_plan_execute_verify() -> Self {
        Self {
            version: HARNESS_PROFILE_VERSION,
            name: "plan-execute-verify".into(),
            driver: None,
            allow_tools: None,
            deny_tools: BTreeSet::new(),
            confirm_tools: ["edit", "write", "bash"].into_iter().map(str::to_owned).collect(),
            max_steps: Some(40),
            max_parallel_tools: Some(4),
        }
    }

    /// 校验版本、名称、驱动白名单与限额范围，失败时返回带字段名的错误。
    pub fn validate(&self, known_drivers: &[&str]) -> Result<(), ProfileError> {
        if self.version != HARNESS_PROFILE_VERSION {
            return Err(ProfileError {
                field: "version",
                message: format!("unsupported version {} (expected {HARNESS_PROFILE_VERSION})", self.version),
            });
        }
        if self.name.trim().is_empty() {
            return Err(ProfileError { field: "name", message: "name must not be empty".into() });
        }
        if let Some(driver) = &self.driver {
            if driver.trim().is_empty() {
                return Err(ProfileError { field: "driver", message: "driver must not be empty".into() });
            }
            if !known_drivers.is_empty() && !known_drivers.contains(&driver.as_str()) {
                return Err(ProfileError { field: "driver", message: format!("unknown driver '{driver}'") });
            }
        }
        for (field, names) in [
            ("allow_tools", self.allow_tools.as_ref()),
            ("deny_tools", Some(&self.deny_tools)),
            ("confirm_tools", Some(&self.confirm_tools)),
        ] {
            if names.is_some_and(|ns| ns.iter().any(|n| !Self::valid_tool_name(n))) {
                return Err(ProfileError { field, message: "invalid tool name".into() });
            }
        }
        if let Some(steps) = self.max_steps
            && (steps == 0 || steps > MAX_PROFILE_STEPS)
        {
            return Err(ProfileError {
                field: "max_steps",
                message: format!("must be in 1..={MAX_PROFILE_STEPS}, got {steps}"),
            });
        }
        if let Some(par) = self.max_parallel_tools
            && (par == 0 || par > MAX_PROFILE_PARALLEL_TOOLS)
        {
            return Err(ProfileError {
                field: "max_parallel_tools",
                message: format!("must be in 1..={MAX_PROFILE_PARALLEL_TOOLS}, got {par}"),
            });
        }
        Ok(())
    }

    /// 用户可见的 Profile 说明（不新增序列化字段，避免破坏 `deny_unknown_fields` 的兼容性格式）。
    pub fn description(&self) -> &'static str {
        match self.name.as_str() {
            "minimal" => ::djg_l10n::t!("最小工具集（read、ls、grep）与保守的步数、并发上限预设，不附带独立验证器。"),
            "reviewer" => {
                ::djg_l10n::t!("只读审查驱动预设，仅允许 read、ls、grep 并限制步数与并发，不附带独立验证器。")
            }
            "plan-execute-verify" => ::djg_l10n::t!(
                "写操作与命令确认及步数（40）、并发（4）限制预设，本身不附带独立验证器；结果验证需配合宿主 VerificationSpec / CLI 验证参数，未配置时验证等级为未验证。"
            ),
            _ => ::djg_l10n::t!("自定义 Harness Profile：声明式收窄工具规则、步数与并发上限，不附带独立验证器。"),
        }
    }

    pub fn valid_tool_name(name: &str) -> bool {
        !name.is_empty()
            && !name.contains([',', '*', '?', '[', ']'])
            && !name.contains(char::is_control)
            && !name.contains(char::is_whitespace)
    }

    /// 按工具名交集/差集语义判断该 Profile 是否允许调用某工具。
    pub fn allows_tool(&self, name: &str) -> bool {
        if self.deny_tools.contains(name) {
            return false;
        }
        self.allow_tools.as_ref().is_none_or(|allowed| allowed.contains(name))
    }

    /// 限额作用于每次读取的宿主设置，不改写配置，也不能提高宿主上限。
    pub fn restrict_settings(&self, settings: &mut crate::RuntimeSettings) {
        if let Some(limit) = self.max_steps {
            settings.max_steps = settings.max_steps.min(limit as u32);
        }
        if let Some(limit) = self.max_parallel_tools {
            settings.max_parallel_tools = settings.max_parallel_tools.min(limit);
        }
    }

    pub fn restrict_allow(&self, other: Option<&BTreeSet<String>>) -> Option<BTreeSet<String>> {
        match (&self.allow_tools, other) {
            (Some(a), Some(b)) => Some(a.intersection(b).cloned().collect()),
            (a, b) => a.clone().or_else(|| b.cloned()),
        }
    }

    /// 与另一份 Profile 合并（收窄交集，限额取最小值）。
    pub fn intersect(&self, other: &Self) -> Self {
        let allow_tools = self.restrict_allow(other.allow_tools.as_ref());
        let mut deny_tools = self.deny_tools.clone();
        deny_tools.extend(other.deny_tools.iter().cloned());
        let mut confirm_tools = self.confirm_tools.clone();
        confirm_tools.extend(other.confirm_tools.iter().cloned());
        let min_opt = |a: Option<usize>, b: Option<usize>| match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        };
        Self {
            version: HARNESS_PROFILE_VERSION,
            name: format!("{}+{}", self.name, other.name),
            driver: self.driver.clone().or_else(|| other.driver.clone()),
            allow_tools,
            deny_tools,
            confirm_tools,
            max_steps: min_opt(self.max_steps, other.max_steps),
            max_parallel_tools: min_opt(self.max_parallel_tools, other.max_parallel_tools),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtins_are_valid_and_enforce_expected_tool_rules() {
        for p in [
            HarnessProfile::builtin_minimal(),
            HarnessProfile::builtin_reviewer(),
            HarnessProfile::builtin_plan_execute_verify(),
        ] {
            assert!(p.validate(&[]).is_ok(), "builtin {} must be valid", p.name);
        }
        let rev = HarnessProfile::builtin_reviewer();
        assert!(rev.allows_tool("read"));
        assert!(!rev.allows_tool("edit"));
        assert!(!rev.allows_tool("bash"));

        let pev = HarnessProfile::builtin_plan_execute_verify();
        assert!(pev.confirm_tools.contains("edit"));
        assert!(pev.confirm_tools.contains("bash"));
    }

    #[test]
    fn rejects_unknown_fields_version_driver_and_invalid_limits() {
        // 拒绝未知字段（不能塞入密钥或放宽沙箱）
        assert!(
            serde_json::from_value::<HarnessProfile>(json!({
                "version": 1,
                "name": "bad",
                "api_key": "sk-xxx"
            }))
            .is_err()
        );

        let mut p = HarnessProfile::builtin_minimal();
        p.version = 99;
        assert_eq!(p.validate(&[]).unwrap_err().field, "version");

        p.version = 1;
        p.driver = Some("mystery".into());
        assert_eq!(p.validate(&["default"]).unwrap_err().field, "driver");

        p.driver = None;
        p.max_steps = Some(0);
        assert_eq!(p.validate(&[]).unwrap_err().field, "max_steps");

        p.max_steps = Some(10);
        p.max_parallel_tools = Some(0);
        assert_eq!(p.validate(&[]).unwrap_err().field, "max_parallel_tools");
    }

    #[test]
    fn disjoint_allow_lists_deny_everything_even_after_roundtrip() {
        let a = HarnessProfile::builtin_minimal();
        let b: HarnessProfile =
            serde_json::from_value(json!({"version":1,"name":"other","allow_tools":["edit"]})).unwrap();
        let merged: HarnessProfile = serde_json::from_value(serde_json::to_value(a.intersect(&b)).unwrap()).unwrap();
        for tool in ["read", "edit", "bash"] {
            assert!(!merged.allows_tool(tool));
            assert!(!merged.intersect(&a).allows_tool(tool));
        }
    }

    #[test]
    fn intersect_narrows_tools_and_takes_min_limits() {
        let a = HarnessProfile::builtin_minimal();
        let b = HarnessProfile {
            version: 1,
            name: "tight".into(),
            driver: None,
            allow_tools: Some(["read", "edit"].into_iter().map(str::to_owned).collect()),
            deny_tools: ["grep"].into_iter().map(str::to_owned).collect(),
            confirm_tools: BTreeSet::new(),
            max_steps: Some(5),
            max_parallel_tools: Some(8),
        };
        let merged = a.intersect(&b);
        assert!(merged.allows_tool("read"));
        assert!(!merged.allows_tool("edit"));
        assert!(!merged.allows_tool("grep"));
        assert_eq!(merged.max_steps, Some(5));
        assert_eq!(merged.max_parallel_tools, Some(2));
    }
}
