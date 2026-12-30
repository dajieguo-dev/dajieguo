use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::skill::SkillCatalog;
use djg_core::{EventKind, Part, Session, Tool, ToolContext, ToolKind, ToolOutput};
use djg_plugins::review::{Change, FileState, Review, Turn, build, restore, turns};
use djg_plugins::skill_manager::{
    contract_tilde_with, create_skill, effective_hub_dir_with, expand_path, normalize_best_effort, read_skill_markdown,
    same_path, valid_slug,
};
use djg_plugins::skills::FsSkillCatalog;
use djg_plugins::{AppPaths, ConfigStore};
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-srp-c-{tag}-{}", djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_skill(root: &Path, dir_name: &str, content: &str) -> PathBuf {
    let dir = root.join(dir_name);
    fs::create_dir_all(&dir).unwrap();
    let f = dir.join("SKILL.md");
    fs::write(&f, content).unwrap();
    f
}

#[test]
fn 技能目录优先级frontmatter折叠bom与禁用后load返回none() {
    let tmp = TempDir::new("skills");
    let ws = tmp.0.join("ws");
    let home = tmp.0.join("home");
    fs::create_dir_all(&ws).unwrap();
    let paths = AppPaths::at(home.clone());
    let cfg = ConfigStore::open(paths.clone());
    let unique = djg_core::new_id()[..8].to_string();
    let shared = format!("shared-{unique}");
    let folded = format!("folded-{unique}");

    write_skill(
        &ws.join(".dajieguo/skills"),
        "dir-a",
        &format!("---\nname: {shared}\ndescription: from dj\n---\nDJ body\n"),
    );
    write_skill(
        &ws.join(".agents/skills"),
        "dir-a",
        &format!("---\nname: {shared}\ndescription: from agents\n---\nAgents body\n"),
    );
    write_skill(
        &paths.skills_dir(),
        "dir-b",
        &format!("---\nname: data-{unique}\ndescription: data\n---\nData body\n"),
    );

    let bom_crlf = format!(
        "\u{feff}---\r\nname: \"{folded}\"\r\ndescription: >\r\n  line one\r\n  line two\r\n---\r\nFolded body line\r\n"
    );
    write_skill(&ws.join(".agents/skills"), "dir-folded", &bom_crlf);
    write_skill(&ws.join(".claude/skills"), "fallback-name", "---\nname: \"\"\ndescription: d\n---\nBody only\n");
    write_skill(&ws.join(".claude/skills"), "no-frontmatter", "plain raw body\n");
    write_skill(&ws.join(".claude/skills"), "unclosed", "---\nname: unclosed-inner\ndescription: d\nstill body\n");
    fs::create_dir_all(ws.join(".agents/skills/empty-dir")).unwrap();

    let catalog = FsSkillCatalog::with_config(paths.clone(), cfg.clone());
    let list = catalog.list(&ws);

    let shared_matches: Vec<_> = list.iter().filter(|s| s.name == shared).collect();
    assert_eq!(shared_matches.len(), 1);
    assert_eq!(shared_matches[0].description, "from dj");
    assert!(shared_matches[0].project);
    assert!(catalog.load(&ws, &shared).unwrap().body.contains("DJ body"));

    assert!(catalog.load(&ws, &format!("data-{unique}")).is_some(), "数据目录技能在清单中");

    let f = catalog.load(&ws, &folded).unwrap();
    assert_eq!(f.info.description, "line one line two", "折叠块和 CRLF 正常解析并压成单行空格");
    assert_eq!(f.body, "Folded body line");

    assert_eq!(catalog.load(&ws, "fallback-name").unwrap().body, "Body only", "空 name 回退目录名");
    assert_eq!(catalog.load(&ws, "no-frontmatter").unwrap().body, "plain raw body");
    let unclosed = catalog.load(&ws, "unclosed").unwrap();
    assert_eq!(unclosed.info.name, "unclosed", "未闭合 frontmatter 用目录名回退");
    assert!(unclosed.body.contains("name: unclosed-inner"));

    cfg.update(|c| c.skills.disabled.push(folded.clone())).unwrap();
    assert!(catalog.load(&ws, &folded).is_none(), "禁用技能 load 也返回 None");
    assert!(!catalog.list(&ws).iter().any(|s| s.name == folded));
}

