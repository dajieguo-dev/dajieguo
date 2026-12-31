//! 覆盖 S01 恢复版本空间预估、S03 清理历史、S05 容量上限与配置分片 round-trip、S06 异常诊断、S07 扫描缓存。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::config::ConfigStore;
use djg_plugins::storage::{self, CleanupSettings, CleanupSettings as StorageCleanupSettings, Kind};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::{AppPaths, boot_at};

struct Rig {
    home: PathBuf,
    paths: AppPaths,
    core: djg_plugins::App,
    _runtime: tokio::runtime::Runtime,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let home = std::env::temp_dir().join(format!("djg-ret-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&home).unwrap();
        let paths = AppPaths::at(home.join("data"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let core = boot_at(paths.clone(), runtime.handle().clone());
        Self { home, paths, core, _runtime: runtime }
    }

    fn make_session(&self, id: &str) -> djg_core::session::SessionMeta {
        let now = Utc::now();
        let meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
            "id": id, "title": id, "workspace": self.home, "created_at": now, "updated_at": now,
        }))
        .unwrap();
        JsonlStore::new(self.paths.sessions_dir()).unwrap().create(&meta).unwrap();
        meta
    }

    fn file(&self, rel: &str, content: &[u8], age_secs: u64) -> PathBuf {
        let path = self.paths.home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        if age_secs > 0 {
            let t = SystemTime::now() - Duration::from_secs(age_secs);
            fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
        }
        path
    }

    fn png(&self, session: &str, name: &str, size: usize, age_secs: u64) -> PathBuf {
        self.file(&format!("sessions/{session}.artifacts/{name}"), &vec![b'x'; size], age_secs)
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.core.harness.shutdown();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn s01_基准仍被保留版本引用时预览与实删都不计入基准字节() {
    let rig = Rig::new("s01-base");
    rig.make_session("s1");
    let target = rig.home.join("big.txt");
    let key = djg_core::tool::content_digest(target.as_os_str().as_encoded_bytes());
    let base_rel = format!("sessions/s1.artifacts/checkpoints/{key}.base");
    let base_file = rig.file(&base_rel, &vec![b'b'; 65536], 7200);

    let delta_json = |name: &str, age: u64| {
        let body = serde_json::json!({
            "path": target,
            "before_delta": null,
            "after_delta": {"prefix": 0, "suffix": 0, "middle": "x", "digest": "d"},
        });
        rig.file(
            &format!("sessions/s1.artifacts/checkpoints/{name}"),
            serde_json::to_string(&body).unwrap().as_bytes(),
            age,
        )
    };
    let old_delta = delta_json("old.delta.json", 10 * 24 * 3600);
    let _new_delta = delta_json("new.delta.json", 10);
    let expected_delta_size = fs::metadata(&old_delta).unwrap().len();

    let settings = StorageCleanupSettings { checkpoint_days: 7, ..Default::default() };
    let plan = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert_eq!(
        plan.attachment_bytes[2], expected_delta_size,
        "基准仍被新版本引用，预览不能把 64 KiB 基准算进可释放空间"
    );

    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result.freed, expected_delta_size, "预估与实际释放字节完全一致");
    assert!(!old_delta.exists());
    assert!(base_file.exists(), "基准必须保留");
    assert!(rig.paths.sessions_dir().join("s1.artifacts/checkpoints/new.delta.json").exists());

    // 第二个会话：唯一引用删除后，基准与版本一起计入且释放一致
    rig.make_session("s2");
    let target2 = rig.home.join("big2.txt");
    let key2 = djg_core::tool::content_digest(target2.as_os_str().as_encoded_bytes());
    let base2 = rig.file(&format!("sessions/s2.artifacts/checkpoints/{key2}.base"), &vec![b'c'; 4096], 7200);
    let body2 = serde_json::json!({
        "path": target2, "before_delta": null,
        "after_delta": {"prefix": 0, "suffix": 0, "middle": "y", "digest": "d2"},
    });
    let delta2 = rig.file(
        "sessions/s2.artifacts/checkpoints/only.delta.json",
        serde_json::to_string(&body2).unwrap().as_bytes(),
        10 * 24 * 3600,
    );
    let expect2 = fs::metadata(&base2).unwrap().len() + fs::metadata(&delta2).unwrap().len();
    let plan2 = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert_eq!(plan2.attachment_bytes[2], expect2);
    let result2 = storage::run_manual(&rig.core, plan2, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result2.freed, expect2);
    assert!(!base2.exists() && !delta2.exists());
}

#[test]
fn s03_历史保留最近_20_次并含时间类别字节与跳过原因() {
    let rig = Rig::new("s03-history");
    // 先制造一次带恢复文件跳过原因的自动清理
    let old = Utc::now() - chrono::TimeDelta::days(40);
    let meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
        "id": "arch", "title": "arch", "workspace": rig.home, "created_at": old, "updated_at": old, "archived_at": old,
    }))
    .unwrap();
    JsonlStore::new(self_dir(&rig)).unwrap().create(&meta).unwrap();
    rig.file("sessions/arch.artifacts/recovered-keep", b"abc", 0);
    rig.core
        .config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.archived_days = 30;
            c.storage.checkpoint_days = 0;
        })
        .unwrap();
    storage::run_due(&rig.core, &HashSet::new(), Utc::now()).unwrap().unwrap();

    // 再跑 25 次手动空清理触发历史上限裁剪
    for _ in 0..25 {
        let usage = djg_plugins::storage::SessionUsage {
            id: "nonexistent".into(),
            sessions_dir: rig.paths.sessions_dir(),
            ..Default::default()
        };
        let plan = storage::session_attachments(usage, &[Kind::Outputs]);
        storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap();
    }
    let history = storage::read_history(&rig.paths).unwrap();
    assert_eq!(history.len(), storage::CLEANUP_HISTORY_LIMIT);
    assert_eq!(storage::CLEANUP_HISTORY_LIMIT, 20);
    assert!(history[0].finished_at.is_some());
    // 最早的含 recovered_files 跳过原因的那条因超出 20 条上限已被淘汰；再单独触发一次验证原因入历史
    storage::run_due(&rig.core, &HashSet::new(), Utc::now() + chrono::TimeDelta::days(8)).unwrap().unwrap();
    let history2 = storage::read_history(&rig.paths).unwrap();
    assert_eq!(history2.len(), 20);
    assert!(history2[0].categories.iter().any(|c| c == "archived_sessions") || history2[0].skipped >= 1);
    let has_reason = history2.iter().any(|e| e.skip_reasons.iter().any(|r| r.code == "recovered_files"));
    assert!(has_reason, "历史中应包含结构化跳过原因汇总：{history2:?}");
}

