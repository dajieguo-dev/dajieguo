//! `plugin`、`plugin::driver` 与 `HarnessBuilder` 组装规则补充测试。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use djg_core::plugin::driver::{Command, SIGNALS, Signal};
use djg_core::plugin::{Plugin, PluginSet, Workflow, WorkflowLimits, WorkflowTurn};
use djg_core::protocol::{self, DriverRequest, HostAction, ProtocolVersion, Transition};
use djg_core::*;
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "djg-core-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct SimpleTool {
    name: &'static str,
    desc: String,
    kind: ToolKind,
}

impl SimpleTool {
    fn new(name: &'static str, desc: &str) -> Self {
        Self { name, desc: desc.to_owned(), kind: ToolKind::Read }
    }
}

#[async_trait::async_trait]
impl Tool for SimpleTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> String {
        self.desc.clone()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn kind(&self) -> ToolKind {
        self.kind
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok(self.desc.clone())
    }
}

struct MockAdapter {
    protocol: &'static str,
    marker: &'static str,
}

#[async_trait::async_trait]
impl LlmAdapter for MockAdapter {
    fn protocol(&self) -> &str {
        self.protocol
    }
    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let chunks = [StreamChunk::Text(self.marker.to_owned()), StreamChunk::Finish(FinishReason::Stop)];
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

struct Section {
    id: &'static str,
    order: i32,
    text: &'static str,
}

impl PromptSection for Section {
    fn id(&self) -> &str {
        self.id
    }
    fn order(&self) -> i32 {
        self.order
    }
    fn render(&self, _: &PromptContext<'_>) -> Option<String> {
        Some(self.text.to_owned())
    }
}

struct FixedPolicy {
    value: u64,
    seen: std::sync::Mutex<Vec<String>>,
}

impl PolicySource for FixedPolicy {
    fn revision(&self, root_session_id: &str) -> u64 {
        self.seen.lock().unwrap().push(root_session_id.to_owned());
        self.value
    }
}

struct NamedSource {
    id: Option<&'static str>,
    tools: Vec<Arc<dyn Tool>>,
}

impl ToolSource for NamedSource {
    fn source_id(&self) -> Option<&str> {
        self.id
    }
    fn tools_for(&self, _: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
}

struct DummyDriver {
    id: &'static str,
    version: ProtocolVersion,
}

#[async_trait::async_trait]
impl AgentDriver for DummyDriver {
    fn id(&self) -> &str {
        self.id
    }
    fn protocol_version(&self) -> ProtocolVersion {
        self.version
    }
    async fn advance(&self, _: DriverRequest) -> std::result::Result<Transition, protocol::DriverError> {
        Ok(Transition { state: json!(null), action: HostAction::Finish { text: None } })
    }
}

fn marker(id: &'static str) -> Plugin<Vec<&'static str>> {
    Plugin::new(id, move |b, events: &mut Vec<&'static str>| {
        events.push(id);
        Ok(b)
    })
}

#[test]
fn driver_abi_discriminants_and_signal_table_are_stable() {
    assert_eq!(SIGNALS.len(), 15);
    for (index, signal) in SIGNALS.into_iter().enumerate() {
        assert_eq!(signal as u8, index as u8, "Signal 编号不可重排");
    }

    use Command::*;
    let commands = [
        Inherit,
        RetainUsers,
        Summarize,
        PruneRetry,
        FailCalls,
        ContinueText,
        Finish,
        Spawn,
        Prepare,
        Serial,
        WaitAny,
        WaitHead,
        Drain,
        Sample,
        Checkpoint,
        TakeMail,
        InstallReady,
    ];
    for (index, command) in commands.into_iter().enumerate() {
        assert_eq!(command as u8, index as u8, "Command 编号不可重排");
    }

    let expected: &[(Signal, &[Command])] = &[
        (Signal::History, &[Inherit, RetainUsers]),
        (Signal::Pressure, &[Inherit, Summarize]),
        (Signal::Overflow, &[Summarize, PruneRetry]),
        (Signal::TruncatedCalls, &[Inherit, FailCalls]),
        (Signal::TruncatedText, &[ContinueText, Finish]),
        (Signal::ParallelIdle, &[Spawn, Prepare, Serial]),
        (Signal::ParallelBusy, &[Spawn, Prepare, WaitAny, WaitHead, Drain]),
        (Signal::Saturated, &[WaitAny, WaitHead, Drain]),
        (Signal::Barrier, &[WaitAny, WaitHead, Drain]),
        (Signal::Exclusive, &[Serial]),
        (Signal::Flush, &[WaitAny, WaitHead, Drain]),
        (Signal::ToolsDone, &[Sample, Checkpoint]),
        (Signal::ToolsFailed, &[Sample, Checkpoint]),
        (Signal::Stop, &[Finish, InstallReady]),
        (Signal::Mail, &[TakeMail, Finish]),
    ];
    for (signal, allowed) in expected {
        assert_eq!(signal.commands(), *allowed, "信号 {signal:?} 的安全命令表不一致");
        let mut unique = allowed.to_vec();
        unique.sort_by_key(|c| *c as u8);
        unique.dedup();
        assert_eq!(unique.len(), allowed.len(), "命令表不应重复");
    }
    for signal in SIGNALS {
        assert!(!signal.commands().is_empty());
    }
}

#[tokio::test]
async fn workflow_defaults_are_inherit_and_unbounded_limits() {
    struct DefaultTurn;
    impl WorkflowTurn for DefaultTurn {
        fn after_tools(&self, _: bool, _: bool, _: bool) {}
    }
    struct DefaultWorkflow;
    impl Workflow for DefaultWorkflow {
        fn begin(&self, _: &SessionMeta) -> Box<dyn WorkflowTurn> {
            Box::new(DefaultTurn)
        }
        fn limits(&self, _: &SessionMeta) -> WorkflowLimits {
            WorkflowLimits::default()
        }
    }

    let h = Harness::builder(tokio::runtime::Handle::current()).build();
    let _ws = TempDir::new("workflow-defaults");
    let meta = h.new_session(_ws.path().to_path_buf()).unwrap().meta();
    let workflow = DefaultWorkflow;
    let limits = workflow.limits(&meta);
    assert_eq!(limits.parallel, None);
    assert_eq!(limits.output_chars, None);
    let mut turn = workflow.begin(&meta);
    for signal in SIGNALS {
        assert_eq!(turn.drive(signal), Command::Inherit);
    }
    turn.after_tools(true, false, true);
    let explicit = WorkflowLimits { parallel: Some(2), output_chars: Some(1000) };
    assert_eq!((explicit.parallel, explicit.output_chars), (Some(2), Some(1000)));
    h.shutdown();
}

#[test]
fn plugin_id_validation_and_replace_remove_positions() {
    let mut set = PluginSet::<Vec<&'static str>>::default();
    for bad in ["", "   ", " leading", "trailing ", "bad\nid", "bad\0id"] {
        assert!(set.add(marker(bad)).is_err(), "应拒绝插件名 {bad:?}");
    }
    assert!(set.order().unwrap().is_empty());

    set.add(marker("early").requires(&["base"])).unwrap();
    set.add(marker("base")).unwrap();
    set.add(marker("late")).unwrap();
    assert!(set.add(marker("base")).is_err(), "重复 id 不能静默追加");
    assert_eq!(set.order().unwrap(), ["base", "early", "late"]);

    set.replace(Plugin::new("base", |b, events: &mut Vec<&'static str>| {
        events.push("replacement");
        Ok(b)
    }))
    .unwrap();
    assert_eq!(set.order().unwrap(), ["base", "early", "late"], "同名替换保留注册位置且更新依赖声明");