#[test]
fn 技能目录缓存invalidate立即生效无需等待ttl() {
    let tmp = TempDir::new("cache");
    let ws = tmp.0.join("ws");
    let root = ws.join(".agents/skills");
    fs::create_dir_all(&root).unwrap();
    let catalog = FsSkillCatalog::new(AppPaths::at(tmp.0.join("home")));
    let marker = format!("fresh-{}", &djg_core::new_id()[..8]);
    assert!(!catalog.list(&ws).iter().any(|s| s.name == marker));

    write_skill(&root, &marker, &format!("---\nname: {marker}\ndescription: d\n---\nB\n"));
    assert!(!catalog.list(&ws).iter().any(|s| s.name == marker), "3 秒缓存内未 invalidate 仍读旧快照");
    catalog.invalidate();
    assert!(catalog.list(&ws).iter().any(|s| s.name == marker), "invalidate 后立即看到新技能");
    assert!(catalog.load(&ws, &marker).is_some());
}

#[test]
fn skill_markdown正文开头列表符号应保留() {
    let tmp = TempDir::new("bullet");
    let ws = tmp.0.join("ws");
    write_skill(
        &ws.join(".dajieguo/skills"),
        "bullet",
        "---\nname: bullet-list-skill\ndescription: d\n---\n- item one\n- item two\n",
    );
    let catalog = FsSkillCatalog::new(AppPaths::at(tmp.0.join("home")));
    let loaded = catalog.load(&ws, "bullet-list-skill").unwrap();
    assert_eq!(loaded.body, "- item one\n- item two");
}

#[test]
fn 技能管理路径slug与统一目录纯函数边界() {
    assert!(valid_slug("a"));
    assert!(valid_slug("中文技能"));
    assert!(!valid_slug(""));
    assert!(!valid_slug(".."));
    assert!(!valid_slug(".hidden"));
    assert!(!valid_slug("a\\b"));
    assert!(!valid_slug("a\0b"));
    assert!(valid_slug(&"中".repeat(40)), "40 个中文字符正好 120 字节");
    assert!(!valid_slug(&"中".repeat(41)), "slug 长度上限按字节 120 计");

    let home = Path::new("/tmp/fake-home-c");
    assert_eq!(expand_path(" ~ ", home), home.to_path_buf());
    assert_eq!(expand_path("~/a/b", home), home.join("a/b"));
    assert_eq!(expand_path("~\\win", home), home.join("win"));
    assert_eq!(expand_path("~other/x", home), PathBuf::from("~other/x"));
    assert_eq!(expand_path("/abs/p", home), PathBuf::from("/abs/p"));

    assert_eq!(contract_tilde_with(home, home), "~");
    assert_eq!(contract_tilde_with(&home.join("x/y"), home), "~/x/y");
    assert_eq!(contract_tilde_with(Path::new("/etc"), home), "/etc".to_string());

    let tmp = TempDir::new("paths");
    let paths = AppPaths::at(tmp.0.join("appdata"));
    let mut settings = djg_plugins::config::SkillsSettings::default();
    assert_eq!(effective_hub_dir_with(&paths, &settings, home), paths.skills_dir());
    settings.hub_dir = Some("   ".into());
    assert_eq!(effective_hub_dir_with(&paths, &settings, home), paths.skills_dir());
    settings.hub_dir = Some(" ~/myhub ".into());
    assert_eq!(effective_hub_dir_with(&paths, &settings, home), home.join("myhub"));

    let d = tmp.0.join("real");
    fs::create_dir_all(d.join("sub")).unwrap();
    assert!(same_path(&d.join("sub/.."), &d));
    assert!(!same_path(&d, &d.join("sub")));
    let cleaned = normalize_best_effort(&d.join("not-yet/./x/../z"));
    assert!(cleaned.ends_with("not-yet/z"), "{cleaned:?}");
}