fn self_dir(rig: &Rig) -> PathBuf {
    rig.paths.sessions_dir()
}

#[test]
fn s05_配置新字段落到_app_分片且_snake_case_兼容旧配置() {
    let home = std::env::temp_dir().join(format!("djg-cfg-s05-{}", djg_core::new_id()));
    let paths = AppPaths::at(home.join("data"));
    paths.ensure().unwrap();
    let store = ConfigStore::open(paths.clone());
    store
        .update(|c| {
            c.storage.max_total_attachment_bytes = 10 * 1024 * 1024;
            c.storage.max_session_attachment_bytes = 2 * 1024 * 1024;
            c.storage.min_free_disk_bytes = 500 * 1024 * 1024;
        })
        .unwrap();
    let app_toml = fs::read_to_string(paths.config_shard_file("app.toml")).unwrap();
    assert!(app_toml.contains("max_total_attachment_bytes"), "{app_toml}");
    assert!(app_toml.contains("max_session_attachment_bytes"), "{app_toml}");
    assert!(app_toml.contains("min_free_disk_bytes"), "{app_toml}");

    let reopened = ConfigStore::open(paths.clone()).get().storage.clone();
    assert_eq!(reopened.max_total_attachment_bytes, 10 * 1024 * 1024);
    assert_eq!(reopened.max_session_attachment_bytes, 2 * 1024 * 1024);
    assert_eq!(reopened.min_free_disk_bytes, 500 * 1024 * 1024);

    // 旧版 config.toml 不含新字段也能正常加载且默认 0（不限/不提醒）
    let legacy_home = home.join("legacy");
    fs::create_dir_all(&legacy_home).unwrap();
    fs::write(legacy_home.join("config.toml"), "[storage]\nautomatic = true\ncheckpoint_days = 12\n").unwrap();
    let legacy_paths = AppPaths::at(legacy_home);
    let legacy_cfg = ConfigStore::open(legacy_paths).get().storage.clone();
    assert!(legacy_cfg.automatic);
    assert_eq!(legacy_cfg.checkpoint_days, 12);
    assert_eq!(legacy_cfg.max_total_attachment_bytes, 0);
    assert_eq!(legacy_cfg.max_session_attachment_bytes, 0);
    assert_eq!(legacy_cfg.min_free_disk_bytes, 0);

    // 序列化字段名全为 snake_case
    let v = serde_json::to_value(CleanupSettings::default()).unwrap();
    let obj = v.as_object().unwrap();
    assert!(obj.contains_key("max_total_attachment_bytes"));
    assert!(obj.keys().all(|k| !k.contains('-') && !k.chars().any(char::is_uppercase)));
    fs::remove_dir_all(home).unwrap();
}

