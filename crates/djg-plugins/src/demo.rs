//! 离线演示：不需要密钥，也不碰真实数据，在一个临时文件夹里走一遍「提议修改 → 拒绝 → 批准 → 恢复」。
//!
//! 它是一个完整、但被收窄了的内核：
//! - 模型是脚本化的 `DemoModel`，不联网；组装时没有注册任何网络协议的适配器，真实的模型服务根本够不着；
//! - 工具只有 `read` 和 `edit`，权限判断、审批、恢复版本走的是和正式使用时同一套代码；
//! - 数据目录、工作区、会话和权限配置都在系统临时目录下自己的文件夹里（`dajieguo-demo-…`），
//!   演示关掉就整个删掉；真实的数据目录、配置和凭据一概不读不写；
//! - 没有接请求账本，演示里的请求不会记进任何费用统计。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use djg_computer::ComputerHost;
use djg_core::store::{MemoryStore, SessionStore};
use djg_core::{
    ChunkStream, FinishReason, Harness, LlmAdapter, LlmError, LlmRequest, ModelRef, ProviderConfig, ProviderDirectory,
    Role, RuntimeSettings, StreamChunk,
};
use futures::StreamExt as _;
use serde_json::{Value, json};

use crate::boot::App;
use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::permission::PermissionHook;
use crate::sandbox::SeatbeltSandbox;
use crate::scheduler::Scheduler;
use crate::store_jsonl::JsonlStore;
use crate::tools;

/// 演示用的 Provider 与模型编号。
pub const PROVIDER_ID: &str = "demo";
pub const MODEL_ID: &str = "demo";
/// 演示用的协议名：只有 `DemoModel` 认它，没有任何网络适配器会接。
const PROTOCOL: &str = "demo";
/// 示例文件的名字，以及里面的拼写错误和改正后的样子。
pub const SAMPLE_FILE: &str = "message.txt";
const BROKEN: &str = "Hello, worl!";
const FIXED: &str = "Hello, world!";
/// 演示目录的名字前缀与标记文件：只有两样都对得上的目录才会被当作演示目录清理。
const PREFIX: &str = "dajieguo-demo-";
const MARKER: &str = ".dajieguo-demo";
/// 没人清理的演示目录（程序被强行结束留下的）超过这么久，下次开演示时顺手删掉。
const STALE_AFTER: Duration = Duration::from_secs(24 * 3600);

/// 示例文件现在的样子。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sample {
    /// 还是原来的样子（带着拼写错误）。
    Broken,
    /// 已经被改正。
    Fixed,
    /// 读不到，或者是别的内容。
    Other,
}

/// 一次演示用到的目录。
#[derive(Clone, Debug)]
pub struct Demo {
    root: PathBuf,
    /// 演示的工作区：里面只有一个示例文件。
    pub workspace: PathBuf,
}

impl Demo {
    /// 示例文件的完整路径。
    pub fn sample_path(&self) -> PathBuf {
        self.workspace.join(SAMPLE_FILE)
    }

    pub fn sample(&self) -> Sample {
        match fs::read_to_string(self.sample_path()) {
            Ok(text) if text.contains(FIXED) => Sample::Fixed,
            Ok(text) if text.contains(BROKEN) => Sample::Broken,
            _ => Sample::Other,
        }
    }

    /// 桌面和命令行共用真实恢复点。只接受本次演示的会话。
    pub fn restore_sample(&self, session: &djg_core::Session) -> Result<(), String> {
        use djg_core::{EventKind, ToolDisplay};
        let missing = ::djg_l10n::t!("找不到示例文件的恢复点。");
        if session.meta().workspace != self.workspace {
            return Err(missing.into());
        }
        let point = session
            .events()
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                EventKind::ToolResult { display: Some(ToolDisplay::Diff { checkpoint, .. }), .. } => checkpoint.clone(),
                _ => None,
            })
            .ok_or(missing)?;
        crate::checkpoint::restore(session, &point)
    }

    /// 短生命周期的命令行进程退出前等待目录清理完毕。
    pub fn cleanup_blocking(self) -> io::Result<()> {
        remove_demo_dir(&self.root);
        if self.root.try_exists()? {
            return Err(io::Error::other(::djg_l10n::t!("无法清理演示目录。")));
        }
        Ok(())
    }

    /// 删掉整个演示目录。在后台线程里做：界面线程不等文件系统。
    pub fn cleanup(&self) {
        let root = self.root.clone();
        std::thread::spawn(move || remove_demo_dir(&root));
    }
}

/// 只有演示这一个 Provider：真实的 DeepSeek 等服务在演示里看不见，也就选不到。
struct DemoDirectory;