    assert!(set.replace(marker("missing")).is_err());
    assert!(set.remove("typo").is_err());
    set.remove("late").unwrap();
    assert_eq!(set.order().unwrap(), ["base", "early"]);
    set.add(marker("late")).unwrap();
    assert_eq!(set.order().unwrap(), ["base", "early", "late"], "移除后同名 id 可重新添加");

    // 重复依赖声明不影响拓扑判定，但自依赖是环。
    let mut self_dep = PluginSet::<()>::default();
    self_dep.add(Plugin::new("self", |b, _| Ok(b)).requires(&["self"])).unwrap();
    assert!(self_dep.order().is_err());
}

#[test]
fn dependency_cycles_missing_deps_and_order_stability() {
    let mut diamond = PluginSet::<()>::default();
    diamond.add(Plugin::new("d", |b, _| Ok(b)).requires(&["b", "c"])).unwrap();
    diamond.add(Plugin::new("b", |b, _| Ok(b)).requires(&["a"])).unwrap();
    diamond.add(Plugin::new("c", |b, _| Ok(b)).requires(&["a", "a"])).unwrap();
    diamond.add(Plugin::new("a", |b, _| Ok(b)).requires(&["a2"])).unwrap();
    diamond.add(Plugin::new("a2", |b, _| Ok(b))).unwrap();
    let order = diamond.order().unwrap();
    assert_eq!(order, diamond.order().unwrap(), "order 不修改集合内部顺序");
    assert_eq!(order, ["a2", "a", "b", "c", "d"]);

    let mut missing = PluginSet::<Vec<&'static str>>::default();
    missing.add(marker("ok")).unwrap();
    missing.add(marker("broken").requires(&["absent-dependency"])).unwrap();
    let err = missing.order().unwrap_err().to_string();
    assert!(err.contains("broken") && err.contains("absent-dependency"), "错误应指出缺失关系：{err}");

    let mut cycle = PluginSet::<()>::default();
    cycle.add(Plugin::new("ca", |b, _| Ok(b)).requires(&["cb"])).unwrap();
    cycle.add(Plugin::new("cb", |b, _| Ok(b)).requires(&["ca"])).unwrap();
    cycle.add(Plugin::new("free", |b, _| Ok(b))).unwrap();
    let err = cycle.order().unwrap_err().to_string();
    assert!(err.contains("ca") && err.contains("cb"));

    // 替换可以引入依赖问题，也可以解除依赖。
    let mut replacing = PluginSet::<()>::default();
    replacing.add(Plugin::new("x", |b, _| Ok(b)).requires(&["y"])).unwrap();
    replacing.add(Plugin::new("y", |b, _| Ok(b))).unwrap();
    replacing.replace(Plugin::new("y", |b, _| Ok(b)).requires(&["y"])).unwrap();
    assert!(replacing.order().is_err());
    replacing.replace(Plugin::new("y", |b, _| Ok(b))).unwrap();
    assert_eq!(replacing.order().unwrap(), ["y", "x"]);
}

#[tokio::test]
async fn install_prevalidates_existing_plugins_and_wraps_runtime_failures() {
    let runtime = tokio::runtime::Handle::current();
    let mut first = PluginSet::<Vec<&'static str>>::default();
    first.add(marker("shared")).unwrap();
    let builder = first.install(Harness::builder(runtime.clone()), &mut Vec::new()).unwrap();

    let mut second = PluginSet::<Vec<&'static str>>::default();
    second.add(marker("should-not-run")).unwrap();
    second.add(marker("shared")).unwrap();
    let mut events = Vec::new();
    assert!(second.install(builder, &mut events).is_err(), "builder 已装同名插件时整套预检失败");
    assert!(events.is_empty(), "预检失败不能执行任何安装闭包");

    let mut failing = PluginSet::<Vec<&'static str>>::default();
    failing.add(marker("ok-before")).unwrap();
    failing
        .add(Plugin::new("fail-plugin", |_: HarnessBuilder, ctx: &mut Vec<&'static str>| {
            ctx.push("side-effect-before-error");
            Err(djg_core::Error::msg("boom-init"))
        }))
        .unwrap();
    let mut events = Vec::new();
    let err = failing
        .install(Harness::builder(runtime), &mut events)
        .err()
        .expect("第二个插件初始化失败应返回 Err")
        .to_string();
    assert!(err.contains("fail-plugin") && err.contains("boom-init"), "错误应包含插件名和原因：{err}");
    assert_eq!(events, ["ok-before", "side-effect-before-error"]);
}

