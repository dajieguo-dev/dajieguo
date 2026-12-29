//! 子任务角色（方案 P04）在真实的 subagent 工具、提示词段落和配置文件上的效果。
//! 用进程内的模拟模型驱动，核对的是「模型看到了什么、子任务实际拿到了什么」。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::{
    AgentRole, ChunkStream, EventKind, FinishReason, Harness, LlmAdapter, LlmError, LlmRequest, ModelRef, Part,
    ProviderConfig, ProviderDirectory, RoleDirectory, RuntimeSettings, SendMode, Session, StreamChunk,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::agent::SubagentTool;
use super::fs::{ReadTool, WriteTool};
use super::search::GrepTool;
use crate::config::ConfigStore;
use crate::paths::AppPaths;

struct Providers;

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "test", "name": "test", "protocol": "local", "base_url": "local",
                "models": [{"id": "wide", "context_window": 200_000}]
            }))
            .unwrap(),
        ]
    }
}

/// 按脚本回话并记下每个请求；脚本用完了就回一句「done」。
#[derive(Default)]
struct Script {
    requests: Mutex<Vec<LlmRequest>>,
    replies: Mutex<VecDeque<Vec<StreamChunk>>>,
}

impl Script {
    fn call(&self, id: &str, name: &str, args: Value) {
        self.replies.lock().push_back(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some(id.into()),
                name: Some(name.into()),
                arguments: args.to_string(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ]);
    }

    fn say(&self, text: &str) {
        self.replies.lock().push_back(vec![StreamChunk::Text(text.into()), StreamChunk::Finish(FinishReason::Stop)]);
    }
}

#[async_trait]
impl LlmAdapter for Script {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        self.requests.lock().push(request);
        let chunks = self
            .replies
            .lock()
            .pop_front()
            .unwrap_or_else(|| vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]);
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

struct Rig {
    harness: Harness,
    script: Arc<Script>,
    config: Arc<ConfigStore>,
    paths: AppPaths,
    dir: PathBuf,
    base: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).ok();
    }
}

impl Rig {
    fn new() -> Self {
        Self::with_config("")
    }