impl ProviderDirectory for DemoDirectory {
    fn providers(&self) -> Vec<ProviderConfig> {
        let provider = json!({
            "id": PROVIDER_ID,
            "name": ::djg_l10n::t!("离线演示"),
            "protocol": PROTOCOL,
            "base_url": "",
            "api_key": "demo",
            "models": [{
                "id": MODEL_ID,
                "name": ::djg_l10n::t!("模拟模型"),
                "context_window": 32_000,
                "max_output_tokens": 4_000,
            }],
        });
        serde_json::from_value(provider).into_iter().collect()
    }
}

/// 脚本化的模型：按对话走到哪一步，决定下一句说什么、调哪个工具。不看用户具体写了什么。
///
/// 流程：先读示例文件 → 提议把拼写错误改正 → 工具结果出来后收尾。
/// 每次有新的用户消息都先重新读一遍文件，所以拒绝之后再试、恢复之后再试，都是同一条路。
struct DemoModel {
    file: PathBuf,
    calls: AtomicU64,
}

impl DemoModel {
    fn plan(&self, messages: &[djg_core::Message]) -> (String, Option<(&'static str, Value)>) {
        let fixed = fs::read_to_string(&self.file).is_ok_and(|text| text.contains(FIXED));
        // 最后一条是工具结果时，看它回答的是哪个工具
        let answered = messages
            .last()
            .filter(|m| m.role == Role::Tool)
            .and_then(|m| m.tool_call_id.as_deref())
            .and_then(|id| messages.iter().rev().flat_map(|m| m.tool_calls.iter()).find(|c| c.id == id))
            .map(|call| call.name.as_str());
        match answered {
            Some("read") => (
                ::djg_l10n::t!("第一行是 `Hello, worl!`，`world` 少写了一个 `d`。我来把它改正。").to_string(),
                Some(("edit", json!({ "path": SAMPLE_FILE, "old_string": BROKEN, "new_string": FIXED }))),
            ),
            Some("edit") if fixed => {
                (::djg_l10n::t!("已经改成 `Hello, world!`。展开上面的改动可以看到差异。").to_string(), None)
            }
            Some("edit") => (::djg_l10n::t!("好的，没有改动任何文件。需要的话，再叫我一次。").to_string(), None),
            _ if fixed => (::djg_l10n::t!("message.txt 已经是正确的了：`Hello, world!`。").to_string(), None),
            _ => (
                ::djg_l10n::t!("先看看 message.txt 里写了什么。").to_string(),
                Some(("read", json!({ "path": SAMPLE_FILE }))),
            ),
        }
    }
}

#[async_trait]
impl LlmAdapter for DemoModel {
    fn protocol(&self) -> &str {
        PROTOCOL
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        let (text, call) = self.plan(&request.messages);
        // 一小段一小段地吐字，看起来和真的模型一样在逐字输出
        let letters: Vec<char> = text.chars().collect();
        let mut chunks: Vec<StreamChunk> =
            letters.chunks(3).map(|piece| StreamChunk::Text(piece.iter().collect())).collect();
        match call {
            Some((name, args)) => {
                let id = format!("demo-call-{}", self.calls.fetch_add(1, Ordering::Relaxed) + 1);
                chunks.push(StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some(id),
                    name: Some(name.to_string()),
                    arguments: args.to_string(),
                });
                chunks.push(StreamChunk::Finish(FinishReason::ToolCalls));
            }
            None => chunks.push(StreamChunk::Finish(FinishReason::Stop)),
        }
        Ok(Box::pin(futures::stream::iter(chunks).then(|chunk| async move {
            tokio::time::sleep(Duration::from_millis(14)).await;
            Ok::<_, LlmError>(chunk)
        })))
    }
}