#[tokio::test]
async fn policy_singleton_host_rebinding_and_plugin_conflicts() {
    let runtime = tokio::runtime::Handle::current();
    let host_policy = Arc::new(FixedPolicy { value: 10, seen: std::sync::Mutex::new(Vec::new()) });
    let plugin_policy = Arc::new(FixedPolicy { value: 20, seen: std::sync::Mutex::new(Vec::new()) });

    // 插件覆盖宿主已声明的单例：安装闭包已执行，但 try_build 拒绝。
    let mut set = PluginSet::<()>::default();
    let policy_for_closure = plugin_policy.clone();
    set.add(Plugin::new("policy-plugin", move |b, _: &mut ()| Ok(b.policy(policy_for_closure.clone())))).unwrap();
    let builder = Harness::builder(runtime.clone()).policy(host_policy);
    let installed = set.install(builder, &mut ()).unwrap();
    assert!(installed.try_build().is_err(), "插件不能覆盖宿主已绑定的 policy");

    // 反向顺序：宿主在插件安装之后再绑定 policy，按规则允许宿主最终绑定。
    let active_policy = Arc::new(FixedPolicy { value: 33, seen: std::sync::Mutex::new(Vec::new()) });
    let inner_policy = Arc::new(FixedPolicy { value: 22, seen: std::sync::Mutex::new(Vec::new()) });
    let mut plugin_set = PluginSet::<()>::default();
    let inner_for_closure = inner_policy.clone();
    plugin_set.add(Plugin::new("policy-first", move |b, _: &mut ()| Ok(b.policy(inner_for_closure.clone())))).unwrap();
    let builder = plugin_set.install(Harness::builder(runtime), &mut ()).unwrap();
    let h = builder.policy(active_policy.clone()).build();
    let dir = TempDir::new("policy-revision");
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let _ = h.policy_revision(&session.id);
    assert_eq!(active_policy.seen.lock().unwrap().as_slice(), std::slice::from_ref(&session.id));
    assert!(inner_policy.seen.lock().unwrap().is_empty(), "宿主重绑定后不应再读取插件的 policy");
    h.shutdown();
}