#[test]
fn 技能预览512kb精确边界与非utf8和默认名称创建() {
    let tmp = TempDir::new("preview");
    let file = tmp.0.join("SKILL.md");
    fs::write(&file, vec![b'a'; 512 * 1024]).unwrap();
    assert_eq!(read_skill_markdown(&file).unwrap().len(), 512 * 1024);
    fs::write(&file, vec![b'a'; 512 * 1024 + 1]).unwrap();
    assert!(read_skill_markdown(&file).is_err());
    fs::write(&file, b"ab\xff\xfe").unwrap();
    assert!(read_skill_markdown(&file).is_err());
    assert!(read_skill_markdown(&tmp.0.join("missing.md")).is_err());

    let hub = tmp.0.join("hub");
    let created = create_skill(&hub, "default-name", "  ", "desc: yes #note", "body\nline2").unwrap();
    let text = read_skill_markdown(&created).unwrap();
    assert!(text.contains("name: default-name"), "{text}");
    assert!(!valid_slug("../x"));
    assert!(create_skill(&hub, "bad/slash", "n", "d", "b").is_err());
}

#[cfg(unix)]
#[test]
fn 软链开关与归集与删除的安全守卫和清理计数() {
    use djg_plugins::skill_manager::{adopt_skill_to_hub, delete_skill_occurrence, toggle_skill_link};
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new("links");
    let hub = tmp.0.join("hub");
    let target = tmp.0.join("target");
    let other = tmp.0.join("other");
    fs::create_dir_all(&hub).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::create_dir_all(&other).unwrap();

    assert!(toggle_skill_link(&hub, "x", &hub, true).is_err(), "目标等于 hub 拒绝");
    assert!(toggle_skill_link(&hub, "x", &hub.join("sub"), true).is_err(), "目标嵌套在 hub 内拒绝");
    assert!(toggle_skill_link(&hub.join("sub"), "x", &hub, true).is_err(), "hub 嵌套在目标内也拒绝");

    assert!(toggle_skill_link(&hub, "missing", &target, true).is_err(), "hub 无该技能拒绝建链");
    assert!(!target.join("missing").exists());

    write_skill(&hub, "s1", "---\nname: s1\n---\nS1\n");
    toggle_skill_link(&hub, "s1", &target, true).unwrap();
    let link1 = target.join("s1");
    assert!(fs::symlink_metadata(&link1).unwrap().file_type().is_symlink());
    toggle_skill_link(&hub, "s1", &target, true).unwrap();
    assert!(fs::symlink_metadata(&link1).unwrap().file_type().is_symlink(), "重复 enable 幂等替换软链");

    assert_eq!(delete_skill_occurrence(&link1, &hub, std::slice::from_ref(&target)).unwrap(), 0);
    assert!(fs::symlink_metadata(&link1).is_err(), "软链本身被删");
    assert!(hub.join("s1/SKILL.md").is_file(), "hub 源目录不动");

    write_skill(&target, "real-dir", "real\n");
    assert!(toggle_skill_link(&hub, "real-dir", &target, false).is_err(), "disable 遇到实体目录报错");
    assert!(target.join("real-dir/SKILL.md").is_file());
    assert!(toggle_skill_link(&hub, "nonexistent", &target, false).is_err());

    assert_eq!(
        delete_skill_occurrence(&target.join("real-dir"), &hub, &[]).unwrap(),
        0,
        "hub 外实体目录删除返回清理软链数 0"
    );
    assert!(!target.join("real-dir").exists());
    let plain_file = tmp.0.join("file.txt");
    fs::write(&plain_file, "x").unwrap();
    assert!(delete_skill_occurrence(&plain_file, &hub, &[]).is_err());
    assert!(plain_file.exists());

    let ext_parent = tmp.0.join("ext");
    let real_skill_dir =
        write_skill(&ext_parent, "adopt-me", "---\nname: adopt-me\n---\nA\n").parent().unwrap().to_path_buf();
    assert!(adopt_skill_to_hub(&real_skill_dir, &hub, false).is_ok(), "复制归集成功");
    assert!(real_skill_dir.join("SKILL.md").is_file());
    assert!(fs::symlink_metadata(&real_skill_dir).unwrap().file_type().is_dir(), "复制归集不改原目录");
    assert!(hub.join("adopt-me/SKILL.md").is_file());
    assert!(adopt_skill_to_hub(&real_skill_dir, &hub, false).is_err(), "hub 已有同名拒绝覆盖");

    let move_dir = write_skill(&ext_parent, "move-me", "---\nname: move-me\n---\nM\n").parent().unwrap().to_path_buf();
    let dest = adopt_skill_to_hub(&move_dir, &hub, true).unwrap();
    assert!(same_path(&dest, &hub.join("move-me")), "{dest:?}");
    assert!(dest.join("SKILL.md").is_file());
    assert!(fs::symlink_metadata(&move_dir).unwrap().file_type().is_symlink(), "移动归集后原位置是软链");

    symlink(&real_skill_dir, ext_parent.join("link-entry")).unwrap();
    assert!(adopt_skill_to_hub(&ext_parent.join("link-entry"), &hub, false).is_err(), "软链不能归集");
    assert!(adopt_skill_to_hub(&plain_file, &hub, false).is_err(), "文件不能归集");
}