/// 建好演示用的临时目录和一个只够演示用的内核。
///
/// 返回的 `App` 与正式的内核同一个形状，界面可以直接拿去建 `Model`；
/// 演示结束时调 `harness.shutdown()` 再 `Demo::cleanup`。
pub fn boot(rt: tokio::runtime::Handle) -> io::Result<(App, Demo)> {
    sweep_stale();
    let root = new_root();
    fs::create_dir(&root)?;
    fs::write(root.join(MARKER), "Dajieguo offline demo. Safe to delete.\n")?;
    let demo = Demo { workspace: root.join("project"), root };
    fs::create_dir_all(&demo.workspace)?;
    fs::write(demo.sample_path(), format!("{BROKEN}\n"))?;

    let paths = AppPaths::at(demo.root.join("home"));
    paths.ensure()?;
    // 演示用自己的配置（全是默认值），不读用户的；界面语言是全局状态，也不在这里动它
    let config = ConfigStore::open(paths.clone());
    let store: Arc<dyn SessionStore> = match JsonlStore::new(paths.sessions_dir()) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            log::warn!("演示：无法打开会话存储，改用内存：{e}");
            Arc::new(MemoryStore::default())
        }
    };
    let workbench = crate::workbench::Workbench::in_memory();
    let billing = Arc::new(crate::billing::BillingLedger::new(config.clone(), workbench.clone()));
    let permissions = Arc::new(PermissionHook::new(config.clone()));
    // 演示里不接 MCP：只是让 `App` 的形状和正式的一致，从不对账，也就不会启动任何服务
    let mcp = crate::mcp::McpHost::new(config.clone(), workbench.clone(), paths.clone(), rt.clone());
    let rt_for_gw = rt.clone();
    let rt_for_sync = rt.clone();
    let mut builder = Harness::builder(rt)
        .policy(permissions.clone())
        .store(store)
        .providers(Arc::new(DemoDirectory))
        .sandbox(Arc::new(SeatbeltSandbox::detect(paths.home.clone())))
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
            auto_title: false,
            max_retries: 0,
            ..Default::default()
        });
    builder.adapter(Arc::new(DemoModel { file: demo.sample_path(), calls: AtomicU64::new(0) }));
    tools::register_demo(&mut builder);
    builder.hook(permissions.clone());
    let harness = builder.build();

    let gateway = crate::gateway::GatewayHost::new(harness.clone(), config.clone(), billing.clone(), &paths, rt_for_gw);
    let schedules = Scheduler::new(harness.clone(), config.clone(), workbench.clone());
    let computer = Arc::new(ComputerHost::new(paths.computer_dir(), env!("CARGO_PKG_VERSION")));
    let browser = Arc::new(crate::browser::BrowserHost::new(paths.browser_dir()));
    let templates = crate::templates::TemplateStore::open(&paths);
    let prices = crate::pricing::PriceCatalog::bundled();
    let netlog = crate::netlog::NetworkLog::new(config.clone(), &paths);
    let auditlog = crate::auditlog::AuditLog::new(config.clone(), &paths);
    let skills = Arc::new(crate::skills::FsSkillCatalog::with_config(paths.clone(), config.clone()));
    let sync = crate::sync::SyncService::new(
        paths.clone(),
        config.clone(),
        templates.clone(),
        workbench.clone(),
        rt_for_sync,
        crate::sync::account_base_url(),
    );
    Ok((
        App {
            community: None,
            harness,
            config,
            paths,
            computer,
            browser,
            schedules,
            templates,
            billing,
            workbench,
            permissions,
            mcp,
            gateway,
            netlog,
            auditlog,
            prices,
            skills,
            sync,
        },
        demo,
    ))
}

fn new_root() -> PathBuf {
    std::env::temp_dir().join(format!("{PREFIX}{}-{}", std::process::id(), uuid::Uuid::new_v4()))
}

/// 是不是演示目录：名字有前缀，里面有标记文件。
fn is_demo_dir(path: &Path) -> bool {
    path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(PREFIX))
        && path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        && path.join(MARKER).symlink_metadata().is_ok_and(|meta| meta.is_file())
}

/// 删掉演示目录。标记文件留到最后删：中途失败了，目录仍然认得出是演示目录，下次还能清。
fn remove_demo_dir(root: &Path) {
    if !is_demo_dir(root) {
        return;
    }
    for attempt in 1..=5u64 {
        let mut failed = false;
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten().filter(|entry| entry.file_name() != MARKER) {
                let path = entry.path();
                let removed = if path.is_dir() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
                if let Err(e) = removed {
                    log::warn!("演示：删除 {} 失败：{e}", path.display());
                    failed = true;
                }
            }
        }
        if !failed {
            let _ = fs::remove_file(root.join(MARKER));
            if fs::remove_dir(root).is_ok() || !root.exists() {
                return;
            }
        }
        // 刚结束的会话可能还在写文件，稍等再来
        std::thread::sleep(Duration::from_millis(200 * attempt));
    }
}

