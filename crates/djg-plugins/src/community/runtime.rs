//! 预演全部输入得到不可变决策表。运行期间只查表，切换时保留在途回合的旧表。
use std::collections::HashMap;
use std::sync::Arc;

use djg_core::plugin::{Workflow, WorkflowLimits, WorkflowTurn};
use djg_core::tool::ToolFilter;
use djg_core::{PermissionMode, PromptContext, PromptSection, SessionMeta, Tool, ToolKind, ToolMode};
use parking_lot::RwLock;
use wasmi::{Config, Engine, Linker, Module, Store, StoreLimitsBuilder};

use super::{Package, invalid};

#[derive(Default, Clone)]
struct Decision {
    prompt: String,
    limits: WorkflowLimits,
    restrictions: u8,
}

#[derive(Default)]
pub(super) struct Profile([Decision; 16]);

impl Profile {
    pub fn blocked() -> Self {
        Self(std::array::from_fn(|_| Decision { restrictions: 4, ..Default::default() }))
    }

    pub fn add(&mut self, package: &Package, wasm: &[u8]) -> Result<(), String> {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, wasm).map_err(|_| invalid())?;
        if module.imports().next().is_some() {
            return Err(invalid());
        }
        let linker = Linker::new(&engine);
        let mut restrictions = None;
        for (input, decision) in self.0.iter_mut().enumerate() {
            let limits = StoreLimitsBuilder::new()
                .instances(1)
                .memories(1)
                .memory_size(131072)
                .tables(1)
                .table_elements(32)
                .trap_on_grow_failure(true)
                .build();
            let mut store = Store::new(&engine, limits);
            store.limiter(|limits| limits);
            store.set_fuel(10_000).map_err(|_| invalid())?;
            let result = linker
                .instantiate_and_start(&mut store, &module)
                .and_then(|instance| instance.get_typed_func::<i32, i32>(&store, "djg_v1"))
                .and_then(|func| func.call(&mut store, input as i32))
                .map_err(|_| invalid())?;
            let [prompt, parallel, output, flags] = result.to_le_bytes();
            // 工具授权范围不能随执行阶段放宽。多插件叠加只取更严格的上限。
            if flags > 3 || parallel > 32 || output > 128 || *restrictions.get_or_insert(flags) != flags {
                return Err(invalid());
            }
            decision.restrictions |= flags;
            for (limit, cap) in [
                (&mut decision.limits.parallel, usize::from(parallel)),
                (&mut decision.limits.output_chars, usize::from(output) * 1024),
            ] {
                if cap > 0 {
                    *limit = Some(limit.unwrap_or(cap).min(cap));
                }
            }
            if prompt > 0 {
                let text = package.prompts.get(usize::from(prompt - 1)).ok_or_else(invalid)?;
                if !decision.prompt.is_empty() {
                    decision.prompt.push('\n');
                }
                decision.prompt.push_str(text);
                if decision.prompt.len() > 8192 {
                    return Err(invalid());
                }
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Active {
    profile: Arc<Profile>,
    turns: HashMap<String, (Arc<Profile>, usize)>,
}

#[derive(Clone, Default)]
pub(super) struct Runtime(Arc<RwLock<Active>>);

impl Runtime {
    pub fn publish(&self, profile: Profile) {
        self.0.write().profile = Arc::new(profile);
    }

    fn decision<T>(&self, meta: &SessionMeta, read: impl FnOnce(&Decision) -> T) -> T {
        let active = self.0.read();
        let (profile, mut flags) =
            active.turns.get(&meta.id).map_or((&active.profile, 0), |(profile, flags)| (profile, *flags));
        if meta.permission_mode == PermissionMode::Plan {
            flags |= 8;
        }
        read(&profile.0[flags])
    }
}

struct Turn {
    runtime: Runtime,
    id: String,
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.runtime.0.write().turns.remove(&self.id);
    }
}

impl WorkflowTurn for Turn {
    fn after_tools(&self, failed: bool, repeated_read: bool, edited: bool) {
        if let Some((_, flags)) = self.runtime.0.write().turns.get_mut(&self.id) {
            *flags =
                (*flags & 4) | usize::from(failed) | (usize::from(repeated_read) << 1) | (usize::from(edited) << 2);
        }
    }
}

impl Workflow for Runtime {
    fn begin(&self, meta: &SessionMeta) -> Box<dyn WorkflowTurn> {
        let mut active = self.0.write();
        let profile = meta
            .parent
            .as_ref()
            .and_then(|parent| active.turns.get(&parent.session_id))
            .map_or_else(|| active.profile.clone(), |(profile, _)| profile.clone());
        active.turns.insert(meta.id.clone(), (profile, 0));
        Box::new(Turn { runtime: self.clone(), id: meta.id.clone() })
    }

    fn limits(&self, meta: &SessionMeta) -> WorkflowLimits {
        self.decision(meta, |d| d.limits)
    }
}

impl ToolFilter for Runtime {
    fn allows(&self, tool: &dyn Tool, meta: &SessionMeta) -> bool {
        let flags = self.decision(meta, |d| d.restrictions);
        flags & 4 == 0
            && (flags & 1 == 0 || ToolMode::Minimal.allows_tool(tool.name(), tool.kind()))
            && (flags & 2 == 0 || tool.kind() != ToolKind::Execute)
    }
}

impl PromptSection for Runtime {
    fn id(&self) -> &str {
        "community.workflow"
    }
    fn order(&self) -> i32 {
        75
    }
    fn render(&self, cx: &PromptContext<'_>) -> Option<String> {
        self.decision(cx.meta, |d| (!d.prompt.is_empty()).then(|| d.prompt.clone()))
    }
}
