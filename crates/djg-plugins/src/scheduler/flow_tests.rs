//! 跨项目检查组的端到端验证（方案 Q05）：用进程内模型跑完整的「到点 → 分项目运行 → 汇总提醒 → 受控重试」，
//! 不碰网络和真实数据目录。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use async_trait::async_trait;
use chrono::NaiveTime;
use djg_core::report::{self, Outcome};
use djg_core::schedule::Schedule;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, ProviderConfig, ProviderDirectory, Role,
    RuntimeSettings, StreamChunk, Tool, ToolContext, ToolDisplay, ToolKind, ToolOutput,
};
use serde_json::{Value, json};

use super::*;

/// 按提示词里的关键字决定怎么答：`FAIL` 认证失败，`BLOCK` 先调一次命令（被「没有沙箱」挡下）再收尾，
/// `FAILAFTER` 先调命令再认证失败，其余正常回答。
struct Model {
    calls: Mutex<HashMap<String, usize>>,
    delay_ms: AtomicU64,
    /// 模型服务的地址；测试里改它来模拟「服务商换了地址」。
    base_url: Mutex<String>,
    /// 每次请求实际用的（服务商，模型），按发出的先后。
    used: Mutex<Vec<String>>,
    /// 第二个服务商 `other` 在不在设置里；测试里关掉它来模拟「项目偏好指向的服务商被删了」。
    other: AtomicBool,
}

impl Model {
    fn count(&self, key: &str) -> usize {
        self.calls.lock().get(key).copied().unwrap_or(0)
    }
}

impl ProviderDirectory for Model {
    fn providers(&self) -> Vec<ProviderConfig> {
        let mut providers = vec![
            serde_json::from_value(
                json!({"id":"test","name":"test","protocol":"local","base_url":*self.base_url.lock(),"models":[{"id":"test"}]}),
            )
            .unwrap(),
        ];
        if self.other.load(Ordering::SeqCst) {
            providers.push(
                serde_json::from_value(
                    json!({"id":"other","name":"other","protocol":"local","base_url":"http://localhost:9/v1","models":[{"id":"small"}]}),
                )
                .unwrap(),
            );
        }
        providers
    }
}

#[async_trait]
impl LlmAdapter for Model {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> Result<ChunkStream, LlmError> {
        let text = r.messages.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
        self.used.lock().push(r.model.clone());
        let key = ["FAILAFTER", "FAIL", "BLOCK"].into_iter().find(|k| text.contains(k)).unwrap_or("OK");
        *self.calls.lock().entry(key.to_owned()).or_default() += 1;
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let after_tool = r.messages.iter().any(|m| m.role == Role::Tool);
        let chunks = match key {
            "FAIL" => return Err(LlmError::Auth("bad key".into())),
            "FAILAFTER" if after_tool => return Err(LlmError::Auth("bad key".into())),
            "BLOCK" | "FAILAFTER" if !after_tool => vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("c1".into()),
                    name: Some("bash".into()),
                    arguments: json!({"command": if key == "BLOCK" { "cargo test" } else { "echo hi" }}).to_string(),
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ],
            _ => vec![StreamChunk::Text("checked".into()), StreamChunk::Finish(FinishReason::Stop)],
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

/// 没有命令沙箱的系统上，`bash` 给定时任务的回答：`echo` 假装能跑，其余一律被挡下。
struct NoSandboxBash;

#[async_trait]
impl Tool for NoSandboxBash {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> String {
        "bash".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    async fn execute(&self, args: Value, _: ToolContext) -> ToolOutput {
        let command = args["command"].as_str().unwrap_or_default().to_owned();
        if command.starts_with("echo") {
            return ToolOutput::ok("hi");
        }
        // 和真的 `bash` 一样带上命令详情：运行结束时记下的「执行了几条命令、几条没成功」看的就是它
        ToolOutput::err(::djg_l10n::t!("命令沙箱不可用，已阻止执行。")).display(ToolDisplay::Command {
            command,
            output: String::new(),
            exit_code: None,
            truncated: false,
        })
    }
}

struct Rig {
    dir: PathBuf,
    scheduler: Scheduler,
    workbench: Arc<Workbench>,
    model: Arc<Model>,
    config: Arc<ConfigStore>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn unopened_rig() -> Rig {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let paths = crate::AppPaths::at(dir.clone());
    paths.ensure().unwrap();
    let config = ConfigStore::open(paths.clone());
    let model = Arc::new(Model {
        calls: Mutex::default(),
        delay_ms: AtomicU64::new(0),
        base_url: Mutex::new("local".into()),
        used: Mutex::default(),
        other: AtomicBool::new(true),
    });
    let workbench = Workbench::in_memory();
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(crate::store_jsonl::JsonlStore::new(paths.sessions_dir()).unwrap()))
        .providers(model.clone())
        .project_models(workbench.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    builder.adapter(model.clone()).tool(Arc::new(NoSandboxBash));
    let harness = builder.build();
    let scheduler = Scheduler::new(harness, config.clone(), workbench.clone());
    Rig { dir, scheduler, workbench, model, config }
}

fn rig() -> Rig {
    let rig = unopened_rig();
    rig.scheduler.0.open().unwrap();
    rig
}

impl Rig {
    /// 新建一个断网只读的定时任务，工作文件夹是 `dir` 下各自独立的目录。
    fn task(&self, name: &str, prompt: &str) -> String {
        let workspace = self.dir.join(format!("project-{name}"));
        std::fs::create_dir_all(&workspace).unwrap();
        let mut task = Task::new(name, prompt, Schedule::Every { minutes: 60 }, now_ms());
        task.workspace = Some(workspace.to_string_lossy().into_owned());
        let id = task.id.clone();
        self.scheduler.upsert(task).unwrap();
        id
    }

    fn group(&self, ids: &[String]) -> String {
        self.scheduler.group_daily("morning".into(), NaiveTime::from_hms_opt(9, 0, 0).unwrap(), ids).unwrap();
        self.scheduler.get(&ids[0]).unwrap().workflow.unwrap().id
    }

    fn next_run(&self, id: &str) -> i64 {
        self.scheduler.get(id).unwrap().next_run.unwrap()
    }

    fn running(&self, ids: &[String]) -> usize {
        ids.iter().filter(|id| self.scheduler.get(id).unwrap().is_running()).count()
    }