#[tokio::test]
async fn tool_source_identity_owner_conflict_and_unnamed_sources() {
    let runtime = tokio::runtime::Handle::current();
    let src: Arc<dyn ToolSource> =
        Arc::new(NamedSource { id: Some("named"), tools: vec![Arc::new(SimpleTool::new("t-src", "src"))] });
    let mut b = Harness::builder(runtime.clone());
    b.tool_source(src.clone());
    assert!(b.has_tool_source(&src));
    let another: Arc<dyn ToolSource> = Arc::new(NamedSource { id: Some("named"), tools: Vec::new() });
    assert!(!b.has_tool_source(&another), "has_tool_source 按 Arc 实例指针判断");

    // 同一插件 owner 下同名 source_id 冲突。
    let mut same_owner = PluginSet::<()>::default();
    same_owner
        .add(Plugin::new("one-owner", |mut b, _: &mut ()| {
            b.tool_source(Arc::new(NamedSource { id: Some("dup-source"), tools: Vec::new() }));
            b.tool_source(Arc::new(NamedSource { id: Some("dup-source"), tools: Vec::new() }));
            Ok(b)
        }))
        .unwrap();
    assert!(same_owner.install(Harness::builder(runtime.clone()), &mut ()).unwrap().try_build().is_err());

    // 不同插件 owner 可以有同名 source_id；匿名来源也不会互相冲突。
    let mut cross_owner = PluginSet::<()>::default();
    for (plugin_id, source_id, tool_name) in
        [("src-p1", Some("shared-source"), "tool-from-p1"), ("src-p2", Some("shared-source"), "tool-from-p2")]
    {
        cross_owner
            .add(Plugin::new(plugin_id, move |mut b, _: &mut ()| {
                b.tool_source(Arc::new(NamedSource {
                    id: source_id,
                    tools: vec![Arc::new(SimpleTool::new(tool_name, "dynamic"))],
                }));
                Ok(b)
            }))
            .unwrap();
    }
    cross_owner
        .add(Plugin::new("anon-owner", |mut b, _: &mut ()| {
            b.tool_source(Arc::new(NamedSource { id: None, tools: vec![Arc::new(SimpleTool::new("anon-a", "a"))] }));
            b.tool_source(Arc::new(NamedSource { id: None, tools: vec![Arc::new(SimpleTool::new("anon-b", "b"))] }));
            Ok(b)
        }))
        .unwrap();
    let h = cross_owner.install(Harness::builder(runtime), &mut ()).unwrap().try_build().unwrap();
    let _ws = TempDir::new("tool-source-workspace");
    let session = h.new_session(_ws.path().to_path_buf()).unwrap();
    let mut meta = session.meta();
    meta.tool_mode = ToolMode::Full;
    let names: Vec<_> = h.visible_tools(&meta).into_iter().map(|t| t.name().to_owned()).collect();
    assert!(names.contains(&"tool-from-p1".to_owned()));
    assert!(names.contains(&"tool-from-p2".to_owned()));
    assert!(names.contains(&"anon-a".to_owned()));
    assert!(names.contains(&"anon-b".to_owned()));
    h.shutdown();
}