#[cfg(unix)]
#[test]
fn 删除hub实体目录只清理指向它的失效软链且不动外部目录() {
    use djg_plugins::skill_manager::delete_skill_occurrence;
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new("del");
    let hub = tmp.0.join("hub");
    let other = tmp.0.join("other");
    let ta = tmp.0.join("ta");
    let tb = tmp.0.join("tb");
    let tc = tmp.0.join("tc");
    for d in [&hub, &other, &ta, &tb, &tc] {
        fs::create_dir_all(d).unwrap();
    }
    write_skill(&hub, "del-cleanup", "---\nname: del-cleanup\n---\nD\n");
    write_skill(&other, "other-skill", "---\nname: other\n---\nO\n");
    symlink(hub.join("del-cleanup"), ta.join("del-cleanup")).unwrap();
    symlink(hub.join("del-cleanup"), tb.join("del-cleanup")).unwrap();
    symlink(other.join("other-skill"), tc.join("other-link")).unwrap();
    write_skill(&tc, "del-cleanup", "real copy must stay\n");

    let pruned =
        delete_skill_occurrence(&hub.join("del-cleanup"), &hub, &[ta.clone(), tb.clone(), tc.clone()]).unwrap();
    assert_eq!(pruned, 2);
    assert!(!hub.join("del-cleanup").exists());
    assert!(fs::symlink_metadata(ta.join("del-cleanup")).is_err());
    assert!(fs::symlink_metadata(tb.join("del-cleanup")).is_err());
    assert!(tc.join("del-cleanup/SKILL.md").is_file(), "目标目录里的实体目录绝不被顺手删");
    assert!(fs::symlink_metadata(tc.join("other-link")).unwrap().file_type().is_symlink());

    write_skill(&other, "ext-del", "---\nname: ext-del\n---\nE\n");
    symlink(other.join("ext-del"), ta.join("ext-del")).unwrap();
    let outside_count = delete_skill_occurrence(&other.join("ext-del"), &hub, std::slice::from_ref(&ta)).unwrap();
    assert_eq!(outside_count, 0, "非 hub 实体目录删除不触发软链清理");
    assert!(fs::symlink_metadata(ta.join("ext-del")).unwrap().file_type().is_symlink(), "外部悬空软链保留给上层判断");
}

struct ReviewLab {
    _tmp: TempDir,
    app: djg_plugins::App,
    session: Arc<Session>,
    ws: PathBuf,
}

impl ReviewLab {
    fn new() -> Self {
        let tmp = TempDir::new("review");
        let paths = AppPaths::at(tmp.0.join("data"));
        let app = djg_plugins::boot_at(paths, tokio::runtime::Handle::current());
        let ws = tmp.0.join("ws");
        fs::create_dir_all(&ws).unwrap();
        let session = app.harness.new_session(ws.clone()).unwrap();
        Self { _tmp: tmp, app, session, ws }
    }

