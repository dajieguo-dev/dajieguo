//! 非 `Config` 的同步资产：全局偏好（工作台库）、全局 `AGENTS.md`、自建工作流模板与统一技能目录里的自建技能。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::merge::{valid_item_key, value_fits};
use super::scope::SyncCategories;
use super::state::sync_dir;
use crate::paths::AppPaths;
use crate::templates::TemplateStore;
use crate::workbench::Workbench;

const MAX_TEXT_FILE: usize = 1024 * 1024;
const MAX_SKILL_FILES: usize = 80;
const MAX_SKILL_RAW_BYTES: usize = 192 * 1024;
const MAX_SKILL_SINGLE_FILE: usize = 128 * 1024;
const MAX_SKILL_DEPTH: usize = 8;

pub fn is_asset_key(key: &str) -> bool {
    key == "preferences:global" || key == "file:AGENTS.md" || key.starts_with("template:") || key.starts_with("skill:")
}

/// 返回（可同步条目, 本机存在但超限/不可完整同步的键）。后者绝不当作本地删除去推墓碑，也绝不被远端覆盖。
pub fn extract_assets(
    paths: &AppPaths,
    templates: &TemplateStore,
    workbench: &Workbench,
    cats: &SyncCategories,
    hub_dir: &Path,
) -> (BTreeMap<String, Value>, BTreeSet<String>) {
    let mut out = BTreeMap::new();
    let mut unsyncable = BTreeSet::new();
    if cats.agent {
        match workbench.global_preferences() {
            Ok(prefs) => match serde_json::to_value(prefs) {
                Ok(v) => {
                    out.insert("preferences:global".into(), v);
                }
                Err(_) => {
                    unsyncable.insert("preferences:global".into());
                }
            },
            Err(_) => {
                unsyncable.insert("preferences:global".into());
            }
        }
    }
    if !cats.files {
        return (out, unsyncable);
    }
    let instructions = paths.global_instructions();
    match std::fs::symlink_metadata(&instructions) {
        Ok(meta) if meta.is_file() => match std::fs::read_to_string(&instructions) {
            Ok(content) if content.len() <= MAX_TEXT_FILE => {
                if let Ok(v) = serde_json::to_value(content) {
                    out.insert("file:AGENTS.md".into(), v);
                }
            }
            _ => {
                unsyncable.insert("file:AGENTS.md".into());
            }
        },
        Ok(_) => {
            unsyncable.insert("file:AGENTS.md".into());
        }
        Err(_) => {}
    }

    templates.reload();
    for entry in templates.list().into_iter().filter(|e| !e.builtin) {
        let mut t = entry.template;
        t.revision = 0;
        let key = format!("template:{}", t.template_id);
        if !valid_item_key(&key) {
            continue;
        }
        if let Ok(v) = serde_json::to_value(&t) {
            out.insert(key, v);
        }
    }

    if let Ok(entries) = std::fs::read_dir(hub_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().to_string();
            if !valid_segment(&name) {
                continue;
            }
            let key = format!("skill:{name}");
            if !valid_item_key(&key) {
                continue;
            }
            if ft.is_symlink() {
                // 指向外部目录的软链接不归技能同步覆盖
                unsyncable.insert(key);
                continue;
            }
            if !ft.is_dir() {
                continue;
            }
            match read_skill_dir(&entry.path()) {
                Ok(Some(value)) => {
                    out.insert(key, value);
                }
                Ok(None) => {}
                Err(()) => {
                    unsyncable.insert(key);
                }
            }
        }
    }
    (out, unsyncable)
}

