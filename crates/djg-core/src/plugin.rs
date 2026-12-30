//! 启动时验证插件依赖图并按稳定顺序组装。运行中的工作流按回合取得快照。
pub mod driver;

use crate::{Error, HarnessBuilder, Result};

pub use djg_protocol::AgentDriver;

/// 运行时插件在回合边界取得快照。即便任务取消或超时，丢弃守卫也必须释放快照。
pub trait Workflow: Send + Sync {
    fn begin(&self, meta: &crate::SessionMeta) -> Box<dyn WorkflowTurn>;
    fn limits(&self, meta: &crate::SessionMeta) -> WorkflowLimits;
}

pub trait WorkflowTurn: Send + Sync {
    /// 未实现驱动的原生插件和 v1 工作流沿用主版本循环。
    fn drive(&mut self, _signal: driver::Signal) -> driver::Command {
        driver::Command::Inherit
    }

    /// 只提供状态，避免把私有正文和工具参数传给插件。
    fn after_tools(&self, failed: bool, repeated_read: bool, edited: bool);
}

#[derive(Clone, Copy, Default)]
pub struct WorkflowLimits {
    pub parallel: Option<usize>,
    pub output_chars: Option<usize>,
}

type Install<C> = Box<dyn FnOnce(HarnessBuilder, &mut C) -> Result<HarnessBuilder> + Send>;

/// C 是宿主提供的强类型组装环境，插件仅在安装期间借用它。
pub struct Plugin<C> {
    id: &'static str,
    requires: &'static [&'static str],
    install: Install<C>,
}

impl<C> Plugin<C> {
    pub fn new(
        id: &'static str,
        install: impl FnOnce(HarnessBuilder, &mut C) -> Result<HarnessBuilder> + Send + 'static,
    ) -> Self {
        Self { id, requires: &[], install: Box::new(install) }
    }

    pub fn requires(mut self, ids: &'static [&'static str]) -> Self {
        self.requires = ids;
        self
    }
}

/// 同名替换保留原注册位置。增加、替换、移除是三个独立操作，拼错名字不会静默失效。
pub struct PluginSet<C> {
    entries: Vec<Plugin<C>>,
}

impl<C> Default for PluginSet<C> {
    fn default() -> Self {
        Self { entries: Vec::new() }
    }
}

impl<C> PluginSet<C> {
    pub fn add(&mut self, plugin: Plugin<C>) -> Result<()> {
        let id = plugin.id;
        if id.trim().is_empty()
            || id.trim() != id
            || id.contains(char::is_control)
            || self.entries.iter().any(|p| p.id == id)
        {
            return Err(Error::msg(::djg_l10n::t!("插件名称无效或重复：{}", id)));
        }
        self.entries.push(plugin);
        Ok(())
    }

    fn position(&self, id: &str) -> Result<usize> {
        self.entries.iter().position(|p| p.id == id).ok_or_else(|| Error::msg(::djg_l10n::t!("找不到插件：{}", id)))
    }

    pub fn replace(&mut self, plugin: Plugin<C>) -> Result<()> {
        let ix = self.position(plugin.id)?;
        self.entries[ix] = plugin;
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        self.entries.remove(self.position(id)?);
        Ok(())
    }

    /// 每次选最早注册且依赖齐全的插件，保证无依赖的默认工具顺序不变。
    pub fn order(&self) -> Result<Vec<&'static str>> {
        for p in &self.entries {
            for dep in p.requires {
                if !self.entries.iter().any(|other| other.id == *dep) {
                    return Err(Error::msg(::djg_l10n::t!("插件 {} 缺少依赖 {}", p.id, dep)));
                }
            }
        }
        let mut pending: Vec<_> = self.entries.iter().collect();
        let mut ordered = Vec::with_capacity(pending.len());
        while !pending.is_empty() {
            let Some(ix) = pending.iter().position(|p| p.requires.iter().all(|dep| ordered.contains(dep))) else {
                let blocked = pending.iter().map(|p| p.id).collect::<Vec<_>>().join(", ");
                return Err(Error::msg(::djg_l10n::t!("插件存在循环依赖，无法安装：{}", blocked)));
            };
            ordered.push(pending.remove(ix).id);
        }
        Ok(ordered)
    }

    pub fn install(mut self, mut builder: HarnessBuilder, context: &mut C) -> Result<HarnessBuilder> {
        let order = self.order()?;
        for id in &order {
            builder.check_plugin(id)?;
        }
        for id in order {
            let plugin = self.entries.remove(self.position(id)?);
            builder.installing = Some(id);
            builder = (plugin.install)(builder, context)
                .map_err(|e| Error::msg(::djg_l10n::t!("插件 {} 初始化失败：{}", id, e)))?;
            builder.installing = None;
            builder.record_plugin(id)?;
        }
        Ok(builder)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(id: &'static str) -> Plugin<Vec<&'static str>> {
        Plugin::new(id, move |b, events: &mut Vec<_>| {
            events.push(id);
            Ok(b)
        })
    }

    #[tokio::test]
    async fn 先验证整张图再执行_不让残缺依赖启动任何插件() {
        for dep in ["missing", "cycle"] {
            let mut set = PluginSet::default();
            set.add(marker("first")).unwrap();
            set.add(marker("cycle").requires(if dep == "missing" { &["missing"] } else { &["cycle"] })).unwrap();
            let mut events = vec![];
            assert!(set.install(crate::Harness::builder(tokio::runtime::Handle::current()), &mut events).is_err());
            assert!(events.is_empty());
        }
    }

    #[tokio::test]
    async fn 替换保留位置且按依赖顺序安装() {
        let mut set = PluginSet::default();
        set.add(marker("early").requires(&["base"])).unwrap();
        set.add(marker("base")).unwrap();
        set.add(marker("late")).unwrap();
        assert!(set.add(marker("base")).is_err());
        assert!(set.add(marker("bad\nid")).is_err());
        assert!(set.replace(marker("unknown")).is_err());
        assert!(set.remove("typo").is_err());
        set.replace(Plugin::new("base", |b, v: &mut Vec<_>| {
            v.push("replacement");
            Ok(b)
        }))
        .unwrap();
        let mut events = vec![];
        let h = set
            .install(crate::Harness::builder(tokio::runtime::Handle::current()), &mut events)
            .unwrap()
            .try_build()
            .unwrap();
        assert_eq!(events, ["replacement", "early", "late"]);
        assert_eq!(h.plugins(), ["base", "early", "late"]);
    }
}