    async fn settle(&self, ids: &[String]) {
        for _ in 0..400 {
            if self.running(ids) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("runs did not finish");
    }

    /// 像调度器每 10 秒一轮那样推进，直到这一批的每个任务都轮到过（同组最多同时跑两项，第三项要等下一轮）。
    async fn drive(&self, ids: &[String], at: i64) {
        for round in 0..10 {
            self.scheduler.0.tick(at + 1_000 + round);
            self.settle(ids).await;
            if ids.iter().all(|id| self.scheduler.get(id).unwrap().next_run != Some(at)) {
                return;
            }
        }
        panic!("the batch did not get through");
    }

    fn lines(&self, at: i64) -> Vec<report::Line> {
        let date = chrono::TimeZone::timestamp_millis_opt(&Local, at).single().unwrap().date_naive();
        report::day_lines(&self.scheduler.list(), date, |run| self.scheduler.run_facts(run))
    }

    fn notes(&self, kind: &str) -> Vec<crate::workbench::notify::Notification> {
        self.workbench.notifications(Some(kind), false, 50).unwrap()
    }

    /// 用户在项目设置里给 `rig.task(name, ..)` 的那个项目选了模型。
    fn prefer(&self, name: &str, provider: &str, model: &str) {
        let workspace = self.dir.join(format!("project-{name}"));
        let project_id = self.workbench.project_for(&workspace).unwrap();
        let model = djg_core::ModelRef::new(provider, model);
        let recipient = self.scheduler.0.harness.recipient_for(Some(&model), None).unwrap();
        self.workbench
            .set_project_model(&crate::workbench::models::ProjectModel {
                project_id,
                provider_id: model.provider,
                model_id: model.model,
                reasoning_effort: None,
                context_limit: None,
                recipient,
                updated_at: 0,
            })
            .unwrap();
    }
}

#[tokio::test]
async fn 九点三个项目一项完成一项失败一项平台不支持只有一条汇总提醒() {
    let rig = rig();
    let ids: Vec<String> = [("web", "check OK"), ("api", "check FAIL"), ("docs", "check BLOCK")]
        .into_iter()
        .map(|(name, prompt)| rig.task(name, prompt))
        .collect();
    let group = rig.group(&ids);
    let at = rig.next_run(&ids[0]);

    rig.drive(&ids, at).await;

    let lines = rig.lines(at);
    assert_eq!(lines.len(), 3, "one line per project");
    let outcome = |name: &str| lines.iter().find(|l| l.task_name == name).unwrap().outcome;
    assert_eq!(outcome("web"), Outcome::Done);
    assert_eq!(outcome("api"), Outcome::Failed);
    assert_eq!(outcome("docs"), Outcome::Unsupported);
    let batches = report::batches(&lines);
    assert_eq!(batches.len(), 1);
    assert!(batches[0].finished());

    let summaries = rig.notes("summary");
    assert_eq!(summaries.len(), 1, "exactly one summary for the whole batch");
    assert_eq!(summaries[0].dedupe_key, format!("summary:{group}:{at}"));
    assert!(rig.notes("failure").is_empty(), "members of a scheduled batch do not notify one by one");

    // 到点后再检查一遍：没有重复派发
    rig.scheduler.0.tick(at + 2_000);
    rig.settle(&ids).await;
    assert_eq!((rig.model.count("OK"), rig.model.count("FAIL"), rig.model.count("BLOCK")), (1, 1, 2));
    assert_eq!(rig.notes("summary").len(), 1);

    // 受控重试：只有失败的那一项产生新的调用，重复点击指向同一次
    let failed = ids[1].clone();
    let task = rig.scheduler.get(&failed).unwrap();
    let previous = task.last_run.clone().unwrap();
    assert_eq!(rig.scheduler.retry_blocker(&task, &previous), None, "a failure without commands can be retried");
    let first = rig.scheduler.retry_read_only(&failed, &previous, "click-1").unwrap();
    let again = rig.scheduler.retry_read_only(&failed, &previous, "click-1").unwrap();
    assert_eq!(first, again, "a repeated click returns the same attempt");
    rig.settle(&ids).await;
    assert_eq!((rig.model.count("OK"), rig.model.count("FAIL"), rig.model.count("BLOCK")), (1, 2, 2));
    let retried = rig.scheduler.get(&failed).unwrap();
    assert_eq!(retried.last_run.as_ref().unwrap().retry_of, previous.id);
    assert!(retried.recent_runs.iter().any(|r| r.id == previous.id), "the old result is kept");
    assert_eq!(rig.notes("summary").len(), 1, "a retry does not produce another batch summary");
}

#[tokio::test]
async fn 同一个检查组同时最多跑两项第三项等空位后才开始汇总等全部结束() {
    let rig = rig();
    rig.model.delay_ms.store(250, Ordering::SeqCst);
    let ids: Vec<String> = ["a", "b", "c"].into_iter().map(|n| rig.task(n, "check OK")).collect();
    rig.group(&ids);
    let at = rig.next_run(&ids[0]);

    rig.scheduler.0.tick(at + 1_000);
    assert_eq!(rig.running(&ids), 2, "two at a time");
    assert!(ids.iter().any(|id| rig.scheduler.get(id).unwrap().next_run == Some(at)), "the third still waits");

    for _ in 0..100 {
        if rig.running(&ids) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(rig.notes("summary").is_empty(), "no summary while a member has not even started");

    rig.scheduler.0.tick(at + 2_000);
    assert_eq!(rig.running(&ids), 1);
    rig.settle(&ids).await;
    assert_eq!(rig.notes("summary").len(), 1);
    assert_eq!(rig.model.count("OK"), 3);
}

#[tokio::test]
async fn 睡眠后补跑一次且不连环补() {
    let rig = rig();
    let id = rig.task("nap", "check OK");
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks[0].next_run = Some(now - 3 * 3_600_000);
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.count("OK"), 1, "one catch-up run for the missed hours");
    assert!(rig.next_run(&id) > now, "the next run is in the future");
    rig.scheduler.0.tick(now + 1_000);
    assert_eq!(rig.model.count("OK"), 1);
}

#[tokio::test]
async fn 不补跑的任务记为错过并写进运行索引() {
    let rig = rig();
    let id = rig.task("late", "check OK");
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks[0].catch_up = false;
            tasks[0].next_run = Some(now_ms() - 3 * 3_600_000);
            Ok(())
        })
        .unwrap();
    let at = rig.next_run(&id);
    rig.scheduler.0.tick(now_ms());
    let task = rig.scheduler.get(&id).unwrap();
    assert_eq!(task.recent_skips.len(), 1);
    assert_eq!(task.recent_skips[0].kind, Some(SkipKind::Missed));
    assert_eq!(rig.model.count("OK"), 0);
    let rows = rig.workbench.runs(&Default::default(), 10).unwrap();
    let skipped = rows.iter().find(|r| r.status.as_deref() == Some("skipped")).expect("a skipped row");
    assert_eq!((skipped.scheduled_for, skipped.failure.as_deref()), (Some(at), Some("missed")));
    assert_eq!(rig.lines(at)[0].outcome, Outcome::Missed);
}

#[tokio::test]
async fn 每日预算按份额预留_同时到点的任务各占一份_分完后才跳过() {
    let rig = rig();
    rig.config.update(|c| c.schedule.daily_token_budget = Some(100_000)).unwrap();
    // 每日预算 10 万、一份至少 5 万：前两个任务各占一份，第三个任务这时只能被跳过
    let ids: Vec<String> = ["first", "second", "third"].into_iter().map(|name| rig.task(name, "check OK")).collect();
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            for task in tasks.iter_mut() {
                task.next_run = Some(now - 1_000);
            }
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    assert_eq!(rig.scheduler.0.daily_budget.lock().reserved, 100_000, "two shares are held while both run");
    rig.settle(&ids).await;
    let skipped = ids.iter().filter(|id| !rig.scheduler.get(id).unwrap().recent_skips.is_empty()).count();
    assert_eq!(skipped, 1, "only the task that found nothing left is skipped");
    assert_eq!(rig.notes("budget").len(), 1);
    assert_eq!(rig.model.count("OK"), 2);
    // 跑完后用不完的部分退回，当天还能再跑别的任务
    let held = rig.scheduler.0.daily_budget.lock().reserved;
    assert!(held < 100_000, "the unused part of each share is given back, {held} still held");
}

#[tokio::test]
async fn 单独设了预算的任务按自己的预算预留() {
    let rig = rig();
    rig.config.update(|c| c.schedule.daily_token_budget = Some(1_000_000)).unwrap();
    let id = rig.task("own", "check OK");
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks[0].token_budget = Some(30_000);
            tasks[0].next_run = Some(now - 1_000);
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    assert_eq!(rig.scheduler.0.daily_budget.lock().reserved, 30_000);
    rig.settle(&[id]).await;
}

#[tokio::test]
async fn 检查组成员不能改时间或权限但可以改名字和提示词() {
    let rig = rig();
    let ids: Vec<String> = ["a", "b"].into_iter().map(|n| rig.task(n, "check OK")).collect();
    rig.group(&ids);
    let next = rig.next_run(&ids[0]);
    let mut edited = rig.scheduler.get(&ids[0]).unwrap();
    edited.name = "renamed".into();
    edited.prompt = "check OK again".into();
    rig.scheduler.upsert(edited.clone()).unwrap();
    assert_eq!(rig.scheduler.get(&ids[0]).unwrap().name, "renamed");
    assert_eq!(rig.next_run(&ids[0]), next, "editing the text keeps the slot already scheduled");

    let mut wider = edited.clone();
    wider.allow_network = true;
    assert!(rig.scheduler.upsert(wider).is_err(), "permission changes need the member to leave the group first");
    let mut moved = edited;
    moved.schedule = Schedule::Daily { hour: 7, minute: 0 };
    assert!(rig.scheduler.upsert(moved).is_err());

    rig.scheduler.dissolve_group(&rig.scheduler.get(&ids[0]).unwrap().workflow.unwrap().id).unwrap();
    assert!(ids.iter().all(|id| rig.scheduler.get(id).unwrap().workflow.is_none()));
}

#[tokio::test]
async fn 立即运行整组按并发上限排队() {
    let rig = rig();
    rig.model.delay_ms.store(200, Ordering::SeqCst);
    let ids: Vec<String> = ["a", "b", "c"].into_iter().map(|n| rig.task(n, "check OK")).collect();
    let group = rig.group(&ids);
    assert_eq!(rig.scheduler.run_group_now(&group).unwrap(), 3);
    assert!(rig.scheduler.run_group_now(&group).is_err(), "everything is already queued");
    rig.scheduler.0.tick(now_ms());
    assert_eq!(rig.running(&ids), 2);
    for _ in 0..100 {
        if rig.running(&ids) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    rig.scheduler.0.tick(now_ms());
    rig.settle(&ids).await;
    assert_eq!(rig.model.count("OK"), 3);
    // 手动运行不移动原定的下一次，也不算一批
    assert!(ids.iter().all(|id| rig.scheduler.get(id).unwrap().next_run.is_some()));
    assert!(rig.notes("summary").is_empty());
}

#[tokio::test]
async fn 跑过命令的失败不能一键重试() {
    let rig = rig();
    let id = rig.task("risky", "check FAILAFTER");
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks[0].next_run = Some(now - 1_000);
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    rig.settle(std::slice::from_ref(&id)).await;
    let task = rig.scheduler.get(&id).unwrap();
    let previous = task.last_run.clone().unwrap();
    assert_eq!(previous.status, RunStatus::Failed);
    assert!(rig.scheduler.retry_blocker(&task, &previous).is_some());
    let calls = rig.model.count("FAILAFTER");
    assert!(rig.scheduler.retry_read_only(&id, &previous, "click").is_err());
    assert_eq!(rig.model.count("FAILAFTER"), calls, "nothing was sent to the model again");
}

#[tokio::test]
async fn 只有站内已经说过的结局才不再单独弹系统通知() {
    let rig = rig();
    let fine = rig.task("fine", "check OK");
    let broken = rig.task("broken", "check FAIL");
    let ids = [fine.clone(), broken.clone()];
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks.iter_mut().for_each(|task| task.next_run = Some(now - 1_000));
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    rig.settle(&ids).await;

    let reported = |id: &str| {
        let task = rig.scheduler.get(id).unwrap();
        let run = task.last_run.clone().unwrap();
        rig.scheduler.reported_in_notes(&task, &run)
    };
    assert!(!reported(&fine), "a plain success is announced by the system notification itself");
    assert!(reported(&broken), "a failure already has a note in the app");
}

#[tokio::test]
async fn 接收方变了的定时任务要重新确认后才运行() {
    let rig = rig();
    let id = rig.task("nightly", "check OK");
    let at = rig.next_run(&id);
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()));

