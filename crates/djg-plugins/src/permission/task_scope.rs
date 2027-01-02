//! 按根会话 ID 隔离的任务范围策略：复用 `ScopeRules` 的 fail-closed 语义，不污染同进程其他会话。
//!
//! 规则来源是 `djg_core::task_spec` 的全局范围注册表，以根会话 ID（`PolicyEnv.root` / `SessionMeta::root_id`）
//! 为键。子任务的 `root_id` 与 `PolicyEnv.root` 都指向根会话，因此子任务天然继承且不扩权。

use std::collections::BTreeSet;
use std::sync::Arc;

use djg_core::task_spec::{ScopeSpec, task_scope_for_root};
use djg_core::tool::ToolFilter;
use djg_core::{PendingToolCall, SessionMeta, Tool};

use super::{PermissionPolicy, PolicyEnv, Restriction, ScopeRules};

/// 把 `ScopeSpec` 转成现有的 `ScopeRules`（域名列表转集合）。
pub fn scope_rules_of(scope: &ScopeSpec) -> ScopeRules {
    ScopeRules {
        writable_paths: scope.writable_paths.clone(),
        allowed_hosts: scope.allowed_hosts.as_ref().map(|hosts| hosts.iter().cloned().collect::<BTreeSet<_>>()),
        forbid_interaction: scope.forbid_interaction,
    }
}

/// 按根会话 ID 查出当前生效的 `ScopeRules`。
pub fn rules_for_root(root_session_id: &str) -> Option<ScopeRules> {
    task_scope_for_root(root_session_id).map(|scope| scope_rules_of(&scope))
}

/// 无状态的按会话任务范围策略，可同时注册为 `ToolFilter` 与 `PermissionPolicy`。
#[derive(Clone, Copy, Debug, Default)]
pub struct TaskScopePolicy;

impl ToolFilter for TaskScopePolicy {
    fn allows(&self, tool: &dyn Tool, meta: &SessionMeta) -> bool {
        rules_for_root(&meta.root_id()).is_none_or(|rules| rules.allows(tool, meta))
    }
}

impl PermissionPolicy for TaskScopePolicy {
    fn id(&self) -> &str {
        "access.task_scope"
    }

    fn revision(&self) -> u64 {
        djg_core::task_spec::task_scope_revision()
    }

    fn check(&self, call: &PendingToolCall, env: &PolicyEnv) -> Restriction {
        match rules_for_root(&env.root) {
            Some(rules) => rules.check(call, env),
            None => Restriction::Inherit,
        }
    }
}

/// 注册模型可见工具过滤器（执行权限由 `PermissionHook::decide` 内的范围检查兜底）。
pub(crate) fn tool_filter_plugin() -> crate::AppPlugin {
    crate::AppPlugin::new("task.scope", |mut b, _services| {
        let filter = Arc::new(TaskScopePolicy);
        b.tool_filter(filter);
        Ok(b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::PolicyEnv;
    use djg_core::ToolIntent;
    use djg_core::task_spec::{ScopeSpec, register_task_scope};
    use djg_core::{PendingToolCall, ToolCall, ToolKind};
    use std::path::PathBuf;

    fn env_for(root: &str, workspace: &std::path::Path) -> PolicyEnv {
        PolicyEnv {
            mode: djg_core::PermissionMode::Auto,
            root_mode: djg_core::PermissionMode::Auto,
            sandbox_mode: djg_core::SandboxMode::WorkspaceWrite,
            unattended: true,
            child: false,
            network_allowed: true,
            workspace: workspace.to_path_buf(),
            linked: Vec::new(),
            sandbox_available: true,
            root: root.to_owned(),
        }
    }

    #[test]
    fn 范围按根会话隔离且子任务继承_守卫清理后恢复() {
        let ws = std::env::temp_dir();
        let root_a = format!("root-a-{}", djg_core::new_id());
        let root_b = format!("root-b-{}", djg_core::new_id());
        let policy = TaskScopePolicy;
        let edit_a = PendingToolCall {
            call: ToolCall { id: "c1".into(), name: "edit".into(), arguments: serde_json::json!({}) },
            kind: ToolKind::Edit,
            intent: ToolIntent::new("edit"),
        };
        let mut call_a = edit_a;
        call_a.intent.paths = vec![ws.join("allowed/a.txt")];
        let _guard = register_task_scope(
            &root_a,
            ScopeSpec { writable_paths: Some(vec![PathBuf::from("allowed")]), ..ScopeSpec::default() },
        );
        assert!(matches!(policy.check(&call_a, &env_for(&root_a, &ws)), Restriction::Inherit));
        assert!(matches!(policy.check(&call_a, &env_for(&root_b, &ws)), Restriction::Inherit));

        let mut outside = call_a.clone();
        outside.intent.paths = vec![ws.join("outside.txt")];
        assert!(matches!(policy.check(&outside, &env_for(&root_a, &ws)), Restriction::Deny(_)));
        assert!(matches!(policy.check(&outside, &env_for(&root_b, &ws)), Restriction::Inherit));

        // 子任务 env.root 指向根会话，所以继承根会话范围。
        let mut child_env = env_for(&root_a, &ws);
        child_env.child = true;
        assert!(matches!(policy.check(&outside, &child_env), Restriction::Deny(_)));
        drop(_guard);
        assert!(matches!(policy.check(&outside, &env_for(&root_a, &ws)), Restriction::Inherit));
    }

    #[test]
    fn 裸_permission_hook_执行层同样拒绝越界编辑与命令() {
        let base = std::env::temp_dir().join(format!("djg-scope-hook-{}", djg_core::new_id()));
        std::fs::create_dir_all(&base).unwrap();
        let config = crate::config::ConfigStore::open(crate::AppPaths::at(base.clone()));
        let hook = super::super::PermissionHook::new(config);
        let root = format!("hook-root-{}", djg_core::new_id());
        let outside = base.join("outside.txt");
        let call = PendingToolCall {
            call: ToolCall {
                id: "c9".into(),
                name: "edit".into(),
                arguments: serde_json::json!({"path": outside.display().to_string()}),
            },
            kind: ToolKind::Edit,
            intent: ToolIntent::new("edit").path(outside.clone()),
        };
        let mut e = env_for(&root, &base);
        e.sandbox_available = false;
        let _g = register_task_scope(
            &root,
            ScopeSpec {
                writable_paths: Some(vec![base.join("allowed")]),
                allowed_hosts: None,
                forbid_interaction: true,
            },
        );
        assert!(matches!(hook.decide(&call, &e), super::super::Decision::Deny(_)));
        // bash 类工具在收窄可写路径下 fail-closed。
        let bash_call = PendingToolCall {
            call: ToolCall {
                id: "b1".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command":"echo hi"}),
            },
            kind: ToolKind::Execute,
            intent: ToolIntent::new("bash").command("echo hi"),
        };
        assert!(matches!(hook.decide(&bash_call, &e), super::super::Decision::Deny(_)));
        drop(_g);
        std::fs::remove_dir_all(base).ok();
    }
}