pub fn apply_asset_item(
    key: &str,
    value: Option<&Value>,
    paths: &AppPaths,
    templates: &TemplateStore,
    workbench: &Workbench,
    cats: &SyncCategories,
    hub_dir: &Path,
) -> bool {
    if !cats.enabled_for_key(key) || !valid_item_key(key) {
        return false;
    }
    match key {
        "preferences:global" => match value {
            Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                .ok()
                .filter(|list| list.len() <= 500 && list.iter().all(|s| s.len() <= 2_000))
                .map(|list| workbench.save_global_preferences(&list).is_ok())
                .unwrap_or(false),
            None => workbench.save_global_preferences(&[]).is_ok(),
        },
        "file:AGENTS.md" => {
            let target = paths.global_instructions();
            match value {
                Some(v) => {
                    let Some(content) = v.as_str().filter(|s| s.len() <= MAX_TEXT_FILE && value_fits(v)) else {
                        return false;
                    };
                    if std::fs::read_to_string(&target).ok().as_deref() == Some(content) {
                        return true;
                    }
                    if backup_file(&target, paths).is_err() {
                        log::warn!("覆盖全局指令前备份失败，已放弃写入");
                        return false;
                    }
                    if let Some(parent) = target.parent()
                        && std::fs::create_dir_all(parent).is_err()
                    {
                        return false;
                    }
                    crate::atomic::write_atomic(&target, content.as_bytes()).is_ok()
                }
                None => {
                    if !target.exists() {
                        return true;
                    }
                    if backup_file(&target, paths).is_err() {
                        return false;
                    }
                    std::fs::remove_file(&target).is_ok()
                }
            }
        }
        _ if key.starts_with("template:") => {
            let id = &key["template:".len()..];
            if id.is_empty() || id.len() > 128 {
                return false;
            }
            templates.reload();
            match value {
                Some(v) => {
                    let Ok(t) = serde_json::from_value::<djg_core::template::WorkflowTemplate>(v.clone()) else {
                        return false;
                    };
                    if t.template_id != id || templates.list().iter().any(|e| e.builtin && e.template.template_id == id)
                    {
                        return false;
                    }
                    templates.save(t).is_ok()
                }
                None => {
                    match templates.get(id) {
                        None => return true,
                        Some(e) if e.builtin => return false,
                        Some(_) => {}
                    }
                    templates.delete(id).is_ok()
                }
            }
        }
        _ if key.starts_with("skill:") => {
            let name = &key["skill:".len()..];
            if !valid_segment(name) {
                return false;
            }
            let dir = hub_dir.join(name);
            let Some(files_value) = value else {
                return move_to_backup(&dir, paths).is_ok();
            };
            let Some(files_obj) =
                files_value.get("files").and_then(|f| f.as_object()).filter(|o| o.len() <= MAX_SKILL_FILES)
            else {
                return false;
            };
            let mut rels: Vec<&str> = Vec::with_capacity(files_obj.len());
            let mut raw_total = 0usize;
            let mut folded = HashSet::new();
            let mut canonical = BTreeMap::new();
            for (rel, val) in files_obj {
                let Some(text) = val.as_str().filter(|t| t.len() <= MAX_SKILL_SINGLE_FILE) else { return false };
                if !valid_rel_path(rel) || !folded.insert(rel.to_lowercase()) {
                    return false;
                }
                raw_total += text.len();
                rels.push(rel);
                canonical.insert(rel.clone(), text);
            }
            if raw_total > MAX_SKILL_RAW_BYTES || !files_obj.contains_key("SKILL.md") {
                return false;
            }
            // 不能出现同一个路径既是文件又是另一个文件的父目录
            for rel in &rels {
                let mut cur = *rel;
                while let Some((parent, _)) = cur.rsplit_once('/') {
                    if files_obj.contains_key(parent) {
                        return false;
                    }
                    cur = parent;
                }
            }
            let canonical_value = json!({ "files": canonical });
            if !value_fits(&canonical_value) {
                return false;
            }
            if let Ok(Some(existing)) = read_skill_dir(&dir)
                && existing == canonical_value
            {
                return true;
            }

            // 先写到同文件系统的 staging 目录，全部成功后再移动旧目录备份并原子切入新目录；失败回滚旧目录。
            if let Err(e) = std::fs::create_dir_all(hub_dir) {
                log::warn!("创建技能目录失败：{e}");
                return false;
            }
            let staging = hub_dir.join(format!(".sync-stage-{}", djg_core::new_id()));
            let write_result = (|| -> io::Result<()> {
                std::fs::create_dir(&staging)?;
                for (rel, val) in files_obj {
                    let text = val.as_str().unwrap_or_default();
                    let full = staging.join(rel);
                    if let Some(parent) = full.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    crate::atomic::write_atomic(&full, text.as_bytes())?;
                }
                Ok(())
            })();
            if write_result.is_err() {
                let _ = std::fs::remove_dir_all(&staging);
                return false;
            }

            let old_backup = match move_to_backup(&dir, paths) {
                Ok(p) => p,
                Err(e) => {
                    log::warn!("备份旧技能目录失败，未覆盖：{e}");
                    let _ = std::fs::remove_dir_all(&staging);
                    return false;
                }
            };
            let backup_parent = old_backup.as_ref().and_then(|p| p.parent().map(Path::to_path_buf));
            if std::fs::rename(&staging, &dir).is_err() {
                if let Some(bak) = &old_backup {
                    let _ = std::fs::rename(bak, &dir);
                    if let Some(parent) = bak.parent() {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
                let _ = std::fs::remove_dir_all(&staging);
                return false;
            }
            if let Some(bdir) = backup_parent {
                prune_backups(&bdir, None);
            }
            true
        }
        _ => false,
    }
}

fn valid_segment(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_rel_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.len() <= 200
        && !rel.contains('\\')
        && Path::new(rel).components().all(|c| matches!(c, Component::Normal(_)))
        && rel.split('/').all(|part| {
            !part.is_empty()
                && !part.starts_with('.')
                && !part.ends_with(['.', ' '])
                && !part.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
                && !is_windows_reserved(part)
        })
}

fn is_windows_reserved(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n))
}