    *rig.model.base_url.lock() = "https://elsewhere.example/v1".into();
    let task = rig.scheduler.get(&id).unwrap();
    assert!(rig.scheduler.recipient_changed(&task));
    rig.scheduler.0.tick(at + 1_000);
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.count("OK"), 0, "nothing was sent to the new address");
    let task = rig.scheduler.get(&id).unwrap();
    assert!(task.last_run.is_none(), "it never started");
    assert_eq!(task.recent_skips.last().and_then(|skip| skip.kind), Some(SkipKind::Blocked));
    assert_eq!(rig.notes("failure").len(), 1, "the user is told why it did not run");
    assert!(rig.scheduler.run_now(&id).is_err(), "a manual run is held back as well");

    // 打开任务确认后重新保存，才继续运行
    rig.scheduler.upsert(task).unwrap();
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()));
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.count("OK"), 1);
}

#[tokio::test]
async fn 项目偏好换了接收方的定时任务要重新确认后才运行() {
    let rig = rig();
    let id = rig.task("nightly", "check OK");
    let at = rig.next_run(&id);
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()));

    // 用户给这个项目选了另一个服务商的模型：任务没选过模型，本来会跟着项目走，所以要先确认
    rig.prefer("nightly", "other", "small");
    let task = rig.scheduler.get(&id).unwrap();
    assert!(rig.scheduler.recipient_changed(&task), "the project now sends somewhere else");
    rig.scheduler.0.tick(at + 1_000);
    rig.settle(std::slice::from_ref(&id)).await;
    assert!(rig.model.used.lock().is_empty(), "nothing was sent to either service");
    assert!(rig.scheduler.get(&id).unwrap().last_run.is_none());
    assert!(rig.scheduler.run_now(&id).is_err(), "a manual run is held back as well");

    // 重新保存（确认接收方）之后运行，用的是项目选的模型
    rig.scheduler.upsert(task).unwrap();
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()));
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.used.lock().as_slice(), ["small"], "the run used the model the project prefers");
}