    fn say(&self, text: &str) {
        self.session.append(EventKind::UserMessage {
            parts: vec![Part::text(text)],
            injected: false,
            queued_id: None,
            model: None,
        });
    }

    async fn write(&self, rel: &str, content: &str) {
        let tool: Arc<dyn Tool> = self.app.harness.tools().get("write").expect("write tool registered");
        let call_id = djg_core::new_id();
        self.session.append(EventKind::ToolCall {
            call_id: call_id.clone(),
            name: "write".into(),
            arguments: json!({"path": rel, "content": content}),
            tool_kind: ToolKind::Edit,
            summary: String::new(),
        });
        let cx = ToolContext {
            harness: self.app.harness.clone(),
            session: self.session.clone(),
            workspace: self.ws.clone(),
            call_id: call_id.clone(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Arc::default(),
        };
        let p = cx.resolve_path(rel);
        if let Ok(bytes) = fs::read(&p) {
            cx.observer.record_content(&p, &bytes);
        }
        let out: ToolOutput = tool.execute(json!({"path": rel, "content": content}), cx).await;
        assert!(!out.is_error, "{}", out.text);
        self.session.append(EventKind::ToolResult {
            call_id,
            name: "write".into(),
            content: out.text,
            is_error: out.is_error,
            status: None,
            display: out.display,
            duration_ms: 0,
            images: Vec::new(),
        });
    }

    fn build(&self, turn: &Turn) -> Review {
        build(&self.app.harness, &self.session.id, turn).unwrap()
    }
}

impl Drop for ReviewLab {
    fn drop(&mut self) {
        self.app.harness.shutdown();
        let _ = fs::remove_dir_all(self.app.harness.artifact_dir(&self.session.id));
    }
}

#[tokio::test]
async fn review公开恢复预检原子性before_text与refresh状态流转() {
    let lab = ReviewLab::new();
    fs::write(lab.ws.join("a.txt"), "one\ntwo\n").unwrap();
    lab.say("修改 a 新建 b");
    lab.write("a.txt", "one\nTWO\n").await;
    let seq_after_first = lab.session.events().last().unwrap().seq;
    lab.write("b.txt", "hello\n").await;

    let mut review = lab.build(&Turn::Latest);
    assert_eq!(review.files.len(), 2);
    assert_eq!(review.totals(), (2, 1));
    let a_path = lab.ws.join("a.txt");
    let b_path = lab.ws.join("b.txt");
    let fa = review.files.iter().find(|f| f.path == a_path).unwrap();
    assert_eq!(fa.change, Change::Modified);
    assert_eq!(fa.before_text(), Some("one\ntwo\n"));
    assert_eq!(fa.state(), FileState::Restorable);
    let fb = review.files.iter().find(|f| f.path == b_path).unwrap();
    assert_eq!(fb.change, Change::Created);
    assert_eq!(fb.before_text(), None);
    assert_eq!(fb.state(), FileState::Restorable);

    let drafts = HashSet::new();
    assert!(restore(&lab.app.harness, &review, &[], &drafts, |_, _, _| {}).is_err(), "空选中列表拒绝");

    let foreign = lab.ws.join("foreign.txt");
    fs::write(&foreign, "foreign\n").unwrap();
    assert!(
        restore(&lab.app.harness, &review, &[a_path.clone(), foreign.clone()], &drafts, |_, _, _| {}).is_err(),
        "含非本轮审查文件整批不开始"
    );
    assert_eq!(fs::read_to_string(&a_path).unwrap(), "one\nTWO\n", "预检失败时前面文件未被写回");

    let sub = lab.build(&Turn::Seq { from: seq_after_first + 1, to: seq_after_first + 1 });
    assert_eq!(sub.turn.first_seq, seq_after_first + 1);
    assert_eq!(sub.turn.last_seq, seq_after_first + 1);
    assert!(sub.files.is_empty(), "两条 mark 之间没有修改的序号范围不含任何文件");

    let report = restore(&lab.app.harness, &review, &[a_path.clone(), b_path.clone()], &drafts, |_, _, _| {}).unwrap();
    assert!(report.is_ok(), "{:?}", report.error(&lab.ws));
    assert_eq!(fs::read_to_string(&a_path).unwrap(), "one\ntwo\n");
    assert!(!b_path.exists());
    review.refresh(&drafts);
    assert!(review.files.iter().all(|f| f.state() == FileState::AlreadyBefore), "恢复后 refresh 判为已是开始前状态");

    assert!(turns(&lab.app.harness, "nonexistent-session-id").is_err());
    assert!(build(&lab.app.harness, "nonexistent-session-id", &Turn::Latest).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn oversized_instructions文件选择与符号链接边界() {
    use djg_core::Harness;
    use djg_plugins::prompts::oversized_instructions;
    use std::os::unix::fs::symlink;
    let tmp = TempDir::new("oversized");
    let ws = tmp.0.join("project");
    let global_dir = tmp.0.join("home");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&global_dir).unwrap();
    let harness = Harness::builder(tokio::runtime::Handle::current()).build();

    let claude = ws.join("CLAUDE.md");
    let agents = ws.join("AGENTS.md");
    fs::write(&claude, b"c".repeat(200)).unwrap();
    let global = global_dir.join("AGENTS.md");

    let found_claude = oversized_instructions(&harness, &ws, &global, 100);
    assert_eq!(found_claude.len(), 1);
    assert!(!found_claude[0].is_global);

    fs::write(&agents, b"a".repeat(300)).unwrap();
    let found_both = oversized_instructions(&harness, &ws, &global, 100);
    assert_eq!(found_both.len(), 1, "AGENTS.md 与 CLAUDE.md 并存只自动读 AGENTS.md");
    assert_eq!(found_both[0].path, agents.canonicalize().unwrap());
    assert_eq!(found_both[0].bytes, 300);

    fs::remove_file(&agents).unwrap();
    let outside_file = tmp.0.join("outside-agents.md");
    fs::write(&outside_file, b"o".repeat(500)).unwrap();
    symlink(&outside_file, &agents).unwrap();
    let escaped = oversized_instructions(&harness, &ws, &global, 100);
    assert!(escaped.iter().all(|f| !f.path.starts_with(&outside_file)), "外部文件不能进入结果");
    assert_eq!(escaped.len(), 1);
    assert_eq!(escaped[0].path, claude.canonicalize().unwrap(), "AGENTS.md 软链被拒后回退到工作区内 CLAUDE.md");
    fs::remove_file(&claude).unwrap();
    assert!(oversized_instructions(&harness, &ws, &global, 100).is_empty(), "无 AGENTS 且外部软链被拒后没有项目文件");

    fs::remove_file(&agents).unwrap();
    let inside_real = ws.join("real.md");
    fs::write(&inside_real, b"r".repeat(150)).unwrap();
    symlink(&inside_real, &agents).unwrap();
    let inside_link = oversized_instructions(&harness, &ws, &global, 100);
    assert_eq!(inside_link.len(), 1);
    assert_eq!(inside_link[0].path, inside_real.canonicalize().unwrap());

    fs::write(&outside_file, b"g".repeat(400)).unwrap();
    symlink(&outside_file, &global).unwrap();
    let global_link = oversized_instructions(&harness, &ws, &global, 100);
    assert!(global_link.iter().all(|i| !i.is_global), "全局指令软链不走自动读取范围");
    assert_eq!(global_link.len(), 1);

    fs::remove_file(&global).unwrap();
    fs::write(&global, b"G".repeat(400)).unwrap();
    let nonexistent_ws = tmp.0.join("not-a-workspace");
    let nonexist_found = oversized_instructions(&harness, &nonexistent_ws, &global, 100);
    assert_eq!(nonexist_found.len(), 1);
    assert!(nonexist_found[0].is_global);
}