/// 清掉上次没来得及清理的演示目录（程序被强行结束时会留下）。
fn sweep_stale() {
    let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_demo_dir(&path) {
            continue;
        }
        let age = fs::metadata(path.join(MARKER))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        if age.is_some_and(|age| age > STALE_AFTER) {
            remove_demo_dir(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use djg_core::{AllowScope, ApprovalDecision, EventKind, Part, SendMode, Session, ToolDisplay};

    use super::*;

    async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !ready() {
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn idle(app: &App, session: &Arc<Session>) {
        tokio::time::timeout(Duration::from_secs(20), app.harness.agent(session).wait_idle()).await.unwrap();
    }

    fn send(app: &App, session: &Arc<Session>, text: &str) {
        app.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
    }

    /// 等审批卡出现，返回它的编号。
    async fn approval(app: &App, session: &Arc<Session>) -> String {
        wait_until("approval card", || !app.harness.pending_interactions(&session.id).is_empty()).await;
        app.harness.pending_interactions(&session.id)[0].id().to_string()
    }

    #[tokio::test]
    async fn 离线演示完整走一遍_拒绝不改文件_批准才改_恢复回到原样() {
        let (app, demo) = boot(tokio::runtime::Handle::current()).unwrap();
        assert!(is_demo_dir(&demo.root), "the demo lives in its own marked temp dir");
        assert!(!app.paths.home.starts_with(AppPaths::discover().home), "never inside the real data dir");
        assert_eq!(demo.sample(), Sample::Broken);

        // 只有演示这一个 Provider 和模型：真实的服务选不到
        let providers = app.harness.providers();
        assert_eq!(providers.len(), 1);
        assert_eq!((providers[0].id.as_str(), providers[0].protocol.as_str()), (PROVIDER_ID, PROTOCOL));
        assert!(app.harness.adapter("openai-chat").is_none(), "no network adapter is registered");

        let session = app.harness.new_session(demo.workspace.clone()).unwrap();
        // 第一轮：先读文件，再提议修改，停在审批上
        send(&app, &session, "fix it");
        let first = approval(&app, &session).await;
        let pending = app.harness.pending_interactions(&session.id);
        assert_eq!(pending.len(), 1);
        // 审批前文件原封不动
        assert_eq!(demo.sample(), Sample::Broken);

        // 拒绝：文件没有变化，模型收尾
        assert!(app.harness.resolve_approval(&first, ApprovalDecision::Deny { feedback: None }));
        idle(&app, &session).await;
        assert_eq!(demo.sample(), Sample::Broken, "a denied edit leaves the file untouched");

        // 再试一次并批准：文件被改正，并留下恢复版本
        send(&app, &session, "try again");
        let second = approval(&app, &session).await;
        assert_ne!(first, second);
        assert!(app.harness.resolve_approval(&second, ApprovalDecision::Allow(AllowScope::Once)));
        idle(&app, &session).await;
        assert_eq!(demo.sample(), Sample::Fixed);
        assert_eq!(fs::read_to_string(demo.sample_path()).unwrap(), format!("{FIXED}\n"));

        // 恢复：回到修改前的样子
        let checkpoint = session
            .events()
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                EventKind::ToolResult { display: Some(ToolDisplay::Diff { checkpoint: Some(id), .. }), .. } => {
                    Some(id.clone())
                }
                _ => None,
            })
            .expect("the approved edit names its restore point");
        assert!(crate::checkpoint::available(&session, &checkpoint), "the restore point is on disk");
        demo.restore_sample(&session).unwrap();
        assert_eq!(demo.sample(), Sample::Broken, "restoring brings the original file back");

        // 演示再来一轮也照样走得通（恢复之后重新读、重新提议）
        send(&app, &session, "once more");
        let third = approval(&app, &session).await;
        assert!(app.harness.resolve_approval(&third, ApprovalDecision::Deny { feedback: None }));
        idle(&app, &session).await;
        assert_eq!(demo.sample(), Sample::Broken);

        // 清理：整个目录消失；不带标记的目录不会被碰
        let root = demo.root.clone();
        app.harness.shutdown();
        remove_demo_dir(&root);
        assert!(!root.exists());
    }

    #[test]
    fn 清理只认带标记的演示目录() {
        let unmarked = std::env::temp_dir().join(format!("{PREFIX}unmarked-{}", std::process::id()));
        fs::create_dir_all(&unmarked).unwrap();
        fs::write(unmarked.join("keep.txt"), "x").unwrap();
        remove_demo_dir(&unmarked);
        assert!(unmarked.join("keep.txt").exists(), "a directory without the marker is never removed");
        fs::remove_dir_all(&unmarked).unwrap();

        let elsewhere = std::env::temp_dir().join(format!("other-{}", std::process::id()));
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join(MARKER), "x").unwrap();
        remove_demo_dir(&elsewhere);
        assert!(elsewhere.exists(), "a directory without the name prefix is never removed");
        fs::remove_dir_all(&elsewhere).unwrap();
    }
}