#[tokio::test]
async fn 任务自己选了模型就不受项目偏好影响() {
    let rig = rig();
    let id = rig.task("pinned", "check OK");
    let mut task = rig.scheduler.get(&id).unwrap();
    task.model = Some(djg_core::ModelRef::new("test", "test"));
    rig.scheduler.upsert(task).unwrap();

    rig.prefer("pinned", "other", "small");
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()), "the task named its model itself");
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.used.lock().as_slice(), ["test"]);

    // 项目偏好指向的服务商没了：自己选了模型的任务照常运行，不被项目的问题拖住
    rig.model.other.store(false, Ordering::SeqCst);
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.used.lock().as_slice(), ["test", "test"]);
}

#[tokio::test]
async fn 项目偏好失效时定时任务失败而不是改发全局默认() {
    let rig = rig();
    let id = rig.task("broken", "check OK");
    rig.prefer("broken", "other", "small");
    // 先把这个任务按现在的偏好重新确认一遍
    rig.scheduler.upsert(rig.scheduler.get(&id).unwrap()).unwrap();
    assert!(!rig.scheduler.recipient_changed(&rig.scheduler.get(&id).unwrap()));

    // 偏好指向的服务商被删了
    rig.model.other.store(false, Ordering::SeqCst);
    rig.scheduler.run_now(&id).unwrap_err();
    rig.settle(std::slice::from_ref(&id)).await;
    assert!(rig.model.used.lock().is_empty(), "the global default must not receive the project's content");
    let task = rig.scheduler.get(&id).unwrap();
    let message = task.last_run.as_ref().map(|run| run.message.clone()).unwrap_or_default();
    let problem = djg_core::PreferenceProblem::ProviderGone(djg_core::ModelRef::new("other", "small"));
    assert!(message.contains(&problem.to_string()), "the run explains what to fix: {message}");

    // 服务商回来之后一切照常
    rig.model.other.store(true, Ordering::SeqCst);
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.model.used.lock().as_slice(), ["small"]);
}

#[tokio::test]
async fn 老任务没记过接收方时升级后认下当前的() {
    // 老版本存下的任务文件里没有 reviewed_recipient
    let rig = unopened_rig();
    let mut legacy = Task::new("legacy", "check OK", Schedule::Every { minutes: 60 }, now_ms());
    legacy.reviewed_policy = true;
    let id = legacy.id.clone();
    let file = crate::AppPaths::at(rig.dir.clone()).schedules_file();
    std::fs::write(&file, serde_json::to_vec(&json!({ "tasks": [legacy] })).unwrap()).unwrap();
    assert!(!std::fs::read_to_string(&file).unwrap().contains("reviewed_recipient"));

    rig.scheduler.0.open().unwrap();
    let task = rig.scheduler.get(&id).unwrap();
    assert!(task.reviewed_recipient.is_some(), "the current recipient is adopted");
    assert!(!rig.scheduler.recipient_changed(&task));
}

// ---- 清单的读写与调度循环的睡眠 ----------------------------------------------------------------

/// 订阅以后调度器一共广播了几次「定时任务有变化」；`next` 一次取一个收到的事件。
fn broadcasts(mut next: impl FnMut() -> Option<HarnessEvent>) -> usize {
    let mut seen = 0;
    while let Some(HarnessEvent::SchedulesChanged) = next() {
        seen += 1;
    }
    seen
}

#[tokio::test]
async fn 启用的任务数直接数_清单版本只在真的换了清单时才动() {
    let rig = rig();
    assert_eq!(rig.scheduler.enabled_count(), 0);
    let before = rig.scheduler.revision();
    let on = rig.task("on", "check OK");
    let off = rig.task("off", "check OK");
    assert_eq!(rig.scheduler.enabled_count(), 2);
    assert!(rig.scheduler.revision() > before);
    rig.scheduler.set_enabled(&off, false).unwrap();
    assert_eq!(rig.scheduler.enabled_count(), 1, "counted without copying the list");
    assert!(rig.scheduler.get(&on).unwrap().enabled);

    // 被挡下的修改不换清单，版本不动
    let start = rig.scheduler.revision();
    assert!(rig.scheduler.upsert(Task::new("", "", Schedule::Every { minutes: 5 }, now_ms())).is_err());
    assert_eq!(rig.scheduler.revision(), start);
}

#[tokio::test]
async fn 改一次清单只广播一次() {
    let rig = rig();
    let ids: Vec<String> = ["a", "b"].into_iter().map(|name| rig.task(name, "check OK")).collect();
    let events = rig.scheduler.0.harness.bus().subscribe();
    let group = rig.group(&ids);
    assert_eq!(broadcasts(|| events.try_recv().ok()), 1, "grouping is one change");
    rig.scheduler.detach_from_group(&ids[0]).unwrap();
    assert_eq!(broadcasts(|| events.try_recv().ok()), 1, "detaching is one change");
    rig.scheduler.dissolve_group(&group).unwrap();
    assert_eq!(broadcasts(|| events.try_recv().ok()), 1, "dissolving is one change");
}

#[tokio::test]
async fn 一次触发从占下任务到结束只写两次清单() {
    let rig = rig();
    let id = rig.task("once", "check OK");
    let before = rig.scheduler.revision();
    rig.scheduler.run_now(&id).unwrap();
    assert_eq!(rig.scheduler.revision() - before, 1, "claiming the task and attaching its session is a single write");
    let running = rig.scheduler.get(&id).unwrap().last_run.unwrap();
    assert!(!running.session_id.is_empty(), "the session is already on record");
    rig.settle(std::slice::from_ref(&id)).await;
    assert_eq!(rig.scheduler.revision() - before, 2, "recording the result is the only other write");
}

