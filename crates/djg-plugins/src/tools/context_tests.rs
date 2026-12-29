//! 项目上下文管理（方案 P10）在真实工具、真实提示词段落和工作台库上的效果。
//! 用进程内的模拟模型记下每次真正发出的请求，核对的是「发给模型的到底是什么」。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::{
    ChunkStream, EventKind, ExclusionKind, FinishReason, Harness, LlmAdapter, LlmError, LlmRequest, ModelRef, Part,
    ProviderConfig, ProviderDirectory, RuntimeSettings, SendMode, Session, StreamChunk,
};
use parking_lot::Mutex;
use serde_json::{Value, json};

use super::fs::{EditTool, LsTool, ReadTool, WriteTool};
use super::misc::{SkillSearchTool, SkillTool};
use super::search::{GlobTool, GrepTool};
use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::skills::FsSkillCatalog;
use crate::workbench::Workbench;

const VISIBLE: &str = "MARKER-VISIBLE";
const SECRET: &str = "MARKER-SECRET-KEY";
const PEM: &str = "MARKER-PEM-FILE";
const PRIVATE: &str = "MARKER-PRIVATE-PLAN";
const PROJECT_RULE: &str = "MARKER-PROJECT-RULE";
const GLOBAL_RULE: &str = "MARKER-GLOBAL-RULE";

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
    workbench: Arc<Workbench>,
    project_id: String,
    /// 项目文件夹。
    dir: PathBuf,
    base: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).ok();
    }
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn skill(dir: &Path, name: &str) {
    let text = format!("---\nname: {name}\ndescription: Does the {name} job\n---\nMARKER-BODY-OF-{name}\n");
    write(&dir.join(".claude/skills").join(name).join("SKILL.md"), &text);
}