#[test]
fn s05_单会话与总量上限生效且不碰恢复文件() {
    let rig = Rig::new("s05-caps");
    rig.make_session("a");
    rig.make_session("b");
    // 各 3 个 100B 文件，时间从老到新
    rig.png("a", "old.png", 100, 10 * 86400);
    rig.png("a", "mid.png", 100, 5 * 86400);
    let newest_a = rig.png("a", "new.png", 100, 86400);
    rig.png("b", "old.png", 100, 10 * 86400);
    rig.png("b", "mid.png", 100, 5 * 86400);
    rig.png("b", "new.png", 100, 86400);
    let recovered = rig.file("sessions/a.artifacts/recovered-big", &vec![b'r'; 5000], 100 * 86400);

    let settings =
        StorageCleanupSettings { checkpoint_days: 0, max_session_attachment_bytes: 150, ..Default::default() };
    let plan = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert!(plan.candidate_files().count() >= 2, "单会话超出上限应挑选最旧的附件");
    storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap();
    let after_session = storage::scan(&rig.paths);
    for s in &after_session.sessions {
        assert!(s.screenshots <= 150, "{} 清理后剩余 {} 超过上限 150", s.id, s.screenshots);
    }
    assert!(newest_a.exists() && recovered.exists());
    assert!(recovered.metadata().unwrap().len() == 5000);

    // 总量上限：把上限压到 100，触发更多清理
    rig.core
        .config
        .update(|c| {
            c.storage.max_total_attachment_bytes = 100;
            c.storage.max_session_attachment_bytes = 0;
        })
        .unwrap();
    let before_status = storage::capacity_status(&rig.paths, &rig.core.config.get().storage, None);
    assert!(before_status.over_total_limit);
    let plan_total =
        storage::preview(&rig.paths, &rig.core.config.get().storage, &HashSet::new(), SystemTime::now()).unwrap();
    storage::run_manual(&rig.core, plan_total, &HashSet::new()).unwrap();
    let after_total = storage::scan(&rig.paths);
    assert!(after_total.sum(|s| s.reclaimable()) <= 100, "总量清理后 attachments <= 上限");
    assert!(!storage::capacity_status(&rig.paths, &rig.core.config.get().storage, Some(&after_total)).over_total_limit);
}

#[test]
fn s05_磁盘空间低于阈值时在状态与结果里给出提醒字段() {
    let rig = Rig::new("s05-disk");
    let threshold: u64 = 1u64 << 60;
    let settings = StorageCleanupSettings { min_free_disk_bytes: threshold, ..Default::default() };
    let warning =
        storage::check_disk_space(&rig.paths, settings.min_free_disk_bytes).expect("threshold huge => warning");
    assert_eq!(warning.threshold_bytes, threshold);
    assert!(warning.free_bytes > 0 && !warning.detail.is_empty());

    let cs = storage::capacity_status(&rig.paths, &settings, None);
    assert!(cs.disk_low && cs.disk_warning.is_some());
    assert!(storage::check_disk_space(&rig.paths, 0).is_none());

    rig.archived_meta_for_s05();
    let plan = storage::session_deletion(storage::scan(&rig.paths).sessions.into_iter().find(|s| s.id == "d").unwrap());
    rig.core.config.update(|c| c.storage.min_free_disk_bytes = 1u64 << 60).unwrap();
    let status = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap();
    assert!(status.last_run.unwrap().disk_warning.is_some());
}

impl Rig {
    fn archived_meta_for_s05(&self) {
        self.make_session("d");
    }
}

