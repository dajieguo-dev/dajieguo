//! 完整装配下的工作区、上下文、审批和记忆。每个夹具都用临时项目和独立数据目录。
use std::{
    fs,
    path::{Path, PathBuf},
};

use djg_core::schedule::{Schedule, Task};
use djg_core::workspace::WorkspaceSource;
use djg_core::{
    ExclusionKind, Hook, ModelRef, PendingToolCall, PermissionMode, SandboxMode, SessionPatch, ToolCall, ToolContext,
    ToolGate, ToolIntent, ToolKind,
};
use djg_plugins::workbench::{Workbench, canonical};
use djg_plugins::{AppPaths, boot_at};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        for name in ["web", "api", "docs"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        Self(canonical(&dir))
    }
    fn paths(&self) -> AppPaths {
        AppPaths::at(self.0.join("data"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 工作区独立持久化_拒绝覆盖外部更新_停用保留文件() {
    let f = Fixture::new();
    let (a, b) = (f.0.join("web"), f.0.join("api"));
    let wb = Workbench::open(&f.paths());
    let mut w = wb.workspace(&a).unwrap();
    assert!(!w.enabled);
    let path = wb.workspace_file(&w.id).unwrap();
    assert_eq!(path, f.paths().home.join("workspaces").join(&w.id).join("workspace.md"));
    assert!(!path.exists());
    assert!(w.add(&a).is_err());
    assert!(w.add(&f.0).is_err());
    w.add(&b).unwrap();
    assert!(w.add(&b).is_err());
    w.add(&f.0.join("docs")).unwrap();
    wb.save_workspace(&w, None).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "");
    assert!(!a.join("workspace.md").exists() && !b.join("workspace.md").exists());
    assert!(wb.save_workspace(&w, None).is_err());
    let wb = Workbench::open(&f.paths());
    let mut w = wb.workspace(&a).unwrap();
    assert_eq!(w.folders.len(), 2);
    assert!(wb.layout(&b).unwrap().is_none());
    fs::write(&path, "external").unwrap();
    assert!(wb.save_workspace(&w, Some(("", "lost"))).is_err());
    assert_eq!(wb.notes(&w.id).unwrap(), "external");
    assert!(wb.save_workspace(&w, Some(("external", &"x".repeat(16385)))).is_err());
    w.enabled = false;
    wb.save_workspace(&w, None).unwrap();
    assert!(wb.layout(&a).unwrap().is_none());
    assert_eq!(wb.notes(&w.id).unwrap(), "external");
    let mut second = wb.workspace(&b).unwrap();
    second.enabled = true;
    wb.save_workspace(&second, Some(("", "other"))).unwrap();
    assert_ne!(wb.workspace_file(&second.id).unwrap(), path);
    assert_eq!(wb.notes(&second.id).unwrap(), "other");
    let draft = wb
        .add_memory_draft(&second.id, djg_core::MemoryKind::Convention, "run the local tests", None)
        .unwrap()
        .unwrap();
    assert!(wb.accept_workspace_draft(&w.id, &draft.id).is_err());
    wb.accept_workspace_draft(&second.id, &draft.id).unwrap();
    assert_eq!(wb.notes(&second.id).unwrap(), "other\n- run the local tests\n");
    assert!(wb.memory_drafts(&second.id).unwrap().is_empty());
    assert!(wb.memories(&second.id).unwrap().is_empty());
    let mut bad = wb.workspace(&a).unwrap();
    bad.add(&f.paths().home).unwrap();
    assert!(wb.save_workspace(&bad, None).is_err());
    assert!(wb.workspace_file("../unsafe").is_err());
}

#[cfg(unix)]
#[test]
fn 关联目录被替换后停止授权_记忆不跟随链接() {
    let f = Fixture::new();
    let (a, b) = (f.0.join("web"), f.0.join("api"));
    let wb = Workbench::open(&f.paths());
    let mut w = wb.workspace(&a).unwrap();
    w.add(&b).unwrap();
    wb.save_workspace(&w, None).unwrap();
    fs::rename(&b, f.0.join("original")).unwrap();
    fs::create_dir(&b).unwrap();
    assert!(wb.layout(&a).unwrap().unwrap().linked.is_empty());
    fs::remove_dir(&b).unwrap();
    std::os::unix::fs::symlink(f.0.join("docs"), &b).unwrap();
    assert!(wb.layout(&a).unwrap().unwrap().linked.is_empty());
    let notes = wb.workspace_file(&w.id).unwrap();
    fs::remove_file(&notes).unwrap();
    let other = a.join("other");
    fs::write(&other, "untouched").unwrap();
    std::os::unix::fs::symlink(&other, &notes).unwrap();
    assert!(wb.notes(&w.id).is_err());
    assert!(wb.save_workspace(&wb.workspace(&a).unwrap(), Some(("", "test"))).is_err());
    assert_eq!(fs::read_to_string(other).unwrap(), "untouched");
    let moved = f.0.join("moved");
    fs::rename(a, &moved).unwrap();
    assert_eq!(wb.workspace(&moved).unwrap().id, w.id);
}

fn edit(path: &Path) -> PendingToolCall {
    PendingToolCall {
        call: ToolCall { id: "test".into(), name: "edit".into(), arguments: serde_json::json!({"path":path}) },
        kind: ToolKind::Edit,
        intent: ToolIntent::new("test").path(path.to_owned()),
    }
}

#[tokio::test]
async fn 主项目关联_子任务继承_定时隔离_记忆与排除和撤权即时生效() {
    let f = Fixture::new();
    let app = boot_at(f.paths(), tokio::runtime::Handle::current());
    app.config
        .update(|c| {
            let preset = djg_plugins::config::presets().into_iter().find(|p| p.id == "deepseek").unwrap();
            let mut entry = djg_plugins::config::preset_entry(&preset);
            entry.models = vec![djg_plugins::config::guess_model_info("deepseek-v4-flash")];
            c.providers.insert("deepseek".into(), entry);
        })
        .unwrap();
    let (a, b) = (f.0.join("web"), f.0.join("api"));
    let wb = &app.workbench;
    let h = &app.harness;
    let mut w = wb.workspace(&a).unwrap();
    w.add(&b).unwrap();
    wb.save_workspace(&w, Some(("", "workspace-note-42"))).unwrap();
    let root = h.new_session(a.clone()).unwrap();
    let mode = |sandbox| {
        h.update_session(
            &root.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(sandbox),
                ..Default::default()
            },
        )
        .unwrap()
    };
    mode(SandboxMode::WorkspaceWrite);
    let meta = root.meta();
    let model = ModelRef::new("deepseek", "deepseek-v4-flash");
    let prompt = h.build_system_prompt(&meta, &model);
    assert!(prompt.contains("workspace-note-42"));
    let notes = wb.workspace_file(&w.id).unwrap();
    fs::write(&notes, concat!("-----BEGIN ", "PRIVATE KEY-----")).unwrap();
    assert!(!h.build_system_prompt(&meta, &model).contains("-----BEGIN"));
    fs::write(&notes, "workspace-note-42").unwrap();
    assert_eq!(h.linked_roots(&meta), std::slice::from_ref(&b));
    let child = h.create_child_session(&meta, "test", "child".into(), "general", PermissionMode::Ask).unwrap();
    assert_eq!(h.linked_roots(&child.meta()), std::slice::from_ref(&b));
    let mut off = meta.clone();
    off.memory_mode = Some(djg_core::memory::MemoryMode::Off);
    assert!(!h.build_system_prompt(&off, &model).contains("workspace-note-42"));
    app.config.update(|c| c.memory.projects.entry(w.id.clone()).or_default().local_only = true).unwrap();
    assert!(!h.build_system_prompt(&meta, &model).contains("workspace-note-42"));
    let task = Task::new("t", "t", Schedule::Every { minutes: 1 }, 0);
    let scheduled = h.new_scheduled_session(a.clone(), &task, "t".into()).unwrap();
    assert!(h.linked_roots(&scheduled.meta()).is_empty());
    let sub = h.create_child_session(&scheduled.meta(), "t", "child".into(), "general", PermissionMode::Ask).unwrap();
    assert!(h.linked_roots(&sub.meta()).is_empty());
    let other = wb.project_for(&b).unwrap();
    wb.add_context_exclusion(&other, std::slice::from_ref(&b), ExclusionKind::Path, "private").unwrap();
    wb.add_context_exclusion(&w.id, std::slice::from_ref(&a), ExclusionKind::Path, "secret").unwrap();
    let rules = h.context_rules(&a).unwrap();
    assert!(rules.path_excluded(&b.join("private")));
    assert!(rules.path_excluded_lexical(&b.join("secret")));
    assert!(!rules.path_excluded(&a.join("private")));
    let ctx = ToolContext {
        harness: h.clone(),
        session: root.clone(),
        workspace: a.clone(),
        call_id: "test".into(),
        depth: 0,
        root_run_id: None,
        cancel: Default::default(),
        observer: Default::default(),
    };
    let gate = async |call: PendingToolCall| app.permissions.pre_tool(&call, &ctx).await;
    assert!(matches!(gate(edit(&b.join("f"))).await, ToolGate::Allow));
    assert!(matches!(gate(edit(&b.join(".git/config"))).await, ToolGate::Deny(_)));
    assert!(matches!(gate(edit(&wb.workspace_file(&w.id).unwrap())).await, ToolGate::Deny(_)));
    mode(SandboxMode::ReadOnly);
    assert!(matches!(gate(edit(&b.join("f"))).await, ToolGate::Deny(_)));
    mode(SandboxMode::WorkspaceWrite);
    let rev = h.policy_revision(&root.id);
    let mut current = wb.workspace(&a).unwrap();
    current.folders.clear();
    wb.save_workspace(&current, None).unwrap();
    assert_ne!(rev, h.policy_revision(&root.id));
    assert!(h.linked_roots(&child.meta()).is_empty());
    assert!(matches!(gate(edit(&b.join("f"))).await, ToolGate::Deny(_)));
    h.shutdown();
}

#[tokio::test]
async fn 独立工作区可为空_共享成员仍有自己的会话和记忆() {
    let f = Fixture::new();
    let app = boot_at(f.paths(), tokio::runtime::Handle::current());
    let wb = &app.workbench;
    let folder = f.0.join("api");
    let mut a = wb.new_workspace().unwrap();
    let mut b = wb.new_workspace().unwrap();
    assert!(!a.primary.exists());
    assert!(!wb.workspace_file(&a.id).unwrap().exists());
    assert!(wb.workspaces().unwrap().is_empty());
    a.name = "Planning".into();
    b.name = "Delivery".into();
    wb.save_workspace(&a, Some(("", "first memo"))).unwrap();
    assert!(wb.layout(&a.primary).unwrap().unwrap().linked.is_empty());
    b.add(&folder).unwrap();
    wb.save_workspace(&b, Some(("", "second memo"))).unwrap();

    let mut a = wb.workspace_by_id(&a.id).unwrap();
    a.add(&folder).unwrap();
    wb.save_workspace(&a, None).unwrap();
    let s1 = app.harness.new_session(a.primary.clone()).unwrap();
    let s2 = app.harness.new_session(b.primary.clone()).unwrap();
    assert_eq!(app.harness.workspace_layout(&s1.meta()).unwrap().unwrap().id, a.id);
    assert_eq!(app.harness.workspace_layout(&s2.meta()).unwrap().unwrap().id, b.id);
    assert_eq!(app.harness.linked_roots(&s1.meta()), std::slice::from_ref(&folder));
    assert_eq!(app.harness.linked_roots(&s2.meta()), std::slice::from_ref(&folder));
    assert!(wb.layout(&folder).unwrap().is_none());
    assert_eq!(wb.notes(&a.id).unwrap(), "first memo");
    assert_eq!(wb.notes(&b.id).unwrap(), "second memo");
    assert!(wb.rebind_project(&a.id, &f.0.join("docs")).is_err());

    let mut a = wb.workspace_by_id(&a.id).unwrap();
    a.enabled = false;
    wb.save_workspace(&a, None).unwrap();
    assert!(app.harness.linked_roots(&s1.meta()).is_empty());
    assert_eq!(app.harness.linked_roots(&s2.meta()), std::slice::from_ref(&folder));
    assert_eq!(wb.notes(&a.id).unwrap(), "first memo");
    let reopened = Workbench::open(&f.paths());
    let mut a = reopened.workspace_by_id(&a.id).unwrap();
    assert!(!a.enabled);
    a.enabled = true;
    a.name = "Planning and Design".into();
    reopened.save_workspace(&a, None).unwrap();
    assert_eq!(wb.project_for(&s1.meta().workspace).unwrap(), a.id);
    assert_eq!(wb.workspace_by_id(&a.id).unwrap().name, a.name);
    assert_eq!(app.harness.linked_roots(&s1.meta()), std::slice::from_ref(&folder));
    app.harness.shutdown();
}

#[test]
fn 旧数据库升级后项目工作区保留原有位置和记忆() {
    let f = Fixture::new();
    let (primary, linked) = (f.0.join("web"), f.0.join("api"));
    let paths = f.paths();
    let id = {
        let wb = Workbench::open(&paths);
        let mut legacy = wb.workspace(&primary).unwrap();
        legacy.add(&linked).unwrap();
        wb.save_workspace(&legacy, Some(("", "legacy memo"))).unwrap();
        legacy.id
    };
    let conn = rusqlite::Connection::open(paths.workbench_db()).unwrap();
    // 还原独立工作区之前的数据库列和版本，保留已落盘的记录。
    conn.execute_batch(
        "ALTER TABLE workspaces DROP COLUMN independent;
         ALTER TABLE model_requests DROP COLUMN dispatch_state;
         PRAGMA user_version=14;",
    )
    .unwrap();
    drop(conn);
    let wb = Workbench::open(&paths);
    let legacy = wb.workspace_by_id(&id).unwrap();
    assert!(!legacy.independent);
    assert!(legacy.enabled);
    assert_eq!(legacy.primary, primary);
    assert_eq!(wb.notes(&id).unwrap(), "legacy memo");
    assert_eq!(wb.layout(&primary).unwrap().unwrap().linked, std::slice::from_ref(&linked));
    assert_eq!(wb.workspaces().unwrap()[0].id, id);
}

#[test]
fn 快捷保存记忆核对冲突与限制_删除独立工作区不碰关联目录() {
    let f = Fixture::new();
    let wb = Workbench::open(&f.paths());
    let linked = f.0.join("api");
    fs::write(linked.join("keep.txt"), "safe").unwrap();

    // 项目型工作区拒绝删除
    let project_dir = f.0.join("web");
    let mut legacy = wb.workspace(&project_dir).unwrap();
    legacy.enabled = true;
    wb.save_workspace(&legacy, Some(("", "proj"))).unwrap();
    assert!(wb.delete_workspace(&legacy.id).is_err());

    // 独立工作区创建、快捷保存记忆、冲突与密钥拦截
    let mut ws = wb.new_workspace().unwrap();
    ws.name = "Alpha".into();
    ws.add(&linked).unwrap();
    wb.save_workspace(&ws, Some(("", "v1"))).unwrap();
    let rev_before = wb.context_rules_revision().unwrap();
    assert!(wb.save_workspace_notes(&ws.id, "wrong", "v2").is_err());
    assert!(wb.save_workspace_notes(&ws.id, "v1", concat!("-----BEGIN ", "PRIVATE KEY-----")).is_err());
    assert!(wb.save_workspace_notes(&ws.id, "v1", &"x".repeat(16385)).is_err());
    wb.save_workspace_notes(&ws.id, "v1", "v2").unwrap();
    assert_eq!(wb.notes(&ws.id).unwrap(), "v2");
    assert!(wb.context_rules_revision().unwrap() > rev_before);

    // workspaces() 返回关联目录列表
    let entry = wb.workspaces().unwrap().into_iter().find(|e| e.id == ws.id).unwrap();
    assert_eq!(entry.folders, vec![linked.clone()]);

    let notes_file = wb.workspace_file(&ws.id).unwrap();
    assert!(notes_file.is_file());
    assert!(ws.primary.is_dir());

    // 删除独立工作区：清理记录、workspace.md 和内部目录，但关联目录文件完好
    let removed_primary = wb.delete_workspace(&ws.id).unwrap();
    assert_eq!(removed_primary, ws.primary);
    assert!(wb.workspace_by_id(&ws.id).is_err());
    assert!(!notes_file.exists());
    assert!(!ws.primary.exists());
    assert_eq!(fs::read_to_string(linked.join("keep.txt")).unwrap(), "safe");
}

#[tokio::test]
async fn 关联目录恢复点预检与整批恢复() {
    let f = Fixture::new();
    let app = boot_at(f.paths(), tokio::runtime::Handle::current());
    let api = f.0.join("api");
    let docs = f.0.join("docs");
    let edit_target = api.join("server.rs");
    fs::write(&edit_target, "fn needle_updated() {}\n").unwrap();

    let mut ws = app.workbench.new_workspace().unwrap();
    ws.name = "Multi".into();
    ws.add(&api).unwrap();
    ws.add(&docs).unwrap();
    app.workbench.save_workspace(&ws, None).unwrap();

    let session = app.harness.new_session(ws.primary.clone()).unwrap();
    let roots = vec![ws.primary.clone(), api.clone(), docs.clone()];
    assert_eq!(
        djg_plugins::checkpoint::forecast_in(&session, &roots, &edit_target, 16, 20),
        djg_core::RestoreForecast::Eligible
    );
    assert_eq!(djg_plugins::checkpoint::forecast(&session, &edit_target, 16, 20), djg_core::RestoreForecast::Outside);

    let report = djg_plugins::checkpoint::restore_batch_in(
        &session,
        &roots,
        &[djg_plugins::checkpoint::FileCheckpoint {
            path: edit_target.clone(),
            before: Some("fn needle_api() {}\n".into()),
            after: "fn needle_updated() {}\n".into(),
        }],
        |_, _, _| {},
    );
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(fs::read_to_string(&edit_target).unwrap(), "fn needle_api() {}\n");
    app.harness.shutdown();
}