#[tokio::test]
async fn 运行结束时把命令数和被平台挡下记进运行记录_之后不再为了它们加载会话() {
    let rig = rig();
    let fine = rig.task("fine", "check OK");
    let docs = rig.task("docs", "check BLOCK");
    let ids = [fine.clone(), docs.clone()];
    let now = now_ms();
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            for task in tasks.iter_mut() {
                task.next_run = Some(now - 1_000);
            }
            Ok(())
        })
        .unwrap();
    rig.scheduler.0.tick(now);
    rig.settle(&ids).await;

    let last = |id: &str| rig.scheduler.get(id).unwrap().last_run.unwrap();
    let (fine_run, docs_run) = (last(&fine), last(&docs));
    let one_blocked = Some(report::CommandCount { total: 1, failed: 1 });
    assert_eq!(fine_run.commands, Some(report::CommandCount { total: 0, failed: 0 }));
    assert!(!fine_run.platform_blocked);
    assert_eq!(docs_run.commands, one_blocked);
    assert!(docs_run.platform_blocked);
    assert!(rig.scheduler.reported_in_notes(&rig.scheduler.get(&docs).unwrap(), &docs_run));
    assert!(!rig.scheduler.reported_in_notes(&rig.scheduler.get(&fine).unwrap(), &fine_run));

    // 会话被回收以后再问：读的是运行记录，会话不会被重新加载进内存
    let harness = &rig.scheduler.0.harness;
    harness.release_idle_sessions();
    assert!(harness.loaded_meta(&docs_run.session_id).is_none(), "the finished session is released");
    let facts = rig.scheduler.run_facts(&docs_run);
    assert!(facts.platform_blocked);
    assert_eq!(facts.commands, one_blocked);
    assert!(!facts.alive);
    assert!(harness.loaded_meta(&docs_run.session_id).is_none(), "reading the record did not load the session");

    // 旧版本记下的运行没有这几项：要用时顺着磁盘读一遍，只留下这几个数，会话照样不进内存
    let mut legacy = docs_run.clone();
    legacy.commands = None;
    legacy.platform_blocked = false;
    let facts = rig.scheduler.run_facts(&legacy);
    assert!(facts.platform_blocked);
    assert_eq!(facts.commands, one_blocked);
    assert!(harness.loaded_meta(&legacy.session_id).is_none(), "the old session is streamed, not loaded");
    assert!(rig.scheduler.0.facts.lock().contains_key(&legacy.session_id), "read once, then remembered");

    // 会话已经不在了：命令数不知道，不能说成「没有执行命令」
    let mut gone = legacy.clone();
    gone.session_id = "no-such-session".into();
    assert_eq!(rig.scheduler.run_facts(&gone).commands, None);
}

#[tokio::test]
async fn 没有要等的就一直睡_到点在等空位的才隔一会儿看一次() {
    let rig = rig();
    assert_eq!(rig.scheduler.0.nap(now_ms()), None, "nothing runs by itself yet");

    let id = rig.task("later", "check OK");
    let next = rig.next_run(&id);
    let nap = rig.scheduler.0.nap(next - 3_600_000).unwrap();
    assert!(nap > Duration::ZERO && nap <= LONGEST_NAP, "sleeps until the next run, within the cap");
    assert_eq!(rig.scheduler.0.nap(next - 500), Some(Duration::from_millis(500)));

    // 到点了却还没跑起来（同组已经跑着两项）：和从前一样隔一会儿就看一次
    assert_eq!(rig.scheduler.0.nap(next + 1), Some(TICK));

    rig.scheduler.set_enabled(&id, false).unwrap();
    assert_eq!(rig.scheduler.0.nap(next + 1), None, "a disabled task is nothing to wait for");
}

// ---- 工作流模板（方案 P05）-------------------------------------------------------------------

use djg_core::template::{Bindings, Step, WorkflowTemplate};

impl Rig {
    fn builtin(&self, id: &str) -> WorkflowTemplate {
        crate::templates::builtin_templates().into_iter().find(|template| template.template_id == id).unwrap()
    }

    /// 按模板建一个检查组；`projects` 是「参数标识 → `rig.dir` 下的子目录名」，目录先建好。
    fn instantiate(
        &self,
        template: &WorkflowTemplate,
        name: &str,
        projects: &[(&str, &str)],
    ) -> Result<String, String> {
        let mut bindings = Bindings::new();
        for (param, dir) in projects {
            let path = self.dir.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            bindings.insert((*param).into(), path.to_string_lossy().into_owned());
        }
        self.expand_and_create(template, name, bindings)
    }

    fn expand_and_create(&self, template: &WorkflowTemplate, name: &str, bindings: Bindings) -> Result<String, String> {
        let expansion = template.expand(&bindings).map_err(|problems| problems[0].to_string())?;
        self.scheduler.create_from_template(&expansion, name, NaiveTime::from_hms_opt(9, 0, 0).unwrap())
    }

    fn members(&self, group: &str) -> Vec<Task> {
        self.scheduler
            .list()
            .into_iter()
            .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group))
            .collect()
    }

    fn member_ids(&self, group: &str) -> Vec<String> {
        self.members(group).into_iter().map(|task| task.id).collect()
    }
}

/// 两个项目的晨检，加上汇总之后的人工确认。
fn confirming_template() -> WorkflowTemplate {
    let mut template = crate::templates::builtin_templates().remove(1);
    template.template_id = "morning-confirm".into();
    template.steps.push(Step::Confirm {
        step_id: "ack".into(),
        after: "report".into(),
        message: "looked it over?".into(),
    });
    assert_eq!(template.check(), vec![]);
    template
}

#[tokio::test]
async fn 同一个模板在两个项目各建一个检查组_互相独立_建出来都是停用的断网只读任务() {
    let rig = rig();
    let template = rig.builtin("daily-changes");
    let a = rig.instantiate(&template, "web daily", &[("project", "web")]).unwrap();
    let b = rig.instantiate(&template, "api daily", &[("project", "api")]).unwrap();
    assert_ne!(a, b, "each instance is its own group");
    assert_eq!(rig.scheduler.list().len(), 2);
    assert!(!rig.scheduler.has_active(), "nothing runs until the user switches the group on");

    for (group, folder) in [(&a, "web"), (&b, "api")] {
        let members = rig.members(group);
        assert_eq!(members.len(), 1);
        let task = &members[0];
        assert!(!task.enabled && task.next_run.is_none(), "created disabled");
        assert!(report_is_read_only(task), "plan mode, read-only sandbox, no network, policy reviewed");
        assert!(
            task.reviewed_recipient.is_some()
                && task.reviewed_recipient == recipient_of_task(&rig.scheduler.0.harness, task),
            "the recipient shown at creation is recorded, so a later change of provider stops the run"
        );
        assert!(
            task.workspace.as_deref().is_some_and(|dir| dir.ends_with(folder)),
            "each task runs in its own project"
        );
        assert!(task.name.ends_with(folder));
        assert!(task.prompt.contains(folder) && !task.prompt.contains('{'), "the prompt names its own project only");
        let member = task.workflow.as_ref().unwrap();
        let reference = member.template.as_ref().unwrap();
        assert_eq!((reference.id.as_str(), reference.revision), ("daily-changes", 1));
        assert_eq!(member.confirm, template.confirm_message().map(str::to_owned));
        assert_eq!(member.fields, template.output_fields);
        assert!(member.confirmed.is_empty());
    }
    assert!(!rig.members(&a)[0].prompt.contains("api") && !rig.members(&b)[0].prompt.contains("web"));

    // 只启用其中一个组：另一个不受影响
    assert_eq!(rig.scheduler.set_group_enabled(&a, true).unwrap(), 1);
    assert!(rig.members(&a)[0].enabled && rig.members(&a)[0].next_run.is_some());
    assert!(!rig.members(&b)[0].enabled && rig.members(&b)[0].next_run.is_none());
    assert!(rig.scheduler.has_active());
    assert_eq!(rig.scheduler.set_group_enabled(&a, false).unwrap(), 1);
    assert!(rig.members(&a)[0].next_run.is_none() && !rig.scheduler.has_active());
    assert!(rig.scheduler.set_group_enabled("no-such-group", true).is_err());
}

