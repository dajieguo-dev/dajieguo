//! 项目上下文（方案 P10）：固定的文件区段与排除规则。
//!
//! 库里只存路径、行范围、摘要、有效期和规则本身，不存文件正文——正文每次发请求时现读，
//! 所以改了文件、换了分支之后模型看到的永远是文件现在的样子。排除规则的意思是「不让模型看到」，
//! 不是命令沙箱。项目的身份是 `project_id`，文件夹改名、移动之后固定项和规则跟着项目走。

use std::path::{Path, PathBuf};

use djg_core::{ContextRules, Exclusion, ExclusionKind, MAX_PINS, PinnedFile, ProjectContext, normalize_pattern};
use rusqlite::{OptionalExtension, Transaction, params};

use super::{Workbench, db, now_ms};

/// 行号在库里用 0 表示「没有」（整个文件）。
fn line_from(n: i64) -> Option<u32> {
    u32::try_from(n).ok().filter(|n| *n > 0)
}

fn line_to(line: Option<u32>) -> i64 {
    line.map_or(0, i64::from)
}

pub(super) fn bump_context_rev(tx: &Transaction<'_>) -> Result<(), String> {
    tx.execute("UPDATE context_rules_rev SET rev = rev + 1 WHERE id = 1", []).map_err(db)?;
    Ok(())
}

pub(super) fn project_known(tx: &Transaction<'_>, project_id: &str) -> Result<(), String> {
    let known: Option<String> = tx
        .query_row("SELECT project_id FROM projects WHERE project_id = ?1", [project_id], |r| r.get(0))
        .optional()
        .map_err(db)?;
    known.map(|_| ()).ok_or_else(|| ::djg_l10n::t!("没有找到这个项目。").to_string())
}

impl Workbench {
    pub fn context_pins(&self, project_id: &str) -> Result<Vec<PinnedFile>, String> {
        self.read(|conn| {
            conn.prepare(
                "SELECT pin_id, path, start_line, end_line, digest, pinned_at, expires_at \
                 FROM context_pins WHERE project_id = ?1 ORDER BY pinned_at, pin_id",
            )?
            .query_map([project_id], |row| {
                Ok(PinnedFile {
                    id: row.get(0)?,
                    path: row.get(1)?,
                    start_line: line_from(row.get(2)?),
                    end_line: line_from(row.get(3)?),
                    digest: row.get(4)?,
                    pinned_at: row.get(5)?,
                    expires_at: row.get(6)?,
                })
            })?
            .collect()
        })
    }