/// Ok(None)：不是技能目录；Err(())：是技能但存在超限/二进制/软链/隐藏文件等，不能按“半个技能”同步。
fn read_skill_dir(dir: &Path) -> Result<Option<Value>, ()> {
    let meta = std::fs::symlink_metadata(dir).map_err(|_| ())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(());
    }
    match std::fs::symlink_metadata(dir.join("SKILL.md")) {
        Ok(m) if m.is_file() && !m.file_type().is_symlink() => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(()),
    }

    fn walk(
        root: &Path,
        cur: &Path,
        depth: usize,
        out: &mut BTreeMap<String, String>,
        budget: &mut usize,
    ) -> Result<(), ()> {
        if depth > MAX_SKILL_DEPTH || out.len() >= MAX_SKILL_FILES {
            return Err(());
        }
        let entries = std::fs::read_dir(cur).map_err(|_| ())?;
        for entry in entries {
            let entry = entry.map_err(|_| ())?;
            let ft = entry.file_type().map_err(|_| ())?;
            let name = entry.file_name().into_string().map_err(|_| ())?;
            if name == ".DS_Store" {
                continue;
            }
            if name.starts_with('.') || ft.is_symlink() {
                return Err(());
            }
            let path = entry.path();
            if ft.is_dir() {
                walk(root, &path, depth + 1, out, budget)?;
            } else if ft.is_file() {
                let text = std::fs::read_to_string(&path).map_err(|_| ())?;
                if text.len() > MAX_SKILL_SINGLE_FILE || text.len() > *budget || out.len() >= MAX_SKILL_FILES {
                    return Err(());
                }
                let rel = path.strip_prefix(root).map_err(|_| ())?.to_string_lossy().replace('\\', "/");
                if !valid_rel_path(&rel) {
                    return Err(());
                }
                *budget -= text.len();
                out.insert(rel, text);
            } else {
                return Err(());
            }
        }
        Ok(())
    }

    let mut files = BTreeMap::new();
    let mut budget = MAX_SKILL_RAW_BYTES;
    walk(dir, dir, 0, &mut files, &mut budget)?;
    if !files.contains_key("SKILL.md") {
        return Err(());
    }
    let value = json!({ "files": files });
    if !value_fits(&value) {
        return Err(());
    }
    Ok(Some(value))
}

fn backup_root(paths: &AppPaths) -> PathBuf {
    sync_dir(paths).join("backups")
}

fn unique_backup_dir(paths: &AppPaths) -> io::Result<PathBuf> {
    let base = backup_root(paths);
    let stamp = chrono::Utc::now().timestamp_millis();
    let dir = base.join(format!(
        "{stamp:013}-{}",
        &super::crypto::sha256_hex(&super::crypto::random_bytes::<8>()).to_string()[..6]
    ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    Ok(dir)
}

fn prune_backups(base: &Path, keep: Option<&Path>) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.as_bytes().first().is_some_and(u8::is_ascii_digit))
                && p.is_dir()
        })
        .collect();
    dirs.sort();
    while dirs.len() > 20 {
        let pos = dirs.iter().position(|p| Some(p.as_path()) != keep).unwrap_or(0);
        let oldest = dirs.remove(pos);
        if Some(oldest.as_path()) != keep {
            let _ = std::fs::remove_dir_all(oldest);
        } else {
            break;
        }
    }
}