#[tokio::test]
async fn 模板之后改了或删了_已经建好的检查组一个字都不变() {
    let rig = rig();
    let store = crate::templates::TemplateStore::open_file(rig.dir.join("workflow_templates.json"));
    let mut mine = store.duplicate("daily-changes").unwrap();
    let group = rig.instantiate(&mine, "web daily", &[("project", "web")]).unwrap();
    let before = rig.members(&group);
    assert_eq!(before[0].workflow.as_ref().unwrap().template.as_ref().unwrap().revision, 1);

    // 改模板（版本加一），再删掉
    if let Step::Check { prompt, .. } = &mut mine.steps[0] {
        prompt.push_str(" changed afterwards");
    }
    let upgraded = store.save(mine.clone()).unwrap();
    assert_eq!(upgraded.revision, 2);
    assert_eq!(rig.members(&group), before, "an edited template never rewrites an existing group");
    store.delete(&mine.template_id).unwrap();
    assert_eq!(rig.members(&group), before, "a deleted template never touches an existing group");

    // 新建的组用新版本，旧的组仍然记着第 1 版
    let again = rig.instantiate(&upgraded, "api daily", &[("project", "api")]).unwrap();
    let revision = |group: &str| rig.members(group)[0].workflow.as_ref().unwrap().template.as_ref().unwrap().revision;
    assert_eq!((revision(&group), revision(&again)), (1, 2));
    assert!(rig.members(&again)[0].prompt.contains("changed afterwards"));
    assert!(!rig.members(&group)[0].prompt.contains("changed afterwards"));
}

#[tokio::test]
async fn 建组要么全成要么全不成_文件夹不存在或重复都在建任务之前挡下() {
    let rig = rig();
    let template = rig.builtin("morning-check");
    let make = |first: &std::path::Path, second: &std::path::Path| {
        let mut bindings = Bindings::new();
        bindings.insert("first".into(), first.to_string_lossy().into_owned());
        bindings.insert("second".into(), second.to_string_lossy().into_owned());
        rig.expand_and_create(&template, "morning", bindings)
    };
    let web = rig.dir.join("web");
    std::fs::create_dir_all(&web).unwrap();

    // 第二个项目的文件夹不存在：第一个也不建
    assert!(make(&web, &rig.dir.join("ghost")).is_err());
    assert!(rig.scheduler.list().is_empty());
    // 是个文件，不是文件夹
    let file = rig.dir.join("plain.txt");
    std::fs::write(&file, "x").unwrap();
    assert!(make(&web, &file).is_err());
    assert!(rig.scheduler.list().is_empty());
    // 字符串不同、其实是同一个文件夹（多一个斜杠、绕一下路）
    assert!(make(&web, &PathBuf::from(format!("{}/", web.display()))).is_err());
    assert!(make(&web, &rig.dir.join("web").join("..").join("web")).is_err());
    assert!(rig.scheduler.list().is_empty(), "nothing was left behind by any refused attempt");

    // 名字不能空；模板里至少要有一项检查
    let mut ok = Bindings::new();
    ok.insert("first".into(), web.to_string_lossy().into_owned());
    let other = rig.dir.join("api");
    std::fs::create_dir_all(&other).unwrap();
    ok.insert("second".into(), other.to_string_lossy().into_owned());
    assert!(rig.expand_and_create(&template, "   ", ok.clone()).is_err());
    let mut expansion = template.expand(&ok).unwrap();
    expansion.checks.clear();
    assert!(
        rig.scheduler.create_from_template(&expansion, "empty", NaiveTime::from_hms_opt(9, 0, 0).unwrap()).is_err()
    );
    assert!(rig.scheduler.list().is_empty());

    // 全都对就建出来：两项检查，同一个组
    let group = rig.expand_and_create(&template, "morning", ok).unwrap();
    assert_eq!(rig.members(&group).len(), 2);
}

#[tokio::test]
async fn 启用整组要求每个成员都还是断网只读_有一个不行就一个都不改() {
    let rig = rig();
    let template = rig.builtin("morning-check");
    let group = rig.instantiate(&template, "morning", &[("first", "web"), ("second", "api")]).unwrap();
    let ids = rig.member_ids(&group);
    assert_eq!(ids.len(), 2);

    // 一个成员被改成了可以联网：整组启用被拒绝，另一个也不会被单独启用
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks.iter_mut().find(|task| task.id == ids[1]).unwrap().allow_network = true;
            Ok(())
        })
        .unwrap();
    assert!(rig.scheduler.set_group_enabled(&group, true).is_err());
    assert!(rig.members(&group).iter().all(|task| !task.enabled && task.next_run.is_none()));
    assert!(rig.scheduler.run_group_now(&group).is_err(), "the existing guard on running is unchanged");

    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks.iter_mut().find(|task| task.id == ids[1]).unwrap().allow_network = false;
            Ok(())
        })
        .unwrap();
    assert_eq!(rig.scheduler.set_group_enabled(&group, true).unwrap(), 2);
    assert!(rig.members(&group).iter().all(|task| task.enabled && task.next_run.is_some()));
    assert_eq!(rig.scheduler.set_group_enabled(&group, false).unwrap(), 2);
    assert!(rig.members(&group).iter().all(|task| !task.enabled && task.next_run.is_none()));
}