#[cfg(unix)]
#[test]
fn s06_诊断单列四类异常且绝不误删恢复文件() {
    use std::os::unix::fs::PermissionsExt;

    use djg_plugins::storage::DiagnosticCategory;

    let rig = Rig::new("s06-diag");
    rig.make_session("good");
    // 1. 元数据损坏
    rig.file("sessions/bad.meta.json", b"{not valid json", 0);
    // 2a. 纯孤立附件（无 meta 无 jsonl）
    rig.file("sessions/orphan1.artifacts/out.txt", b"orphan data", 0);
    // 2b. 含恢复文件的孤立附件（不可安全自动清理）
    rig.file("sessions/orphan2.artifacts/recovered-xyz", b"user data", 0);
    // 3. 残留临时文件：老的标记可清理，新的不标记
    let old_tmp = rig.file("sessions/stale.jsonl.repair.tmp", b"tmp", 3 * 3600);
    let fresh_tmp = rig.file("sessions/fresh.tmp", b"tmp", 0);
    // 4. 无法读取的目录放在真实会话附件子目录下，避免与孤立附件目录混淆；root 下可能仍可读取，做条件断言
    let locked_dir = rig.file("sessions/good.artifacts/locked-subdir/x.txt", b"x", 0);
    let dir_path = locked_dir.parent().unwrap().to_path_buf();
    fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o000)).unwrap();
    let actually_unreadable = fs::read_dir(&dir_path).is_err();
    fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o755)).unwrap();
    if actually_unreadable {
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o000)).unwrap();
    }

    let report = storage::diagnose(&rig.paths);
    if actually_unreadable {
        fs::set_permissions(&dir_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    assert!(report.counts.corrupted_metadata >= 1);
    assert_eq!(report.counts.orphan_attachments, 2);
    assert_eq!(report.counts.temp_leftovers, 2);
    if actually_unreadable {
        assert!(report.counts.unreadable_directories >= 1);
    }
    let items_of = |cat: DiagnosticCategory| report.by_category(cat).cloned().collect::<Vec<_>>();
    assert!(items_of(DiagnosticCategory::CorruptedMetadata).iter().all(|i| !i.safe_to_clean));
    for item in items_of(DiagnosticCategory::OrphanAttachments) {
        if item.path.ends_with("orphan2.artifacts") {
            assert!(!item.safe_to_clean, "含 recovered-* 的孤立附件不得标记为可安全清理");
        } else {
            assert!(item.safe_to_clean);
        }
    }

    let clean = storage::clean_safe_diagnostics(&rig.paths, &report);
    assert_eq!(clean.failed, 0);
    assert!(!rig.paths.sessions_dir().join("orphan1.artifacts").exists(), "纯孤立附件被显式安全清理");
    assert!(rig.paths.sessions_dir().join("bad.meta.json").exists(), "元数据损坏不自动删");
    assert!(!old_tmp.exists());
    assert!(fresh_tmp.exists(), "新临时文件未标记 safe_to_clean，不删");
    let recovered_keep = rig.paths.sessions_dir().join("orphan2.artifacts/recovered-xyz");
    assert!(recovered_keep.exists() && fs::read(&recovered_keep).unwrap() == b"user data");
}

#[test]
fn s07_缓存命中不重复统计未变化会话修改与损坏缓存正确处理() {
    let rig = Rig::new("s07-cache");
    let n = 4;
    for i in 0..n {
        let id = format!("s{i}");
        rig.make_session(&id);
        rig.file(&format!("sessions/{id}.jsonl"), b"hello world\n", 0);
        rig.png(&id, "a.png", 1000 + i * 100, 0);
        rig.file(&format!("sessions/{id}.artifacts/checkpoints/cp.json"), b"checkpoint body", 0);
    }

    let (o1, st1) = storage::scan_with_stats(&rig.paths);
    assert_eq!(st1.scanned_sessions, n);
    assert_eq!(st1.cache_hits, 0);
    let cache_file = rig.paths.cache_dir().join("storage-scan.json");
    assert!(cache_file.exists(), "持久化缓存文件已写入数据目录 cache 下");

    let (o2, st2) = storage::scan_with_stats(&rig.paths);
    assert_eq!(st2.scanned_sessions, 0);
    assert_eq!(st2.cache_hits, n);
    for (a, b) in o1.sessions.iter().zip(&o2.sessions) {
        assert_eq!((a.id.as_str(), a.total()), (b.id.as_str(), b.total()));
    }

    // 修改其中一个会话：只重扫这一个，其他继续命中，且统计值刷新准确
    fs::write(rig.paths.sessions_dir().join("s1.artifacts/a.png"), vec![b'y'; 2500]).unwrap();
    let (o3, st3) = storage::scan_with_stats(&rig.paths);
    assert_eq!(st3.scanned_sessions, 1, "只有被修改的会话需要重新统计");
    assert_eq!(st3.cache_hits, n - 1);
    let s1 = o3.sessions.iter().find(|s| s.id == "s1").unwrap();
    assert_eq!(s1.screenshots, 2500);

    // 损坏缓存文件自动忽略并重建
    fs::write(&cache_file, b"{ broken cache json").unwrap();
    let (o4, st4) = storage::scan_with_stats(&rig.paths);
    assert_eq!(st4.cache_hits, 0);
    assert_eq!(st4.scanned_sessions, n);
    assert_eq!(o4.sessions.iter().map(|s| s.total()).sum::<u64>(), o3.sessions.iter().map(|s| s.total()).sum::<u64>());
    let (_o5, st5) = storage::scan_with_stats(&rig.paths);
    assert_eq!(st5.cache_hits, n);
}