impl Rig {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("djg-p10-plugins-{}", djg_core::new_id()));
        let dir = base.join("project");
        write(&dir.join("AGENTS.md"), &format!("{PROJECT_RULE}: always say please\n"));
        write(&dir.join("src/a.rs"), &format!("fn visible() {{}} // {VISIBLE}\n"));
        write(&dir.join("secrets/key.txt"), &format!("{SECRET}\n"));
        write(&dir.join("docs/private/plan.md"), &format!("{PRIVATE}\n"));
        write(&dir.join("notes.pem"), &format!("{PEM}\n"));
        skill(&dir, "p10-deploy");
        skill(&dir, "p10-review");

        let paths = AppPaths::at(base.join("data"));
        paths.ensure().unwrap();
        write(&paths.global_instructions(), &format!("{GLOBAL_RULE}: be brief\n"));
        let config = ConfigStore::open(paths.clone());
        let workbench = Workbench::in_memory();
        let script = Arc::new(Script::default());
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .providers(Arc::new(Providers))
            .project_context(workbench.clone())
            .skills(Arc::new(FsSkillCatalog::new(paths.clone())))
            .settings(|| RuntimeSettings {
                default_model: Some(ModelRef::new("test", "wide")),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        builder.adapter(script.clone());
        builder.tool(Arc::new(ReadTool));
        builder.tool(Arc::new(WriteTool));
        builder.tool(Arc::new(EditTool));
        builder.tool(Arc::new(LsTool::default()));
        builder.tool(Arc::new(GlobTool::default()));
        builder.tool(Arc::new(GrepTool::default()));
        builder.tool(Arc::new(SkillTool));
        builder.tool(Arc::new(SkillSearchTool));
        crate::prompts::register(&mut builder, config.clone(), paths);
        let project_id = workbench.project_for(&dir).unwrap();
        Self { harness: builder.build(), script, config, workbench, project_id, dir, base }
    }

    fn session(&self) -> Arc<Session> {
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    async fn send(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.script.requests.lock().clone()
    }

    fn roots(&self) -> Vec<PathBuf> {
        self.harness.context_rules(&self.dir).unwrap().roots().to_vec()
    }

    fn exclude(&self, kind: ExclusionKind, pattern: &str) {
        self.workbench.add_context_exclusion(&self.project_id, &self.roots(), kind, pattern).unwrap();
    }

    fn pin(&self, path: &str, range: Option<(u32, u32)>) -> String {
        let rules = self.harness.context_rules(&self.dir).unwrap();
        let pin = rules.new_pin(path, range.map(|r| r.0), range.map(|r| r.1), None).unwrap();
        self.workbench.add_context_pin(&self.project_id, &pin).unwrap();
        pin.id
    }

    /// 现在的系统提示。
    fn system(&self, session: &Session) -> String {
        self.harness.build_system_prompt(&session.meta(), &ModelRef::new("test", "wide"))
    }
}

/// 一个请求里模型能看到的全部文字：系统提示、每条消息的正文和工具调用的参数。
fn everything(request: &LlmRequest) -> String {
    let mut out = request.system.clone();
    for message in &request.messages {
        out.push('\n');
        out.push_str(&message.text());
        for call in &message.tool_calls {
            out.push('\n');
            out.push_str(&call.arguments.to_string());
        }
    }
    out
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 被排除的路径读不到也搜不到列不出_别的照常() {
    let rig = Rig::new();
    for pattern in ["secrets/", "*.pem", "/docs/private"] {
        rig.exclude(ExclusionKind::Path, pattern);
    }
    let s = rig.session();
    let calls = [
        ("read", json!({"path": "secrets/key.txt"})),
        ("read", json!({"path": "notes.pem"})),
        ("read", json!({"path": rig.dir.join("secrets/key.txt")})),
        ("read", json!({"path": "src/../secrets/key.txt"})),
        ("grep", json!({"pattern": "MARKER", "output_mode": "content"})),
        ("glob", json!({"pattern": "**/*"})),
        ("ls", json!({"path": ".", "depth": 4})),
        ("ls", json!({"path": "secrets"})),
        ("grep", json!({"pattern": "MARKER", "path": "docs/private"})),
        ("read", json!({"path": "src/a.rs"})),
        ("glob", json!({"pattern": "*", "path": "secrets"})),
    ];
    for (i, (name, args)) in calls.iter().enumerate() {
        rig.script.call(&format!("c{i}"), name, args.clone());
    }
    rig.send(&s, "look at the project").await;

    let results = tool_results(&s);
    assert_eq!(results.len(), calls.len());
    // 直接点到被排除路径的调用一律被拒绝
    for i in [0, 1, 2, 3, 7, 8, 10] {
        assert!(results[i].1, "call {i} must be refused: {}", results[i].0);
        for marker in [SECRET, PEM, PRIVATE] {
            assert!(!results[i].0.contains(marker));
        }
    }
    // 搜索和列目录照常执行，但结果里没有被排除的东西
    for i in [4, 5, 6] {
        assert!(!results[i].1, "call {i} runs: {}", results[i].0);
        let text = &results[i].0;
        for hidden in [SECRET, PEM, PRIVATE, "key.txt", "notes.pem", "plan.md", "secrets"] {
            assert!(!text.contains(hidden), "call {i} must not show {hidden}: {text}");
        }
        assert!(text.contains("src"), "call {i} still shows the rest: {text}");
    }
    assert!(results[4].0.contains(VISIBLE), "grep still finds the visible file");
    assert!(!results[9].1 && results[9].0.contains(VISIBLE), "the visible file reads as usual");

    // 最后一个请求（模型看到的全部）里没有任何被排除的正文
    let sent = everything(rig.requests().last().unwrap());
    for marker in [SECRET, PEM, PRIVATE] {
        assert!(!sent.contains(marker), "{marker} reached the model");
    }
    assert!(sent.contains(VISIBLE));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 去掉排除规则后又能读到() {
    let rig = Rig::new();
    rig.exclude(ExclusionKind::Path, "secrets/");
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secrets/key.txt"}));
    rig.send(&s, "read the key").await;
    assert!(tool_results(&s)[0].1);

    let id = rig.workbench.context_exclusions(&rig.project_id).unwrap()[0].id.clone();
    assert!(rig.workbench.remove_context_exclusion(&rig.project_id, &id).unwrap());
    rig.script.call("c2", "read", json!({"path": "secrets/key.txt"}));
    rig.send(&s, "read again").await;
    let results = tool_results(&s);
    assert!(!results[1].1 && results[1].0.contains(SECRET), "restored: {}", results[1].0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 写入和编辑被排除的路径也被拒绝() {
    let rig = Rig::new();
    let s = rig.session();
    // 先读一遍：编辑要求读过才能改，这样后面被拒绝就只可能是因为排除规则
    rig.script.call("c0", "read", json!({"path": "secrets/key.txt"}));
    rig.send(&s, "read the key").await;
    assert!(!tool_results(&s)[0].1);

    rig.exclude(ExclusionKind::Path, "secrets/");
    rig.script.call("c1", "write", json!({"path": "secrets/new.txt", "content": "x"}));
    rig.script.call("c2", "edit", json!({"path": "secrets/key.txt", "old_string": SECRET, "new_string": "changed"}));
    rig.send(&s, "edit the key").await;
    let results = tool_results(&s);
    assert_eq!(results.len(), 3);
    assert!(results[1..].iter().all(|(_, is_error)| *is_error), "{results:?}");
    assert!(!rig.dir.join("secrets/new.txt").exists(), "nothing was created");
    assert_eq!(std::fs::read_to_string(rig.dir.join("secrets/key.txt")).unwrap().trim(), SECRET, "nothing changed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 指令文件和全局指令被排除后不再发给模型() {
    let rig = Rig::new();
    let s = rig.session();
    let before = rig.system(&s);
    assert!(before.contains(PROJECT_RULE) && before.contains(GLOBAL_RULE), "both are read by default");

    rig.exclude(ExclusionKind::Path, "/AGENTS.md");
    let after_project = rig.system(&s);
    assert!(!after_project.contains(PROJECT_RULE), "the project file is no longer read");
    assert!(after_project.contains(GLOBAL_RULE), "the global file is a separate rule");

    rig.exclude(ExclusionKind::GlobalInstructions, "");
    let after_global = rig.system(&s);
    assert!(!after_global.contains(GLOBAL_RULE));
    assert!(!after_global.contains("# Project instructions"), "no instructions left, no empty section");

    // 真正发出去的请求也一样
    rig.send(&s, "hello").await;
    let sent = everything(&rig.requests()[0]);
    assert!(!sent.contains(PROJECT_RULE) && !sent.contains(GLOBAL_RULE));

    // 报告里也看得出：这两项不在系统提示的组成里
    let report = rig.harness.context_report(&s).unwrap();
    assert!(report.entries.iter().all(|e| e.group != djg_core::ContextGroup::ProjectInstructions));
    assert!(report.entries.iter().all(|e| e.group != djg_core::ContextGroup::GlobalInstructions));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 报告把指令和技能分开列出来() {
    let rig = Rig::new();
    let s = rig.session();
    let report = rig.harness.context_report(&s).unwrap();
    let group = |group: djg_core::ContextGroup| report.entries.iter().filter(|e| e.group == group).count();
    assert_eq!(group(djg_core::ContextGroup::GlobalInstructions), 1);
    assert_eq!(group(djg_core::ContextGroup::ProjectInstructions), 1);
    // 用户自己的目录里可能还有别的技能，所以只核对这两个都列出来了
    for name in ["p10-deploy", "p10-review"] {
        assert!(
            report.entries.iter().any(|e| e.group == djg_core::ContextGroup::Skills && e.label == name),
            "one entry per skill: {name}"
        );
    }
    assert!(group(djg_core::ContextGroup::Skills) >= 2);
    assert!(report.entries.iter().any(|e| e.label == "AGENTS.md"), "the project file is named relative to the project");
    let skills_total: u64 =
        report.entries.iter().filter(|e| e.group == djg_core::ContextGroup::Skills).map(|e| e.tokens).sum();
    assert!(skills_total > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 被排除的技能不列出也不能用() {
    let rig = Rig::new();
    let s = rig.session();
    let before = rig.system(&s);
    assert!(before.contains("p10-deploy") && before.contains("p10-review"));

    rig.exclude(ExclusionKind::Skill, "p10-deploy");
    let after = rig.system(&s);
    assert!(!after.contains("p10-deploy") && after.contains("p10-review"));

    rig.script.call("c1", "skill", json!({"name": "p10-deploy"}));
    rig.script.call("c2", "skill", json!({"name": "p10-review"}));
    rig.script.call("c3", "skill", json!({"name": "p10-nothing"}));
    rig.send(&s, "use the skill").await;
    let results = tool_results(&s);
    assert!(results[0].1 && !results[0].0.contains("MARKER-BODY-OF-p10-deploy"), "{}", results[0].0);
    assert!(!results[1].1 && results[1].0.contains("MARKER-BODY-OF-p10-review"), "the other skill works");
    // 找不到时列出的可用技能里也没有被排除的那个
    assert!(
        results[2].1 && results[2].0.contains("p10-review") && !results[2].0.contains("p10-deploy"),
        "{}",
        results[2].0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 技能文件在被排除的路径里也算排除() {
    let rig = Rig::new();
    let s = rig.session();
    rig.exclude(ExclusionKind::Path, ".claude/skills/p10-review/");
    let system = rig.system(&s);
    assert!(system.contains("p10-deploy") && !system.contains("p10-review"));
    rig.script.call("c1", "skill", json!({"name": "p10-review"}));
    rig.send(&s, "use the skill").await;
    let results = tool_results(&s);
    assert!(results[0].1 && !results[0].0.contains("MARKER-BODY-OF-p10-review"), "{}", results[0].0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 固定的文件每次请求都带上_改了文件就是新内容() {
    let rig = Rig::new();
    let pin = rig.pin("src/a.rs", None);
    let s = rig.session();
    rig.send(&s, "round one").await;
    assert!(rig.requests()[0].system.contains(VISIBLE), "the pinned file is in the system prompt");
    assert!(rig.requests()[0].system.contains("src/a.rs"));

    write(&rig.dir.join("src/a.rs"), "fn changed() {} // MARKER-NEW-TEXT\n");
    rig.send(&s, "round two").await;
    let last = rig.requests().last().unwrap().system.clone();
    assert!(last.contains("MARKER-NEW-TEXT") && !last.contains(VISIBLE), "always the file as it is now");

    // 取消固定之后不再带
    assert!(rig.workbench.remove_context_pin(&rig.project_id, &pin).unwrap());
    rig.send(&s, "round three").await;
    assert!(!rig.requests().last().unwrap().system.contains("MARKER-NEW-TEXT"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 固定的文件被排除之后不再发送_也说明原因() {
    let rig = Rig::new();
    rig.pin("secrets/key.txt", None);
    let s = rig.session();
    rig.send(&s, "round one").await;
    assert!(rig.requests()[0].system.contains(SECRET), "pinned and not excluded");

    rig.exclude(ExclusionKind::Path, "secrets/");
    rig.send(&s, "round two").await;
    assert!(!everything(rig.requests().last().unwrap()).contains(SECRET), "excluded after pinning: not sent");
    let report = rig.harness.context_report(&s).unwrap();
    assert!(
        report.entries.iter().any(|e| e.issue == Some(djg_core::PartIssue::Excluded)),
        "the panel can say why the pin is not in the request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 排除之前搜到和列出的结果不再回放给模型() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "grep", json!({"pattern": "MARKER", "output_mode": "content"}));
    rig.script.call("c2", "glob", json!({"pattern": "**/*.txt"}));
    rig.script.call("c3", "ls", json!({"path": ".", "depth": 2}));
    rig.send(&s, "search first").await;
    // 排除之前，搜到的东西当然在历史里
    rig.send(&s, "one more").await;
    let before = everything(rig.requests().last().unwrap());
    assert!(before.contains(SECRET) && before.contains("key.txt"), "the history carries what was found");

    rig.exclude(ExclusionKind::Path, "secrets/");
    rig.send(&s, "one more after excluding").await;
    let after = everything(rig.requests().last().unwrap());
    for hidden in [SECRET, "key.txt", "secrets"] {
        assert!(!after.contains(hidden), "{hidden} was found before the rule and must not be replayed: {after}");
    }
    // 记录本身没动：用户翻历史还是看得到当时的结果
    assert!(tool_results(&s).iter().any(|(text, _)| text.contains(SECRET)));
    // 搜索结果整条换成说明文字（没法逐行分辨哪些是排除之前的内容），让模型知道可以重新搜
    assert!(after.contains("omitted"), "the model is told why the result is gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 项目之外的路径不受项目规则影响() {
    let rig = Rig::new();
    rig.exclude(ExclusionKind::Path, "secrets/");
    // 项目之外的文件夹里恰好也有叫 secrets 的目录：规则只管这个项目
    let outside = rig.base.join("elsewhere");
    write(&outside.join("secrets/note.txt"), "MARKER-OUTSIDE");
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": outside.join("secrets/note.txt")}));
    rig.send(&s, "read a file outside the project").await;
    let results = tool_results(&s);
    assert!(!results[0].1 && results[0].0.contains("MARKER-OUTSIDE"), "{}", results[0].0);
}

fn hub_skill(base: &Path, name: &str, description: &str) {
    write(
        &base.join("data/skills").join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: {description}\n---\nMARKER-BODY-OF-{name}\n"),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 技能目录超阈值时折叠为检索_搜到后加载且尊重排除规则() {
    let rig = Rig::new();
    for i in 0..30 {
        hub_skill(&rig.base, &format!("hub-skill-{i}"), &format!("Global helper number {i} for routine chores"));
    }
    hub_skill(&rig.base, "hub-ledger", "QuokkaLedger reconciliation of quarterly invoices");
    hub_skill(&rig.base, "hub-hidden", "Sensitive internal vault rotation");
    rig.exclude(ExclusionKind::Skill, "hub-hidden");
    let s = rig.session();

    let system = rig.system(&s);
    assert!(system.contains("`skill_search`"), "deferred prompt should point to search: {system}");
    assert!(system.contains("p10-deploy"), "project skills stay inline: {system}");
    assert!(
        !system.contains("hub-skill-7") && !system.contains("QuokkaLedger"),
        "global catalog is deferred: {system}"
    );
    assert!(!system.contains("hub-hidden"));

    rig.script.call("s1", "skill_search", json!({"query": "QuokkaLedger invoices"}));
    rig.send(&s, "find ledger skill").await;
    let results = tool_results(&s);
    let s1 = &results.last().unwrap();
    assert!(!s1.1 && s1.0.contains("`hub-ledger`") && s1.0.contains("QuokkaLedger"), "{}", s1.0);

    rig.script.call("s2", "skill_search", json!({"query": "zzqwxnohit987"}));
    rig.send(&s, "find nothing").await;
    let results = tool_results(&s);
    assert!(results.last().unwrap().0.contains("No skills matched"), "{}", results.last().unwrap().0);

    rig.script.call("s3", "skill_search", json!({"query": "hub-hidden"}));
    rig.send(&s, "search excluded skill by name").await;
    let results = tool_results(&s);
    assert!(
        !results.last().unwrap().0.contains("- `hub-hidden`:"),
        "excluded skill must not be returned: {}",
        results.last().unwrap().0
    );

    rig.script.call("s4", "skill", json!({"name": "hub-ledger"}));
    rig.send(&s, "load found skill").await;
    let results = tool_results(&s);
    assert!(results.last().unwrap().0.contains("MARKER-BODY-OF-hub-ledger"), "{}", results.last().unwrap().0);

    rig.config.update(|c| c.skills.defer_threshold = Some(0)).unwrap();
    let full_system = rig.system(&s);
    assert!(
        full_system.contains("hub-skill-7") && full_system.contains("hub-ledger"),
        "threshold 0 lists all: {full_system}"
    );
    assert!(!full_system.contains("hub-hidden"));

    rig.config.update(|c| c.skills.defer_threshold = Some(1)).unwrap();
    assert!(rig.system(&s).contains("`skill_search`"), "custom small threshold defers again");

    for i in 30..80 {
        hub_skill(
            &rig.base,
            &format!("extra-{i}"),
            "Another fairly long description to pad catalog lines for size checks",
        );
    }
    rig.script.call("u1", "skill", json!({"name": "zzz-does-not-exist-999"}));
    rig.send(&s, "unknown skill").await;
    let results = tool_results(&s);
    let last = &results.last().unwrap().0;
    assert!(last.chars().count() < 600, "missing skill error must stay bounded: {last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 重复加载相同技能去重_文件改动后重新加载完整正文() {
    let rig = Rig::new();
    let s = rig.session();

    rig.script.call("c1", "skill", json!({"name": "p10-deploy"}));
    rig.send(&s, "load once").await;
    let results = tool_results(&s);
    assert!(!results[0].1 && results[0].0.contains("MARKER-BODY-OF-p10-deploy"));
    assert_eq!(s.loaded_skills().len(), 1);

    rig.script.call("c2", "skill", json!({"name": "p10-deploy"}));
    rig.send(&s, "load twice").await;
    let results = tool_results(&s);
    assert!(
        !results[1].1 && !results[1].0.contains("MARKER-BODY-OF-p10-deploy") && results[1].0.contains("already loaded"),
        "{}",
        results[1].0
    );
    assert_eq!(s.loaded_skills().len(), 1);

    let skill_file = rig.dir.join(".claude/skills/p10-deploy/SKILL.md");
    write(&skill_file, "---\nname: p10-deploy\ndescription: Does the p10-deploy job\n---\nMARKER-UPDATED-BODY-V2\n");
    rig.script.call("c3", "skill", json!({"name": "p10-deploy"}));
    rig.send(&s, "load changed").await;
    let results = tool_results(&s);
    assert!(
        !results[2].1 && results[2].0.contains("MARKER-UPDATED-BODY-V2"),
        "changed body must reload: {}",
        results[2].0
    );

    rig.script.call("c4", "skill", json!({"name": "p10-deploy", "force": true}));
    rig.send(&s, "force reload").await;
    let results = tool_results(&s);
    assert!(results[3].0.contains("MARKER-UPDATED-BODY-V2"), "force bypasses dedup: {}", results[3].0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 超长技能正文被截断入库后去重仍然命中() {
    let rig = Rig::new();
    let big_body = "x".repeat(40_000);
    write(
        &rig.dir.join(".claude/skills/p10-big/SKILL.md"),
        &format!("---\nname: p10-big\ndescription: Huge skill body for truncation test\n---\n{big_body}\n"),
    );
    let s = rig.session();

    rig.script.call("b1", "skill", json!({"name": "p10-big"}));
    rig.send(&s, "load big skill").await;
    let results = tool_results(&s);
    assert!(
        !results[0].1 && results[0].0.len() < 35_000 && results[0].0.contains("read_output"),
        "{}",
        results[0].0.len()
    );

    rig.script.call("b2", "skill", json!({"name": "p10-big"}));
    rig.send(&s, "load big skill again").await;
    let results = tool_results(&s);
    assert!(
        results[1].0.contains("already loaded"),
        "digest must come from header not truncated stored body: {}",
        results[1].0.len()
    );
}