    /// 先把 `config.toml` 写成 `text`（空就不写）再打开，模拟老用户、手写配置的用户。
    fn with_config(text: &str) -> Self {
        let base = std::env::temp_dir().join(format!("djg-p04-plugins-{}", djg_core::new_id()));
        let dir = base.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths::at(base.join("data"));
        paths.ensure().unwrap();
        if !text.is_empty() {
            std::fs::write(paths.config_file(), text).unwrap();
        }
        let config = ConfigStore::open(paths.clone());
        let script = Arc::new(Script::default());
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .providers(Arc::new(Providers))
            .roles(config.clone())
            .settings(|| RuntimeSettings {
                default_model: Some(ModelRef::new("test", "wide")),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        builder.adapter(script.clone());
        builder.tool(Arc::new(ReadTool));
        builder.tool(Arc::new(WriteTool));
        builder.tool(Arc::new(GrepTool::default()));
        builder.tool(Arc::new(SubagentTool));
        crate::prompts::register(&mut builder, config.clone(), paths.clone());
        Self { harness: builder.build(), script, config, paths, dir, base }
    }

    fn root(&self) -> Arc<Session> {
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    async fn send(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    /// 按角色开一个子会话（不运行它）。
    fn spawn(&self, parent: &Session, role: &str) -> Arc<Session> {
        let meta = parent.meta();
        let launch = self.harness.launch_role(&meta, role).unwrap();
        self.harness.create_role_session(&meta, "call", "child".into(), &launch).unwrap()
    }

    fn system(&self, session: &Session) -> String {
        self.harness.build_system_prompt(&session.meta(), &ModelRef::new("test", "wide"))
    }

    fn set_roles(&self, roles: Vec<AgentRole>) {
        self.config.update(|c| c.agent.roles = roles).unwrap();
    }
}

fn role(id: &str) -> AgentRole {
    AgentRole { id: id.into(), name: id.into(), ..Default::default() }
}

fn tool_results(session: &Session) -> Vec<(String, bool)> {
    session
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolResult { content, is_error, .. } => Some((content, is_error)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn 配置文件里的角色落盘再读回_全部字段都在() {
    let rig = Rig::new();
    let full = AgentRole {
        id: "scout".into(),
        name: "Scout".into(),
        revision: 3,
        description: "Maps the repository layout.".into(),
        instructions: "Only list file names.\nNever guess.".into(),
        read_only: true,
        tools: Some(vec!["read".into(), "grep".into()]),
        max_steps: Some(20),
        budget: Some(40_000),
        max_depth: Some(1),
        model_preference: Some(ModelRef::new("test", "wide")),
        builtin: false,
    };
    rig.set_roles(vec![full.clone(), role("plain")]);

    let text = std::fs::read_to_string(rig.paths.config_shard_file("agent.toml")).unwrap();
    assert!(text.contains("[[agent.roles]]") && text.contains("[agent.roles.model_preference]"), "{text}");
    let reopened = ConfigStore::open(rig.paths.clone());
    assert_eq!(reopened.get().agent.roles, vec![full.clone(), role("plain")]);
    assert_eq!(reopened.custom_roles()[0], full);
    // 配置里的角色就是引擎里能选的角色
    let found = rig.harness.role("scout").unwrap();
    assert_eq!((found.revision, found.read_only, found.budget), (3, true, Some(40_000)));
    assert!(!found.builtin);

    // 删光之后，配置文件里不再留这一段
    rig.set_roles(Vec::new());
    assert!(!std::fs::read_to_string(rig.paths.config_shard_file("agent.toml")).unwrap().contains("roles"));
    assert!(ConfigStore::open(rig.paths.clone()).get().agent.roles.is_empty());
    assert!(rig.harness.role("scout").is_none());
}

#[tokio::test]
async fn 老配置没有角色也能用_手写的配置里写错的角色不生效但不影响别的() {
    let rig = Rig::with_config("[agent]\nmax_steps = 40\n");
    assert_eq!(rig.config.get().agent.max_steps, 40);
    assert!(rig.config.get().agent.roles.is_empty());
    assert_eq!(rig.harness.role_catalog().roles.len(), AgentRole::BUILTIN_IDS.len(), "only the built-in roles");

    let rig = Rig::with_config(
        "[agent]\nmax_steps = 40\n\n\
         [[agent.roles]]\nid = \"fine\"\nname = \"Fine\"\nfuture_field = true\n\n\
         [[agent.roles]]\nid = \"Not Valid\"\nname = \"Broken\"\n\n\
         [[agent.roles]]\nid = \"review\"\nname = \"Takes a built-in id\"\n",
    );
    assert_eq!(rig.config.get().agent.max_steps, 40, "the rest of the file is read as usual");
    assert_eq!(rig.config.get().agent.roles.len(), 3);
    let catalog = rig.harness.role_catalog();
    let ids: Vec<&str> = catalog.roles.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["general", "explore", "review", "test-analysis", "verifier", "fine"]);
    let problems: Vec<&str> = catalog.problems.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(problems, ["Not Valid", "review"]);
    assert!(rig.harness.role("review").unwrap().builtin, "the built-in role is not replaced");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 子任务工具_没有的角色直接报错_大小写不敏感_不写就是通用角色() {
    let rig = Rig::new();
    let root = rig.root();
    let task = |kind: Option<&str>, background: bool| {
        let mut args = json!({"description": "look around", "prompt": "list the files"});
        if let Some(kind) = kind {
            args["kind"] = json!(kind);
        }
        if background {
            args["run_in_background"] = json!(true);
        }
        args
    };
    rig.script.call("c1", "subagent", task(Some("Ghost"), false));
    rig.script.call("c2", "subagent", task(Some("ghost"), true));
    rig.script.call("c3", "subagent", task(Some("REVIEW"), false));
    rig.script.say("report from the reviewer");
    rig.script.call("c4", "subagent", task(None, false));
    rig.script.say("report from the general one");
    rig.send(&root, "go").await;

    let results = tool_results(&root);
    assert_eq!(results.len(), 4, "{results:?}");
    for i in [0, 1] {
        assert!(results[i].1, "an unknown role is an error, in the foreground and the background alike");
        for id in ["ghost", "general", "explore", "review", "test-analysis"] {
            assert!(results[i].0.contains(id), "the error names the role and lists the real ones: {}", results[i].0);
        }
    }
    assert!(rig.harness.jobs_of(&root.id).is_empty(), "no background job was started for the unknown role");
    assert_eq!(results[2], ("report from the reviewer".to_string(), false));
    assert_eq!(results[3], ("report from the general one".to_string(), false));

    let mut children = rig.harness.child_sessions(&root.id);
    children.sort_by_key(|meta| meta.created_at);
    let profiles: Vec<_> = children.iter().map(|meta| meta.profile.as_deref()).collect();
    assert_eq!(profiles, [Some("review"), Some("general")], "only the two valid requests started a child");
    assert!(children[0].read_only() && !children[1].read_only());
}

#[tokio::test]
async fn 系统提示列出能选的角色_自己建的也在_改了配置马上变() {
    let rig = Rig::new();
    let root = rig.root();
    let system = rig.system(&root);
    assert!(system.contains("# Sub-agent roles"));
    for line in ["- general: ", "- explore [read-only]: ", "- review [read-only]: ", "- test-analysis [read-only]: "] {
        assert!(system.contains(line), "{line}");
    }
    assert!(system.contains("never grants more than you have"));

    rig.set_roles(vec![AgentRole {
        description: "Maps the repository layout.".into(),
        read_only: true,
        ..role("scout")
    }]);
    assert!(rig.system(&root).contains("- scout [read-only]: Maps the repository layout."));
    // 没写说明就用名字
    rig.set_roles(vec![AgentRole { name: "Helper without a blurb".into(), ..role("zzhelper") }]);
    let system = rig.system(&root);
    assert!(system.contains("- zzhelper: Helper without a blurb") && !system.contains("scout"));
    // 写得不对的角色不会出现在模型能选的列表里
    rig.set_roles(vec![role("Not Valid")]);
    assert!(!rig.system(&root).contains("Not Valid"));
    rig.set_roles(Vec::new());
    assert!(!rig.system(&root).contains("zzhelper"));

    // 子任务还能往下派生时有这一段，到了层数上限没有 subagent 工具，这一段也不再出现
    let child = rig.spawn(&root, "general");
    assert!(rig.system(&child).contains("# Sub-agent roles"));
    let grandchild = rig.spawn(&child, "general");
    assert!(!rig.system(&grandchild).contains("# Sub-agent roles"));
}

#[tokio::test]
async fn 子任务的系统提示带着角色说明_主任务没有_改了删了也不影响已启动的() {
    let rig = Rig::new();
    let root = rig.root();
    rig.set_roles(vec![AgentRole {
        revision: 2,
        instructions: "MARKER-ROLE-RULES: only list file names.".into(),
        ..role("scout")
    }]);
    let child = rig.spawn(&root, "scout");
    let system = rig.system(&child);
    assert!(system.contains("# Sub-agent\n"));
    assert!(system.contains("## Your role: scout (`scout`, version 2)"));
    assert!(system.contains("MARKER-ROLE-RULES: only list file names."));
    assert!(system.contains("never grants permissions beyond what the user allowed"));
    assert!(!system.contains("You are read-only"), "this role may edit");
    assert!(!rig.system(&root).contains("MARKER-ROLE-RULES"), "the parent never sees a role's instructions");

    // 之后改了、删了：已经启动的子任务还是启动时的那一版
    rig.config.update(|c| c.agent.roles[0].instructions = "MARKER-ROLE-RULES-V3".into()).unwrap();
    let later = rig.spawn(&root, "scout");
    assert!(rig.system(&later).contains("MARKER-ROLE-RULES-V3"));
    rig.set_roles(Vec::new());
    let system = rig.system(&child);
    assert!(system.contains("MARKER-ROLE-RULES: only list file names."));
    assert!(!system.contains("MARKER-ROLE-RULES-V3"));

    // 内置的只读角色：只读的说明和它自己的指令都在
    let review = rig.system(&rig.spawn(&root, "review"));
    assert!(review.contains("You are read-only"));
    assert!(review.contains("(`review`, version 1)") && review.contains("Do not modify anything."));
    // 通用角色没有指令，不多出一段
    assert!(!rig.system(&rig.spawn(&root, "general")).contains("## Your role"));
    // 只读从父任务继承：在只读的子任务下派生通用角色，提示里也说明了
    let explore = rig.spawn(&root, "explore");
    assert!(rig.system(&rig.spawn(&explore, "general")).contains("You are read-only"));
}