#[tokio::test]
async fn 报告追溯到当时的模板版本_人工确认每批只记一次_确认前要等这一批跑完() {
    let rig = rig();
    let template = confirming_template();
    let group = rig.instantiate(&template, "morning", &[("first", "web"), ("second", "api")]).unwrap();
    let ids = rig.member_ids(&group);
    rig.scheduler.set_group_enabled(&group, true).unwrap();
    let at = rig.next_run(&ids[0]);

    // 这一批还在跑的时候不能确认；确认的也必须是真有这一批
    rig.model.delay_ms.store(300, Ordering::SeqCst);
    rig.scheduler.0.tick(at + 1_000);
    assert!(rig.running(&ids) > 0);
    assert!(rig.scheduler.confirm_batch(&group, at).is_err(), "the batch has not finished");
    rig.settle(&ids).await;
    rig.drive(&ids, at).await;
    assert!(rig.scheduler.confirm_batch(&group, at + 12_345).is_err(), "there is no such batch");
    assert!(rig.scheduler.confirm_batch("no-such-group", at).is_err());

    // 报告：每一行都带着建组时的模板版本；这一批在等人确认；汇总提醒只有一条，并提到要确认
    let lines = rig.lines(at);
    assert_eq!(lines.len(), 2);
    for line in &lines {
        let reference = line.template.as_ref().expect("the run remembers its template");
        assert_eq!((reference.id.as_str(), reference.revision), ("morning-confirm", 1));
        assert_eq!(line.fields, template.output_fields);
    }
    let batch = report::batches(&lines).remove(0);
    assert!(batch.finished() && batch.awaiting_confirmation());
    let notes = rig.notes("summary");
    assert_eq!(notes.len(), 1);
    assert!(notes[0].body.contains("looked it over?"), "the summary says what needs confirming");

    // 运行记录自己带着模板版本：即使成员后来被拆出检查组，历史仍然追溯得到
    let first = rig.scheduler.get(&ids[0]).unwrap();
    assert_eq!(first.last_run.as_ref().unwrap().template.as_ref().unwrap().revision, 1);

    // 确认：每个成员各记一份，重复点击只算一次
    rig.scheduler.confirm_batch(&group, at).unwrap();
    rig.scheduler.confirm_batch(&group, at).unwrap();
    for task in rig.members(&group) {
        assert_eq!(task.workflow.unwrap().confirmed, vec![at]);
    }
    let batch = report::batches(&rig.lines(at)).remove(0);
    assert!(batch.confirm.as_ref().unwrap().done && !batch.awaiting_confirmation());
    assert_eq!(rig.notes("summary").len(), 1, "confirming does not send another summary");

    rig.scheduler.detach_from_group(&ids[0]).unwrap();
    let detached = rig.scheduler.get(&ids[0]).unwrap();
    assert!(detached.workflow.is_none());
    assert_eq!(detached.last_run.as_ref().unwrap().template.as_ref().unwrap().id, "morning-confirm");
    let line = rig.lines(at).into_iter().find(|line| line.task_id == ids[0]).unwrap();
    assert_eq!(line.template.as_ref().unwrap().revision, 1, "the history still names the template after detaching");
}

#[tokio::test]
async fn 同一批里还有成员排着队没轮到_就不能确认() {
    let rig = rig();
    let template = confirming_template();
    let group = rig.instantiate(&template, "morning", &[("first", "web"), ("second", "api")]).unwrap();
    let ids = rig.member_ids(&group);
    rig.scheduler.set_group_enabled(&group, true).unwrap();
    let at = rig.next_run(&ids[0]);
    rig.drive(&ids, at).await;
    assert!(report::batches(&rig.lines(at)).remove(0).awaiting_confirmation());

    // 报告上两项都出了结果，可第二项又排回了这个时间点（同组同时最多跑两项，等位的就是这种状态）
    rig.scheduler
        .0
        .update_tasks(|tasks| {
            tasks.iter_mut().find(|task| task.id == ids[1]).unwrap().next_run = Some(at);
            Ok(())
        })
        .unwrap();
    assert!(rig.scheduler.confirm_batch(&group, at).is_err(), "someone in the batch has not had their turn yet");
    assert!(rig.members(&group).iter().all(|task| task.workflow.as_ref().unwrap().confirmed.is_empty()));

    // 它不再排队了（比如整组停掉）：这一批算跑完，可以确认
    rig.scheduler.set_group_enabled(&group, false).unwrap();
    rig.scheduler.confirm_batch(&group, at).unwrap();
    assert!(rig.members(&group).iter().all(|task| task.workflow.as_ref().unwrap().confirmed == vec![at]));
}