#[tokio::test]
async fn replace_components_in_place_and_plugin_tool_owner() {
    let runtime = tokio::runtime::Handle::current();
    let dir = TempDir::new("replace-components");
    let mut builder = Harness::builder(runtime.clone());
    builder.tool(Arc::new(SimpleTool::new("t1", "old-t1")));
    builder.tool(Arc::new(SimpleTool::new("t2", "t2")));
    builder.adapter(Arc::new(MockAdapter { protocol: "proto-b", marker: "b" }));
    builder.adapter(Arc::new(MockAdapter { protocol: "proto-a", marker: "a-old" }));
    builder.section(Arc::new(Section { id: "s1", order: 10, text: "old-section" }));
    builder.section(Arc::new(Section { id: "s2", order: 20, text: "second-section" }));

    assert!(builder.replace_tool(Arc::new(SimpleTool::new("absent", "x"))).is_err());
    assert!(builder.replace_adapter(Arc::new(MockAdapter { protocol: "absent", marker: "x" })).is_err());
    assert!(builder.replace_section(Arc::new(Section { id: "absent", order: 1, text: "x" })).is_err());

    builder.replace_tool(Arc::new(SimpleTool::new("t1", "new-t1"))).unwrap();
    let replacement_adapter = Arc::new(MockAdapter { protocol: "proto-a", marker: "a-new" });
    builder.replace_adapter(replacement_adapter.clone()).unwrap();
    builder.replace_section(Arc::new(Section { id: "s1", order: 10, text: "new-section" })).unwrap();

    let h = builder.build();
    let names: Vec<_> = h.tools().names();
    assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(), ["t1", "t2"], "replace_tool 保留工具顺序");
    assert_eq!(h.tools().get("t1").unwrap().description(), "new-t1");
    assert_eq!(h.protocols(), ["proto-a", "proto-b"]);
    let expected_adapter: Arc<dyn LlmAdapter> = replacement_adapter;
    assert!(Arc::ptr_eq(&h.adapter("proto-a").unwrap(), &expected_adapter));

    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let prompt = h.build_system_prompt(&session.meta(), &ModelRef::new("proto-a", "m"));
    let first_pos = prompt.find("new-section").unwrap();
    let second_pos = prompt.find("second-section").unwrap();
    assert!(first_pos < second_pos && !prompt.contains("old-section"));
    h.shutdown();

    // 插件 B 替换插件 A 的工具后，descriptor 的 plugin_id 变成 B 且不产生重复工具。
    let mut plugins = PluginSet::<()>::default();
    plugins
        .add(Plugin::new("base-tools", |mut b, _: &mut ()| {
            b.tool(Arc::new(SimpleTool::new("shared-tool", "from-base")));
            Ok(b)
        }))
        .unwrap();
    plugins
        .add(
            Plugin::new("override-tools", |mut b, _: &mut ()| {
                b.replace_tool(Arc::new(SimpleTool::new("shared-tool", "from-override")))?;
                Ok(b)
            })
            .requires(&["base-tools"]),
        )
        .unwrap();
    let h = plugins.install(Harness::builder(runtime.clone()), &mut ()).unwrap().try_build().unwrap();
    assert_eq!(h.plugins(), ["base-tools", "override-tools"]);
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let visible = h.visible_tools(&session.meta());
    assert_eq!(visible.len(), 1);
    let resolved = h.resolve_tool("shared-tool", &session.meta()).unwrap();
    assert_eq!(resolved.tool.description(), "from-override");
    assert_eq!(resolved.descriptor.identity.plugin_id, "override-tools");
    h.shutdown();

    // 直接重复添加同名组件由 try_build 拒绝。
    let mut dup_tools = PluginSet::<()>::default();
    for id in ["d1", "d2"] {
        dup_tools
            .add(Plugin::new(id, |mut b, _: &mut ()| {
                b.tool(Arc::new(SimpleTool::new("same-tool", "dup")));
                Ok(b)
            }))
            .unwrap();
    }
    assert!(dup_tools.install(Harness::builder(runtime), &mut ()).unwrap().try_build().is_err());
    let mut invalid_tool = Harness::builder(tokio::runtime::Handle::current());
    invalid_tool.tool(Arc::new(SimpleTool::new(" bad-tool", "x")));
    assert!(invalid_tool.try_build().is_err());
}

#[tokio::test]
async fn direct_agent_driver_registration_validates_singleton_id_and_protocol() {
    let runtime = tokio::runtime::Handle::current();
    let driver = Arc::new(DummyDriver { id: "my-driver", version: protocol::VERSION });
    let h = Harness::builder(runtime.clone()).agent_driver(driver).build();
    assert_eq!(h.agent_driver().unwrap().id(), "my-driver");
    assert!(h.plugins().is_empty(), "宿主直接注册驱动不算具名插件");
    h.shutdown();

    let duplicate = Harness::builder(runtime.clone())
        .agent_driver(Arc::new(DummyDriver { id: "d1", version: protocol::VERSION }))
        .agent_driver(Arc::new(DummyDriver { id: "d2", version: protocol::VERSION }));
    assert!(duplicate.try_build().is_err(), "只能注册一个 agent_driver");

    let bad_id = Harness::builder(runtime.clone())
        .agent_driver(Arc::new(DummyDriver { id: " driver ", version: protocol::VERSION }));
    assert!(bad_id.try_build().is_err());

    let bad_version = Harness::builder(runtime)
        .agent_driver(Arc::new(DummyDriver { id: "future", version: ProtocolVersion { major: 99, minor: 0 } }));
    assert!(bad_version.try_build().is_err());
}