fn backup_file(file: &Path, paths: &AppPaths) -> io::Result<()> {
    if std::fs::symlink_metadata(file).is_err() {
        return Ok(());
    }
    let dir = unique_backup_dir(paths)?;
    let name = file.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    match std::fs::copy(file, dir.join(name)) {
        Ok(_) => {
            prune_backups(&backup_root(paths), Some(&dir));
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            Err(e)
        }
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&from, &to)?;
        } else if ty.is_file() {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn move_to_backup(dir: &Path, paths: &AppPaths) -> io::Result<Option<PathBuf>> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    let bdir = unique_backup_dir(paths)?;
    let name = dir.file_name().unwrap_or_default();
    let target = bdir.join(name);
    match std::fs::rename(dir, &target) {
        Ok(()) => {
            prune_backups(&backup_root(paths), Some(&bdir));
            Ok(Some(target))
        }
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            // skills.hub_dir 与备份目录不在同一挂载点时，退回递归复制 + 删除原目录
            if let Err(copy_err) = copy_dir_all(dir, &target) {
                let _ = std::fs::remove_dir_all(&bdir);
                return Err(copy_err);
            }
            if let Err(rm_err) = std::fs::remove_dir_all(dir) {
                log::warn!("跨分区备份后删除原技能目录失败：{} {rm_err}", dir.display());
            }
            prune_backups(&backup_root(paths), Some(&bdir));
            Ok(Some(target))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&bdir);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::Workbench;

    fn setup() -> (PathBuf, AppPaths) {
        let tmp = std::env::temp_dir().join(format!("djg-assets-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let paths = AppPaths::at(tmp.clone());
        paths.ensure().unwrap();
        (tmp, paths)
    }

    #[test]
    fn 全局指令与技能覆盖前自动备份且不写目录穿越路径() {
        let (tmp, paths) = setup();
        std::fs::write(paths.global_instructions(), "旧全局指令").unwrap();
        let skill_dir = paths.skills_dir().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "old skill").unwrap();

        let templates = TemplateStore::open(&paths);
        let workbench = Workbench::open(&paths);
        let cats = SyncCategories::default();
        let hub = paths.skills_dir();

        let (assets, _) = extract_assets(&paths, &templates, &workbench, &cats, &hub);
        assert_eq!(assets.get("file:AGENTS.md").and_then(|v| v.as_str()), Some("旧全局指令"));
        assert!(assets.contains_key("skill:my-skill"));

        assert!(apply_asset_item(
            "file:AGENTS.md",
            Some(&json!("新全局指令")),
            &paths,
            &templates,
            &workbench,
            &cats,
            &hub
        ));
        assert_eq!(std::fs::read_to_string(paths.global_instructions()).unwrap(), "新全局指令");

        let bad = json!({ "files": { "../escape.txt": "bad", "SKILL.md": "x" } });
        assert!(!apply_asset_item("skill:../evil", Some(&bad), &paths, &templates, &workbench, &cats, &hub));
        assert!(!apply_asset_item("skill:ok", Some(&bad), &paths, &templates, &workbench, &cats, &hub));
        assert!(!tmp.join("escape.txt").exists());

        // 文件-目录冲突、错误 SKILL 名称与大小写冲突都拒绝，旧目录不动
        for bad in [
            json!({"files": {"SKILL.md": "x", "a": "f", "a/b": "g"}}),
            json!({"files": {"xSKILL.md": "x"}}),
            json!({"files": {"SKILL.md": "x", "A.txt": "1", "a.txt": "2"}}),
        ] {
            assert!(!apply_asset_item("skill:my-skill", Some(&bad), &paths, &templates, &workbench, &cats, &hub));
            assert_eq!(std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), "old skill");
        }

        assert!(apply_asset_item("skill:my-skill", None, &paths, &templates, &workbench, &cats, &hub));
        assert!(!skill_dir.exists());
        let backups = sync_dir(&paths).join("backups");
        let recovered: Vec<_> = std::fs::read_dir(backups).unwrap().flatten().collect();
        assert!(recovered.iter().any(|e| e.path().join("my-skill/SKILL.md").is_file()));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn 不完整或超限技能不当作删除也不被远端覆盖且备份失败不覆盖() {
        let (tmp, paths) = setup();
        let skill_dir = paths.skills_dir().join("with-binary");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(skill_dir.join("SKILL.md"), "text").unwrap();
        std::fs::write(skill_dir.join("logo.png"), [0xff, 0xd8, 0xff]).unwrap();
        std::fs::write(paths.global_instructions(), "本地大指令").unwrap();

        let templates = TemplateStore::open(&paths);
        let workbench = Workbench::open(&paths);
        let cats = SyncCategories::default();
        let hub = paths.skills_dir();
        let (map, unsyncable) = extract_assets(&paths, &templates, &workbench, &cats, &hub);
        assert!(!map.contains_key("skill:with-binary"), "含二进制的技能不能按半个目录提取");
        assert!(unsyncable.contains("skill:with-binary"));

        // 把 sync/backups 预置成普通文件，让备份必然失败
        let sync = sync_dir(&paths);
        std::fs::create_dir_all(&sync).unwrap();
        std::fs::write(sync.join("backups"), "not a dir").unwrap();
        assert!(!apply_asset_item(
            "file:AGENTS.md",
            Some(&json!("远端覆盖")),
            &paths,
            &templates,
            &workbench,
            &cats,
            &hub
        ));
        assert_eq!(std::fs::read_to_string(paths.global_instructions()).unwrap(), "本地大指令");
        assert!(!apply_asset_item("skill:with-binary", None, &paths, &templates, &workbench, &cats, &hub));
        assert!(skill_dir.join("SKILL.md").is_file());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