#[tokio::test]
async fn 没有人工确认步骤的组不能确认_手动运行不属于任何一批() {
    let rig = rig();
    let template = rig.builtin("morning-check");
    assert!(template.confirm_message().is_none());
    let group = rig.instantiate(&template, "morning", &[("first", "web"), ("second", "api")]).unwrap();
    let ids = rig.member_ids(&group);
    rig.scheduler.set_group_enabled(&group, true).unwrap();
    let at = rig.next_run(&ids[0]);
    rig.drive(&ids, at).await;
    assert!(rig.scheduler.confirm_batch(&group, at).is_err(), "this template has no confirmation step");
    let batch = report::batches(&rig.lines(at)).remove(0);
    assert!(batch.confirm.is_none() && !batch.awaiting_confirmation());
    assert_eq!(batch.template.as_ref().unwrap().id, "morning-check");

    // 手动运行：有模板记录，但不属于计划里的某一批
    rig.scheduler.run_now(&ids[0]).unwrap();
    rig.settle(&ids).await;
    let run = rig.scheduler.get(&ids[0]).unwrap().last_run.unwrap();
    assert!(run.scheduled_for.is_none());
    assert_eq!(run.template.as_ref().unwrap().id, "morning-check");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 定时任务运行记录持久化_agent_run_id_且恢复后仍可读取() {
    let rig = rig();
    let id = rig.task("evidence-bind", "check OK");

    // 第一轮：正常完成，run_id 随占下/启动立即写入对应记录并落盘
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    let t1 = rig.scheduler.get(&id).unwrap();
    let r1 = t1.last_run.clone().unwrap();
    assert_eq!(r1.status, RunStatus::Done);
    let a1 = r1.agent_run_id.expect("round 1 agent_run_id persisted");
    let meta1 = rig.scheduler.0.harness.read_session(&r1.session_id, |_| {}).unwrap();
    assert_eq!(meta1.schedule_run_id, Some(a1));
    assert_eq!(meta1.latest_run.as_ref().map(|r| r.id), Some(a1));

    // 第二轮：同一任务改为失败提示词再跑，不能覆盖第一轮的关联，也不能把第二轮 run_id 写到上一轮
    let mut edited = rig.scheduler.get(&id).unwrap();
    edited.prompt = "check FAIL".into();
    rig.scheduler.upsert(edited).unwrap();
    rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    let t2 = rig.scheduler.get(&id).unwrap();
    let r2 = t2.last_run.clone().unwrap();
    assert_eq!(r2.status, RunStatus::Failed);
    let a2 = r2.agent_run_id.expect("round 2 agent_run_id persisted");
    assert_ne!(a1, a2);
    let prev = t2.recent_runs.iter().find(|r| r.id == r1.id).expect("round 1 moved to recent_runs");
    assert_eq!(prev.agent_run_id, Some(a1));
    let meta2 = rig.scheduler.0.harness.read_session(&r2.session_id, |_| {}).unwrap();
    assert_eq!(meta2.schedule_run_id, Some(a2));
    assert_eq!(meta2.latest_run.as_ref().map(|r| r.id), Some(a2));

    // 磁盘上的 schedules.json 含 snake_case agent_run_id 字段
    let disk_text = std::fs::read_to_string(rig.config.paths().schedules_file()).unwrap();
    assert!(disk_text.contains("\"agent_run_id\""));

    // 模拟重启：释放旧调度器文件锁，新建 Scheduler 重新 open，关联从磁盘完整恢复
    *rig.scheduler.0.owner.lock() = None;
    let sched2 = Scheduler::new(rig.scheduler.0.harness.clone(), rig.config.clone(), rig.workbench.clone());
    sched2.0.open().unwrap();
    let reloaded = sched2.get(&id).unwrap();
    assert_eq!(reloaded.last_run.as_ref().and_then(|r| r.agent_run_id), Some(a2));
    assert_eq!(reloaded.recent_runs.iter().find(|r| r.id == r1.id).and_then(|r| r.agent_run_id), Some(a1));

    // 模拟退出时仍在 Running 且缺 agent_run_id 的旧格式记录：恢复时标 Interrupted 并回填可解析的运行号
    *sched2.0.owner.lock() = None;
    let file = rig.config.paths().schedules_file();
    let mut raw: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    for task in raw["tasks"].as_array_mut().unwrap().iter_mut().filter(|t| t["id"] == id.as_str()) {
        task["last_run"]["status"] = Value::String("running".into());
        task["last_run"]["finished_at"] = Value::Null;
        task["last_run"].as_object_mut().unwrap().remove("agent_run_id");
    }
    std::fs::write(&file, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
    let sched3 = Scheduler::new(rig.scheduler.0.harness.clone(), rig.config.clone(), rig.workbench.clone());
    sched3.0.open().unwrap();
    let recovered = sched3.get(&id).unwrap().last_run.unwrap();
    assert_eq!(recovered.status, RunStatus::Interrupted);
    assert_eq!(recovered.agent_run_id, uuid::Uuid::parse_str(r2.id.as_deref().unwrap()).ok());
}

#[tokio::test]
async fn task_spec_只增可选字段且旧任务不写执行证据() {
    // 用当前 Task::new 去掉 task_spec 字段模拟旧文件，避免 Schedule JSON 标签格式假设。
    let mut old_task = Task::new("legacy task", "ok", Schedule::Every { minutes: 60 }, now_ms());
    let mut value = serde_json::to_value(&old_task).unwrap();
    value.as_object_mut().unwrap().remove("task_spec");
    old_task.task_spec = None;
    let decoded: Task = serde_json::from_value(value.clone()).unwrap();
    assert!(decoded.task_spec.is_none());
    assert!(value.get("task_spec").is_none(), "None task_spec must not serialize");

    let rig = rig();
    let id = rig.task("legacy-run", "legacy plain");
    let session_id = rig.scheduler.run_now(&id).unwrap();
    rig.settle(std::slice::from_ref(&id)).await;
    let t = rig.scheduler.get(&id).unwrap();
    let last = t.last_run.unwrap();
    assert_eq!(last.status, RunStatus::Done);
    let run_uuid: uuid::Uuid = last.id.as_deref().unwrap().parse().unwrap();
    assert!(
        rig.scheduler.0.harness.run_evidence(&session_id, run_uuid).unwrap().is_none(),
        "legacy task must not write empty verification evidence"
    );
}

#[tokio::test]
async fn 定时任务_task_spec_写入精确_run_id_证据且验证等级独立() {
    let rig = rig();
    let ws_dir = rig.dir.join("verify-proj");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(ws_dir.join("done.txt"), "deliverable body").unwrap();

    let make_task = |name: &str, expected: &str| -> Task {
        let mut task = Task::new(name, "run and finish", Schedule::Every { minutes: 60 }, now_ms());
        task.workspace = Some(ws_dir.to_string_lossy().into_owned());
        task.task_spec = Some(djg_core::task_spec::TaskRunSpec {
            scope: Some(djg_core::task_spec::ScopeSpec {
                writable_paths: Some(vec![".".into()]),
                allowed_hosts: None,
                forbid_interaction: true,
            }),
            budget: Some(djg_core::task_spec::BudgetSpec {
                max_steps: Some(5),
                timeout_secs: Some(60),
                ..Default::default()
            }),
            verification: Some(djg_core::task_spec::VerificationSpec {
                expected_files: vec![djg_core::task_spec::ExpectedFileSpec::must_be_nonempty(expected)],
                ..Default::default()
            }),
        });
        task
    };

    // 1. 验证通过：RunRecord Done + 精确 run_id 证据 + 报告 Passed + 纯等级 Passed。
    let pass_task = make_task("verify-pass", "done.txt");
    let pass_id = pass_task.id.clone();
    rig.scheduler.upsert(pass_task).unwrap();
    let sid = rig.scheduler.run_now(&pass_id).unwrap();
    rig.settle(std::slice::from_ref(&pass_id)).await;
    let saved = rig.scheduler.get(&pass_id).unwrap();
    let last = saved.last_run.unwrap();
    assert_eq!(last.status, RunStatus::Done);
    assert_eq!(last.session_id, sid);
    let expected_run_id: uuid::Uuid = last.id.as_deref().unwrap().parse().unwrap();
    assert_eq!(
        djg_core::task_spec::task_scope_for_root(&sid),
        None,
        "task scope must be cleaned after tree idle and verification"
    );

    let ev =
        rig.scheduler.0.harness.run_evidence(&sid, expected_run_id).unwrap().expect("evidence file should be written");
    assert_eq!(ev.run_id, expected_run_id);
    assert_eq!(ev.session_id, sid);
    assert_eq!(ev.status, RunStatus::Done);
    assert_eq!(ev.verification.as_ref().map(|v| v.status), Some(djg_core::VerificationStatus::Passed));
    assert_eq!(
        djg_core::task_spec::pure_verification_grade(ev.verification.as_ref().unwrap()),
        djg_core::VerificationGrade::Passed
    );
    let meta = rig.scheduler.0.harness.session(&sid).unwrap().meta();
    assert_eq!(meta.schedule_run_id, Some(expected_run_id));
    assert_eq!(meta.run_budget.as_ref().and_then(|b| b.max_steps), Some(5));

    // 2. 执行完成但预期文件缺失：RunRecord 仍是真实 Done，验证报告与纯等级为 Failed。
    let fail_task = make_task("verify-fail", "missing-output.txt");
    let fail_id = fail_task.id.clone();
    rig.scheduler.upsert(fail_task).unwrap();
    let sid2 = rig.scheduler.run_now(&fail_id).unwrap();
    rig.settle(std::slice::from_ref(&fail_id)).await;
    let last2 = rig.scheduler.get(&fail_id).unwrap().last_run.unwrap();
    assert_eq!(last2.status, RunStatus::Done, "RunRecord keeps actual execution status");
    let run_id2: uuid::Uuid = last2.id.as_deref().unwrap().parse().unwrap();
    let ev2 = rig
        .scheduler
        .0
        .harness
        .run_evidence(&sid2, run_id2)
        .unwrap()
        .expect("failed verification also writes evidence");
    assert_eq!(ev2.status, RunStatus::Done);
    assert_eq!(ev2.verification.as_ref().map(|v| v.status), Some(djg_core::VerificationStatus::Failed));
    assert_eq!(
        djg_core::task_spec::pure_verification_grade(ev2.verification.as_ref().unwrap()),
        djg_core::VerificationGrade::Failed
    );
}