    /// 保存一条固定。同一段（路径加行范围）不能固定两次，一个项目最多 `MAX_PINS` 段。
    pub fn add_context_pin(&self, project_id: &str, pin: &PinnedFile) -> Result<(), String> {
        self.write(|tx| {
            bump_context_rev(tx)?;
            project_known(tx, project_id)?;
            let count: i64 = tx
                .query_row("SELECT count(*) FROM context_pins WHERE project_id = ?1", [project_id], |r| r.get(0))
                .map_err(db)?;
            if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_PINS {
                return Err(::djg_l10n::t!("一个项目最多固定 {max} 段。"; max: MAX_PINS));
            }
            let inserted = tx
                .execute(
                    "INSERT OR IGNORE INTO context_pins \
                     (pin_id, project_id, path, start_line, end_line, digest, pinned_at, expires_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        pin.id,
                        project_id,
                        pin.path,
                        line_to(pin.start_line),
                        line_to(pin.end_line),
                        pin.digest,
                        pin.pinned_at,
                        pin.expires_at
                    ],
                )
                .map_err(db)?;
            if inserted == 0 {
                return Err(::djg_l10n::t!("这一段已经固定过了。").into());
            }
            Ok(())
        })
    }

    /// 取消固定。本来就没有这一条返回 `false`。
    pub fn remove_context_pin(&self, project_id: &str, pin_id: &str) -> Result<bool, String> {
        self.write(|tx| {
            bump_context_rev(tx)?;
            let removed = tx
                .execute("DELETE FROM context_pins WHERE project_id = ?1 AND pin_id = ?2", params![project_id, pin_id])
                .map_err(db)?;
            Ok(removed > 0)
        })
    }

    /// 重新读取之后记下新的摘要：用户看过变化了，「文件已改动」的提示就不再出现。
    pub fn refresh_context_pin(&self, project_id: &str, pin_id: &str, digest: &str) -> Result<bool, String> {
        self.write(|tx| {
            bump_context_rev(tx)?;
            let changed = tx
                .execute(
                    "UPDATE context_pins SET digest = ?3 WHERE project_id = ?1 AND pin_id = ?2",
                    params![project_id, pin_id, digest],
                )
                .map_err(db)?;
            Ok(changed > 0)
        })
    }

    pub fn context_exclusions(&self, project_id: &str) -> Result<Vec<Exclusion>, String> {
        let rows: Vec<(String, String, String, i64)> = self.read(|conn| {
            conn.prepare(
                "SELECT exclusion_id, kind, pattern, created_at \
                 FROM context_exclusions WHERE project_id = ?1 ORDER BY created_at, exclusion_id",
            )?
            .query_map([project_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
            .collect()
        })?;
        rows.into_iter()
            .map(|(id, kind, pattern, created_at)| {
                // 不认识的类型不能当作没有这条规则：引擎会因此拒绝继续，提示用户升级
                let kind = ExclusionKind::parse(&kind).ok_or_else(
                    || ::djg_l10n::t!("上下文规则里有这个版本不认识的类型「{kind}」，请升级软件。"; kind: kind),
                )?;
                Ok(Exclusion { id, kind, pattern, created_at })
            })
            .collect()
    }

    /// 新增一条排除规则。路径规则会先整理成统一写法（写错了说明原因），同样的规则只留一条，
    /// 已经有就返回那一条。`roots` 是项目文件夹的各种写法（`ContextRules::roots`），
    /// 用户写的绝对路径据此换成从项目文件夹算起的写法；只有路径规则用得到。
    pub fn add_context_exclusion(
        &self,
        project_id: &str,
        roots: &[PathBuf],
        kind: ExclusionKind,
        pattern: &str,
    ) -> Result<Exclusion, String> {
        let pattern = match kind {
            ExclusionKind::Path => normalize_pattern(roots, pattern)?,
            ExclusionKind::GlobalInstructions => String::new(),
            ExclusionKind::Skill => {
                let name = pattern.trim().trim_start_matches('/');
                if name.is_empty() {
                    return Err(::djg_l10n::t!("请填写技能名。").into());
                }
                name.to_string()
            }
        };
        self.write(|tx| {
            bump_context_rev(tx)?;
            project_known(tx, project_id)?;
            let existing: Option<(String, i64)> = tx
                .query_row(
                    "SELECT exclusion_id, created_at FROM context_exclusions \
                     WHERE project_id = ?1 AND kind = ?2 AND pattern = ?3",
                    params![project_id, kind.as_str(), pattern],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db)?;
            if let Some((id, created_at)) = existing {
                return Ok(Exclusion { id, kind, pattern: pattern.clone(), created_at });
            }
            let exclusion = Exclusion { id: djg_core::new_id(), kind, pattern: pattern.clone(), created_at: now_ms() };
            tx.execute(
                "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![exclusion.id, project_id, kind.as_str(), exclusion.pattern, exclusion.created_at],
            )
            .map_err(db)?;
            Ok(exclusion)
        })
    }

    /// 恢复（删除）一条排除规则。本来就没有这一条返回 `false`。
    pub fn remove_context_exclusion(&self, project_id: &str, exclusion_id: &str) -> Result<bool, String> {
        self.write(|tx| {
            bump_context_rev(tx)?;
            let removed = tx
                .execute(
                    "DELETE FROM context_exclusions WHERE project_id = ?1 AND exclusion_id = ?2",
                    params![project_id, exclusion_id],
                )
                .map_err(db)?;
            Ok(removed > 0)
        })
    }
}

impl ProjectContext for Workbench {
    fn rules(&self, workspace: &Path) -> Result<ContextRules, String> {
        // context_rules_rev 只在固定项/排除规则的写事务里递增（含其他进程写入）：命中时只做一次版本点查
        // 与 project_id 核对，替代拉取 pins/exclusions 行与 GlobSet 编译；账本等无关表提交不会冲掉缓存。
        let rev = self.context_rules_revision()?;
        let project = self.project_for(workspace)?;
        {
            let cache = self.rules_cache.lock();
            if let Some((cached_rev, cached_project, rules)) = cache.get(workspace)
                && *cached_rev == rev
                && cached_project == &project
            {
                return Ok(rules.clone());
            }
        }
        let rules = ContextRules::new(workspace, self.context_pins(&project)?, self.context_exclusions(&project)?)?;
        let mut cache = self.rules_cache.lock();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(workspace.to_path_buf(), (rev, project, rules.clone()));
        Ok(rules)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(wb: &Workbench, name: &str) -> (PathBuf, String) {
        let path = std::env::temp_dir().join(format!("djg-context-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        let id = wb.project_for(&path).unwrap();
        (path, id)
    }

    fn roots(path: &Path) -> Vec<PathBuf> {
        ContextRules::empty(path).roots().to_vec()
    }

    fn pin(path: &str, start: Option<u32>, end: Option<u32>) -> PinnedFile {
        PinnedFile {
            id: djg_core::new_id(),
            path: path.into(),
            start_line: start,
            end_line: end,
            digest: "digest-1".into(),
            pinned_at: now_ms(),
            expires_at: None,
        }
    }

    #[test]
    fn 固定项可以保存读出刷新和取消() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "pins");
        assert!(wb.context_pins(&id).unwrap().is_empty());

        let whole = pin("src/main.rs", None, None);
        let mut ranged = pin("docs/a.md", Some(10), Some(80));
        ranged.expires_at = Some(now_ms() + 60_000);
        wb.add_context_pin(&id, &whole).unwrap();
        wb.add_context_pin(&id, &ranged).unwrap();
        let saved = wb.context_pins(&id).unwrap();
        assert_eq!(saved.len(), 2);
        let back = saved.iter().find(|p| p.id == ranged.id).unwrap();
        assert_eq!(back, &ranged, "range, digest and expiry survive a round trip");
        let back = saved.iter().find(|p| p.id == whole.id).unwrap();
        assert_eq!((back.start_line, back.end_line), (None, None), "no range stays no range");

        assert!(wb.refresh_context_pin(&id, &whole.id, "digest-2").unwrap());
        let refreshed = wb.context_pins(&id).unwrap().into_iter().find(|p| p.id == whole.id).unwrap();
        assert_eq!(refreshed.digest, "digest-2");
        assert!(!wb.refresh_context_pin(&id, "nope", "x").unwrap(), "refreshing nothing says so");

        assert!(wb.remove_context_pin(&id, &whole.id).unwrap());
        assert!(!wb.remove_context_pin(&id, &whole.id).unwrap(), "removing twice says so");
        assert_eq!(wb.context_pins(&id).unwrap().len(), 1);
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 同一段不能固定两次数量有上限() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "limits");
        wb.add_context_pin(&id, &pin("a.rs", Some(1), Some(5))).unwrap();
        assert_eq!(
            wb.add_context_pin(&id, &pin("a.rs", Some(1), Some(5))),
            Err(::djg_l10n::t!("这一段已经固定过了。").to_string()),
        );
        wb.add_context_pin(&id, &pin("a.rs", Some(6), Some(9))).unwrap();
        wb.add_context_pin(&id, &pin("a.rs", None, None)).unwrap();
        for i in 3..MAX_PINS {
            wb.add_context_pin(&id, &pin(&format!("f{i}.rs"), None, None)).unwrap();
        }
        assert_eq!(wb.context_pins(&id).unwrap().len(), MAX_PINS);
        assert!(wb.add_context_pin(&id, &pin("one-more.rs", None, None)).is_err());
        assert_eq!(wb.context_pins(&id).unwrap().len(), MAX_PINS, "a refused pin changes nothing");
        assert_eq!(
            wb.add_context_pin("no-such-project", &pin("x.rs", None, None)),
            Err(::djg_l10n::t!("没有找到这个项目。").to_string()),
        );
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 排除规则整理后保存同样的只留一条() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "exclusions");

        let secrets = wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Path, "  secrets/ ").unwrap();
        assert_eq!(secrets.pattern, "secrets/", "stored in the normalized form");
        let again = wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Path, "secrets/").unwrap();
        assert_eq!(again, secrets, "the same rule is kept once and returned as is");
        // 项目里的绝对路径换成从项目文件夹算起的写法
        let absolute = wb
            .add_context_exclusion(
                &id,
                &roots(&path),
                ExclusionKind::Path,
                &path.join("docs/private").to_string_lossy(),
            )
            .unwrap();
        assert_eq!(absolute.pattern, "/docs/private");
        // 整理过的写法再整理一遍不变，规则存的就是它
        for rule in wb.context_exclusions(&id).unwrap() {
            if rule.kind == ExclusionKind::Path {
                assert_eq!(normalize_pattern(&roots(&path), &rule.pattern).unwrap(), rule.pattern);
            }
        }

        let skill = wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Skill, " /deploy ").unwrap();
        assert_eq!(skill.pattern, "deploy");
        let global =
            wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::GlobalInstructions, "ignored text").unwrap();
        assert_eq!(global.pattern, "", "the global instructions rule has no pattern");
        assert_eq!(
            wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::GlobalInstructions, "").unwrap().id,
            global.id
        );

        let all = wb.context_exclusions(&id).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0].id, secrets.id, "oldest first");

        assert!(wb.remove_context_exclusion(&id, &secrets.id).unwrap());
        assert!(!wb.remove_context_exclusion(&id, &secrets.id).unwrap());
        assert_eq!(wb.context_exclusions(&id).unwrap().len(), 3);
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 不合规的排除规则被拒绝() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "invalid");
        for bad in ["", "   ", "../outside", "a/../b", "**", "*", "/", "./", "[unclosed", "C:/Users/someone"] {
            assert!(
                wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Path, bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        assert!(wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Skill, "  ").is_err());
        assert_eq!(
            wb.add_context_exclusion("no-such-project", &[], ExclusionKind::Skill, "deploy"),
            Err(::djg_l10n::t!("没有找到这个项目。").to_string()),
        );
        assert_eq!(
            wb.add_context_exclusion("no-such-project", &[], ExclusionKind::GlobalInstructions, ""),
            Err(::djg_l10n::t!("没有找到这个项目。").to_string()),
        );
        assert!(wb.context_exclusions(&id).unwrap().is_empty(), "refused rules leave nothing behind");
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 每个项目各自一套互不影响() {
        let wb = Workbench::in_memory();
        let (path_a, a) = dir(&wb, "a");
        let (path_b, b) = dir(&wb, "b");
        wb.add_context_exclusion(&a, &roots(&path_a), ExclusionKind::Path, "secrets/").unwrap();
        wb.add_context_pin(&a, &pin("a.rs", None, None)).unwrap();

        let rules_a = wb.rules(&path_a).unwrap();
        assert_eq!((rules_a.pins().len(), rules_a.exclusions().len()), (1, 1));
        assert!(rules_a.path_excluded(&path_a.join("secrets/key")));
        let rules_b = wb.rules(&path_b).unwrap();
        assert!(rules_b.is_empty(), "the other project has no rules");
        assert!(!rules_b.path_excluded(&path_b.join("secrets/key")));
        // 没登记过的文件夹也能取到（空）规则，不会报错
        let other = std::env::temp_dir().join(format!("djg-context-none-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&other).unwrap();
        assert!(wb.rules(&other).unwrap().is_empty());
        let _ = b;
        for path in [path_a, path_b, other] {
            std::fs::remove_dir_all(path).ok();
        }
    }

    #[test]
    fn 库里不认识的规则类型让取规则失败而不是放行() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "future");
        wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Path, "secrets/").unwrap();
        wb.write(|tx| {
            tx.execute(
                "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                 VALUES ('x', ?1, 'from_the_future', 'whatever', 1)",
                [&id],
            )
            .map_err(db)?;
            Ok(())
        })
        .unwrap();
        let err = wb.rules(&path).unwrap_err();
        assert!(err.contains("from_the_future"), "the reason names the unknown kind: {err}");
        std::fs::remove_dir_all(path).ok();
    }

    #[test]
    fn 库里写坏的路径规则让取规则失败() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "broken");
        wb.write(|tx| {
            tx.execute(
                "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                 VALUES ('x', ?1, 'path', '[unclosed', 1)",
                [&id],
            )
            .map_err(db)?;
            Ok(())
        })
        .unwrap();
        assert!(wb.rules(&path).is_err(), "a rule that cannot be compiled must not silently exclude nothing");
        std::fs::remove_dir_all(path).ok();
    }

    #[cfg(unix)]
    #[test]
    fn 文件夹移动后固定项和规则跟着项目走() {
        let wb = Workbench::in_memory();
        let (path, id) = dir(&wb, "moved");
        wb.add_context_exclusion(&id, &roots(&path), ExclusionKind::Path, "secrets/").unwrap();
        wb.add_context_pin(&id, &pin("a.rs", None, None)).unwrap();
        let moved = path.with_file_name(format!("djg-context-moved-to-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&path, &moved).unwrap();
        let rules = wb.rules(&moved).unwrap();
        assert_eq!((rules.pins().len(), rules.exclusions().len()), (1, 1));
        assert!(rules.path_excluded(&moved.join("secrets/key")), "relative rules apply at the new place");
        std::fs::remove_dir_all(moved).ok();
    }
}
